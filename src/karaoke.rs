//! Real-time vocal separation ("karaoke mode") traits, status, and streaming pipeline.

use anyhow::{Context, Result, bail};
use flume::{Receiver, Sender};
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
};

/// Sample rate required by the HTDemucs vocal separation model.
pub const MODEL_SAMPLE_RATE: u32 = 44_100;

/// Expected segment length in frames per channel at 44.1 kHz (7.8 s).
pub const DEFAULT_SEGMENT_LEN: usize = 343_980;

/// Crossfade duration when ramping between original and separated audio.
pub const RAMP_SECONDS: f32 = 0.3;

/// Separates vocals from a fixed-length 44.1 kHz stereo segment.
///
/// `stereo_44k` contains interleaved `[L0, R0, L1, R1, ...]` samples of length
/// `2 * self.segment_len()`. Returns interleaved stereo vocals of the same length.
pub trait VocalSeparator: Send {
    fn segment_len(&self) -> usize;
    fn vocals(&mut self, stereo_44k: &[f32]) -> Result<Vec<f32>>;
}

/// Constructs a separator on the dedicated worker thread.
pub type SeparatorFactory = Arc<dyn Fn() -> Result<Box<dyn VocalSeparator>> + Send + Sync>;

/// Live status of real-time karaoke separation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum KaraokeStatus {
    #[default]
    Off,
    Downloading {
        downloaded: u64,
        total: Option<u64>,
    },
    Preparing,
    Active,
    /// Separator could not keep up; playing original audio and will resume automatically.
    Paused,
    /// Model load, download, or inference failed.
    Unavailable(String),
}

/// Lock-free-checked handoff slot for a single packet's separated vocals.
///
/// The audio callback checks `ready` with an atomic acquire load before touching the
/// mutex, so when separation is not ready yet there is zero contention and zero blocking.
#[derive(Debug, Default)]
pub struct VocalSlot {
    ready: AtomicBool,
    expired: AtomicBool,
    data: Mutex<Option<Vec<f32>>>,
}

impl VocalSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set(&self, vocals: Vec<f32>) {
        if let Ok(mut guard) = self.data.lock() {
            *guard = Some(vocals);
        }
        self.ready.store(true, Ordering::Release);
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Marks this packet as already played without vocals so the separator worker
    /// can drop it and jump ahead to the live playhead + lookahead.
    pub fn mark_expired(&self) {
        self.expired.store(true, Ordering::Release);
    }

    pub fn is_expired(&self) -> bool {
        self.expired.load(Ordering::Acquire)
    }

    pub fn try_take(&self) -> Option<Vec<f32>> {
        if !self.ready.load(Ordering::Acquire) {
            return None;
        }
        self.data.lock().ok().and_then(|mut guard| guard.take())
    }
}

/// Streaming stereo resampler using rubato's sinc filter with delay compensation.
struct StereoResampler {
    src_rate: u32,
    dst_rate: u32,
    resampler: Option<SincFixedIn<f32>>,
    input: Vec<Vec<f32>>,
    output: Vec<Vec<f32>>,
    pending_in: VecDeque<f32>,
    skip_frames: usize,
    total_in_frames: usize,
    emitted_frames: usize,
}

impl StereoResampler {
    fn new(src_rate: u32, dst_rate: u32) -> Result<Self> {
        if src_rate == dst_rate {
            return Ok(Self {
                src_rate,
                dst_rate,
                resampler: None,
                input: Vec::new(),
                output: Vec::new(),
                pending_in: VecDeque::new(),
                skip_frames: 0,
                total_in_frames: 0,
                emitted_frames: 0,
            });
        }
        let resampler = SincFixedIn::<f32>::new(
            f64::from(dst_rate) / f64::from(src_rate),
            1.0,
            SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: 0.95,
                interpolation: SincInterpolationType::Cubic,
                oversampling_factor: 128,
                window: WindowFunction::BlackmanHarris2,
            },
            256,
            2,
        )?;
        let input = resampler.input_buffer_allocate(true);
        let output = resampler.output_buffer_allocate(true);
        let skip_frames = resampler.output_delay();
        Ok(Self {
            src_rate,
            dst_rate,
            resampler: Some(resampler),
            input,
            output,
            pending_in: VecDeque::new(),
            skip_frames,
            total_in_frames: 0,
            emitted_frames: 0,
        })
    }

    fn push(&mut self, stereo: &[f32]) -> Vec<f32> {
        if self.resampler.is_none() {
            self.total_in_frames += stereo.len() / 2;
            self.emitted_frames += stereo.len() / 2;
            return stereo.to_vec();
        }
        self.pending_in.extend(stereo.iter().copied());
        self.total_in_frames += stereo.len() / 2;
        let mut out = Vec::new();
        self.drain_chunks(&mut out, false);
        out
    }

    fn finish(&mut self, exact_target_frames: Option<usize>) -> Vec<f32> {
        if self.resampler.is_none() {
            return Vec::new();
        }
        let target = exact_target_frames.unwrap_or_else(|| {
            ((self.total_in_frames as u64) * u64::from(self.dst_rate))
                .div_ceil(u64::from(self.src_rate)) as usize
        });
        let mut out = Vec::new();
        // Flush any partial chunk plus zero padding until we've emitted all target frames.
        while self.emitted_frames < target {
            self.drain_chunks(&mut out, true);
        }
        let expected_added = target.saturating_sub(self.emitted_frames - out.len() / 2);
        out.truncate(expected_added * 2);
        self.emitted_frames = target;
        out
    }

    fn drain_chunks(&mut self, out: &mut Vec<f32>, pad_zeros: bool) {
        let Some(resampler) = self.resampler.as_mut() else {
            return;
        };
        loop {
            let needed = resampler.input_frames_next();
            if !pad_zeros && self.pending_in.len() / 2 < needed {
                break;
            }
            for ch in &mut self.input {
                ch.fill(0.0);
            }
            for frame in 0..needed {
                if let (Some(l), Some(r)) =
                    (self.pending_in.pop_front(), self.pending_in.pop_front())
                {
                    self.input[0][frame] = l;
                    self.input[1][frame] = r;
                } else {
                    break;
                }
            }
            let (_, frames) = resampler
                .process_into_buffer(&self.input, &mut self.output, None)
                .expect("preallocated resampler buffers retain their required sizes");
            for frame in 0..frames {
                if self.skip_frames > 0 {
                    self.skip_frames -= 1;
                    continue;
                }
                out.push(self.output[0][frame]);
                out.push(self.output[1][frame]);
                self.emitted_frames += 1;
            }
            if pad_zeros {
                // Process one padded chunk per outer iteration so caller can stop at target.
                break;
            }
        }
    }
}

fn to_stereo(samples: &[f32], channels: u16) -> Vec<f32> {
    match channels {
        2 => samples.to_vec(),
        1 => {
            let mut out = Vec::with_capacity(samples.len() * 2);
            for &s in samples {
                out.push(s);
                out.push(s);
            }
            out
        }
        n => {
            let stride = usize::from(n.max(1));
            let mut out = Vec::with_capacity((samples.len() / stride) * 2);
            for frame in samples.chunks_exact(stride) {
                out.push(frame[0]);
                out.push(frame.get(1).copied().unwrap_or(frame[0]));
            }
            out
        }
    }
}

fn from_stereo(stereo: &[f32], channels: u16) -> Vec<f32> {
    match channels {
        2 => stereo.to_vec(),
        1 => {
            let mut out = Vec::with_capacity(stereo.len() / 2);
            for frame in stereo.as_chunks::<2>().0 {
                out.push(0.5 * (frame[0] + frame[1]));
            }
            out
        }
        n => {
            let stride = usize::from(n.max(1));
            let mut out = Vec::with_capacity((stereo.len() / 2) * stride);
            for frame in stereo.as_chunks::<2>().0 {
                out.push(frame[0]);
                out.push(frame[1]);
                out.extend(std::iter::repeat_n(0.0, stride.saturating_sub(2)));
            }
            out
        }
    }
}

fn window_weight(frame: usize, segment_len: usize, overlap: usize) -> f32 {
    if overlap == 0 {
        return 1.0;
    }
    if frame < overlap {
        (frame as f32 + 0.5) / overlap as f32
    } else if frame >= segment_len - overlap {
        ((segment_len - 1 - frame) as f32 + 0.5) / overlap as f32
    } else {
        1.0
    }
}

struct TrackPipeline {
    epoch: u64,
    track_seq: u64,
    native_channels: u16,
    to_44k: StereoResampler,
    from_44k: StereoResampler,
    /// Interleaved 44.1 kHz stereo samples starting at `in_base_frame`.
    in_44k: VecDeque<f32>,
    in_base_frame: usize,
    total_44k_frames: usize,
    total_native_frames: usize,
    /// Overlap-add accumulators starting at `ola_base_frame`.
    ola_sum_l: VecDeque<f32>,
    ola_sum_r: VecDeque<f32>,
    ola_weight: VecDeque<f32>,
    ola_base_frame: usize,
    window_start: usize,
    /// Pending packet slots waiting for their native-rate vocal slices.
    pending_slots: VecDeque<(usize, Arc<VocalSlot>)>,
    /// Native-rate, native-channel vocal samples ready to hand out to slots.
    out_native: VecDeque<f32>,
}

impl TrackPipeline {
    fn new(epoch: u64, track_seq: u64, native_rate: u32, native_channels: u16) -> Result<Self> {
        Ok(Self {
            epoch,
            track_seq,
            native_channels,
            to_44k: StereoResampler::new(native_rate, MODEL_SAMPLE_RATE)?,
            from_44k: StereoResampler::new(MODEL_SAMPLE_RATE, native_rate)?,
            in_44k: VecDeque::new(),
            in_base_frame: 0,
            total_44k_frames: 0,
            total_native_frames: 0,
            ola_sum_l: VecDeque::new(),
            ola_sum_r: VecDeque::new(),
            ola_weight: VecDeque::new(),
            ola_base_frame: 0,
            window_start: 0,
            pending_slots: VecDeque::new(),
            out_native: VecDeque::new(),
        })
    }

    fn push_packet(
        &mut self,
        samples: &[f32],
        slot: Arc<VocalSlot>,
        separator: &mut dyn VocalSeparator,
        current_epoch: &AtomicU64,
    ) -> Result<bool> {
        let ch = usize::from(self.native_channels.max(1));
        self.total_native_frames += samples.len() / ch;
        self.pending_slots.push_back((samples.len(), slot));

        let stereo = to_stereo(samples, self.native_channels);
        let resampled = self.to_44k.push(&stereo);
        self.total_44k_frames += resampled.len() / 2;
        self.in_44k.extend(resampled);

        self.process_ready_windows(separator, current_epoch, false)
    }

    fn finish(
        &mut self,
        separator: &mut dyn VocalSeparator,
        current_epoch: &AtomicU64,
    ) -> Result<bool> {
        let tail_44k = self.to_44k.finish(None);
        self.total_44k_frames += tail_44k.len() / 2;
        self.in_44k.extend(tail_44k);

        if !self.process_ready_windows(separator, current_epoch, true)? {
            return Ok(false);
        }

        let tail_native_stereo = self.from_44k.finish(Some(self.total_native_frames));
        let tail_native = from_stereo(&tail_native_stereo, self.native_channels);
        self.out_native.extend(tail_native);

        // Deliver all remaining slots, padding with 0.0 only if rounding differs by a sample.
        while let Some((len, slot)) = self.pending_slots.pop_front() {
            if current_epoch.load(Ordering::Acquire) != self.epoch {
                return Ok(false);
            }
            let mut vocals = Vec::with_capacity(len);
            for _ in 0..len {
                vocals.push(self.out_native.pop_front().unwrap_or(0.0));
            }
            slot.set(vocals);
        }
        Ok(true)
    }

    /// Runs all full windows (or zero-padded tail windows when `flush` is true).
    /// Returns `Ok(false)` if cancelled by an epoch bump.
    fn process_ready_windows(
        &mut self,
        separator: &mut dyn VocalSeparator,
        current_epoch: &AtomicU64,
        flush: bool,
    ) -> Result<bool> {
        let seg = separator.segment_len().max(4);
        let overlap = seg / 4;
        let hop = (seg - overlap).max(1);

        loop {
            if current_epoch.load(Ordering::Acquire) != self.epoch {
                return Ok(false);
            }
            let have_full = self.total_44k_frames >= self.window_start + seg;
            let need_tail = flush && self.ola_base_frame < self.total_44k_frames;
            if !have_full && !need_tail {
                break;
            }

            // Build fixed-size stereo window, zero-padding past track end when flushing.
            let mut window = vec![0.0f32; seg * 2];
            let start_rel = self.window_start.saturating_sub(self.in_base_frame);
            let avail_frames = (self.in_44k.len() / 2).saturating_sub(start_rel);
            let copy_frames = avail_frames.min(seg);
            for i in 0..copy_frames {
                let idx = (start_rel + i) * 2;
                window[i * 2] = self.in_44k[idx];
                window[i * 2 + 1] = self.in_44k[idx + 1];
            }

            let vocals = separator.vocals(&window)?;
            if current_epoch.load(Ordering::Acquire) != self.epoch {
                return Ok(false);
            }

            // Accumulate into OLA buffers (only up to total_44k_frames when flushing).
            let valid_end = if flush {
                (self.window_start + seg).min(self.total_44k_frames)
            } else {
                self.window_start + seg
            };
            let needed_ola_len = valid_end.saturating_sub(self.ola_base_frame);
            while self.ola_sum_l.len() < needed_ola_len {
                self.ola_sum_l.push_back(0.0);
                self.ola_sum_r.push_back(0.0);
                self.ola_weight.push_back(0.0);
            }
            for i in 0..(valid_end.saturating_sub(self.window_start)) {
                let w = window_weight(i, seg, overlap);
                let pos = (self.window_start + i) - self.ola_base_frame;
                self.ola_sum_l[pos] += w * vocals[i * 2];
                self.ola_sum_r[pos] += w * vocals[i * 2 + 1];
                self.ola_weight[pos] += w;
            }

            self.window_start += hop;

            // Drop input frames before the next window_start to keep memory bounded.
            let drop_in = self.window_start.saturating_sub(self.in_base_frame);
            let drop_samples = (drop_in * 2).min(self.in_44k.len());
            self.in_44k.drain(..drop_samples);
            self.in_base_frame += drop_samples / 2;

            // Finalize all frames before next window_start (or up to total_44k_frames if done).
            let finalize_up_to = if flush && self.window_start >= self.total_44k_frames {
                self.total_44k_frames
            } else {
                self.window_start.min(self.total_44k_frames)
            };
            let emit_count = finalize_up_to.saturating_sub(self.ola_base_frame);
            if emit_count > 0 {
                let mut finalized_44k = Vec::with_capacity(emit_count * 2);
                for _ in 0..emit_count {
                    let l = self.ola_sum_l.pop_front().unwrap_or(0.0);
                    let r = self.ola_sum_r.pop_front().unwrap_or(0.0);
                    let w = self.ola_weight.pop_front().unwrap_or(1.0).max(1e-8);
                    finalized_44k.push(l / w);
                    finalized_44k.push(r / w);
                }
                self.ola_base_frame += emit_count;

                let native_stereo = self.from_44k.push(&finalized_44k);
                let native = from_stereo(&native_stereo, self.native_channels);
                self.out_native.extend(native);
                self.deliver_ready_slots(current_epoch);
            }
        }
        Ok(true)
    }

    fn deliver_ready_slots(&mut self, current_epoch: &AtomicU64) {
        while let Some(&(len, _)) = self.pending_slots.front() {
            if self.out_native.len() < len {
                break;
            }
            let (_, slot) = self.pending_slots.pop_front().unwrap();
            if current_epoch.load(Ordering::Acquire) != self.epoch {
                self.pending_slots.clear();
                self.out_native.clear();
                return;
            }
            let vocals: Vec<f32> = self.out_native.drain(..len).collect();
            slot.set(vocals);
        }
    }
}

enum WorkerMsg {
    Preload,
    Packet {
        epoch: u64,
        track_seq: u64,
        rate: u32,
        channels: u16,
        samples: Vec<f32>,
        slot: Arc<VocalSlot>,
    },
    EndTrack {
        epoch: u64,
        track_seq: u64,
    },
    Reset,
    Barrier(Sender<()>),
}

/// Handle to the dedicated OS thread running vocal separation.
#[derive(Clone)]
pub struct KaraokeWorker {
    tx: Sender<WorkerMsg>,
}

impl KaraokeWorker {
    pub fn spawn(
        factory: SeparatorFactory,
        epoch: Arc<AtomicU64>,
        on_status: Arc<dyn Fn(KaraokeStatus) + Send + Sync>,
    ) -> Self {
        let (tx, rx) = flume::unbounded();
        thread::Builder::new()
            .name("sonora-karaoke".into())
            .spawn(move || worker_loop(rx, factory, epoch, on_status))
            .expect("spawn sonora-karaoke thread");
        Self { tx }
    }

    /// Eagerly loads the separator model on the worker thread so the first audio
    /// packets do not pile up behind model loading / CoreML graph compilation.
    pub fn preload(&self) {
        let _ = self.tx.send(WorkerMsg::Preload);
    }

    pub fn submit_packet(
        &self,
        epoch: u64,
        track_seq: u64,
        rate: u32,
        channels: u16,
        samples: Vec<f32>,
        slot: Arc<VocalSlot>,
    ) {
        let _ = self.tx.send(WorkerMsg::Packet {
            epoch,
            track_seq,
            rate,
            channels,
            samples,
            slot,
        });
    }

    pub fn end_track(&self, epoch: u64, track_seq: u64) {
        let _ = self.tx.send(WorkerMsg::EndTrack { epoch, track_seq });
    }

    pub fn reset(&self) {
        let _ = self.tx.send(WorkerMsg::Reset);
    }

    /// Blocks until all previously submitted messages have been processed.
    pub fn wait_idle(&self) {
        let (done_tx, done_rx) = flume::bounded(1);
        if self.tx.send(WorkerMsg::Barrier(done_tx)).is_ok() {
            let _ = done_rx.recv();
        }
    }
}

fn worker_loop(
    rx: Receiver<WorkerMsg>,
    factory: SeparatorFactory,
    current_epoch: Arc<AtomicU64>,
    on_status: Arc<dyn Fn(KaraokeStatus) + Send + Sync>,
) {
    let mut separator: Option<Box<dyn VocalSeparator>> = None;
    let mut failed = false;
    let mut pipeline: Option<TrackPipeline> = None;

    while let Ok(msg) = rx.recv() {
        match msg {
            WorkerMsg::Preload => {
                if separator.is_none() && !failed {
                    match factory() {
                        Ok(sep) => separator = Some(sep),
                        Err(err) => {
                            failed = true;
                            pipeline = None;
                            on_status(KaraokeStatus::Unavailable(err.to_string()));
                        }
                    }
                }
            }
            WorkerMsg::Reset => {
                pipeline = None;
                failed = false;
            }
            WorkerMsg::Barrier(done) => {
                let _ = done.send(());
            }
            WorkerMsg::Packet {
                epoch,
                track_seq,
                rate,
                channels,
                samples,
                slot,
            } => {
                if failed || current_epoch.load(Ordering::Acquire) != epoch {
                    continue;
                }
                if slot.is_expired() {
                    // Already played without vocals: drop and reset the in-flight window
                    // so we jump ahead to unplayed packets instead of falling further behind.
                    pipeline = None;
                    continue;
                }
                if separator.is_none() {
                    match factory() {
                        Ok(sep) => separator = Some(sep),
                        Err(err) => {
                            failed = true;
                            pipeline = None;
                            on_status(KaraokeStatus::Unavailable(err.to_string()));
                            continue;
                        }
                    }
                }
                let need_new = match pipeline.as_ref() {
                    Some(p) => p.epoch != epoch || p.track_seq != track_seq,
                    None => true,
                };
                if need_new {
                    pipeline = match TrackPipeline::new(epoch, track_seq, rate, channels) {
                        Ok(p) => Some(p),
                        Err(err) => {
                            failed = true;
                            on_status(KaraokeStatus::Unavailable(err.to_string()));
                            continue;
                        }
                    };
                }
                if let (Some(p), Some(sep)) = (pipeline.as_mut(), separator.as_deref_mut()) {
                    match p.push_packet(&samples, slot, sep, &current_epoch) {
                        Ok(true) => {}
                        Ok(false) => {
                            // Cancelled due to epoch bump.
                            pipeline = None;
                        }
                        Err(err) => {
                            failed = true;
                            pipeline = None;
                            on_status(KaraokeStatus::Unavailable(err.to_string()));
                        }
                    }
                }
            }
            WorkerMsg::EndTrack { epoch, track_seq } => {
                if failed || current_epoch.load(Ordering::Acquire) != epoch {
                    pipeline = None;
                    continue;
                }
                if let Some(mut p) = pipeline.take()
                    && p.epoch == epoch
                    && p.track_seq == track_seq
                    && let Some(sep) = separator.as_deref_mut()
                    && let Err(err) = p.finish(sep, &current_epoch)
                {
                    failed = true;
                    on_status(KaraokeStatus::Unavailable(err.to_string()));
                }
            }
        }
    }
}

/// Real-time sample mixer with smooth crossfade and underrun/recovery status tracking.
///
/// Runs inside `BufferedAudio` (audio callback). Does zero heap allocation and zero
/// blocking on the hot path.
pub struct KaraokeMixer {
    enabled: bool,
    current_sub: f32,
    was_active: bool,
    status: KaraokeStatus,
}

impl KaraokeMixer {
    pub fn new() -> Self {
        Self {
            enabled: false,
            current_sub: 0.0,
            was_active: false,
            status: KaraokeStatus::Off,
        }
    }

    pub fn reset(&mut self) {
        self.current_sub = 0.0;
        self.was_active = false;
        self.status = if self.enabled {
            KaraokeStatus::Preparing
        } else {
            KaraokeStatus::Off
        };
    }

    /// Updates karaoke status at packet boundary based on whether vocals arrived in time.
    /// Returns `Some(new_status)` only when status changes.
    pub fn on_packet(&mut self, enabled: bool, has_vocals: bool) -> Option<KaraokeStatus> {
        self.enabled = enabled;
        let next = if !enabled {
            self.was_active = false;
            KaraokeStatus::Off
        } else if has_vocals {
            self.was_active = true;
            KaraokeStatus::Active
        } else if self.was_active {
            KaraokeStatus::Paused
        } else {
            KaraokeStatus::Preparing
        };
        if next != self.status {
            self.status = next.clone();
            Some(next)
        } else {
            None
        }
    }

    /// Mixes a single sample. When karaoke is off or `vocal_gain == 1.0` and the ramp is
    /// settled at `0.0`, returns `original` directly for exact bit-identity.
    #[inline]
    pub fn mix_sample(
        &mut self,
        original: f32,
        vocal: Option<f32>,
        enabled: bool,
        vocal_gain: f32,
        rate: u32,
        channels: u16,
    ) -> f32 {
        self.mix_sample_with_fade(original, vocal, enabled, vocal_gain, None, rate, channels)
    }

    /// Like [`Self::mix_sample`], but when `fade_out_samples` is `Some(remaining)` (the next
    /// packet's vocals are not ready yet), begins ramping `current_sub` smoothly down to `0.0`
    /// while vocal samples are still available so the fallback has no audible step/click.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn mix_sample_with_fade(
        &mut self,
        original: f32,
        vocal: Option<f32>,
        enabled: bool,
        vocal_gain: f32,
        fade_out_samples: Option<usize>,
        rate: u32,
        channels: u16,
    ) -> f32 {
        let target_sub = if enabled && vocal.is_some() && fade_out_samples.is_none() {
            (1.0 - vocal_gain).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if self.current_sub == 0.0 && target_sub == 0.0 {
            return original;
        }
        let samples_per_ramp = (RAMP_SECONDS * rate as f32 * f32::from(channels.max(1))).max(1.0);
        let base_step = 1.0 / samples_per_ramp;
        let step = match fade_out_samples {
            Some(remaining) if self.current_sub > 0.0 => {
                base_step.max(self.current_sub / remaining.max(1) as f32)
            }
            _ => base_step,
        };
        if self.current_sub < target_sub {
            self.current_sub = (self.current_sub + step).min(target_sub);
        } else if self.current_sub > target_sub {
            self.current_sub = (self.current_sub - step).max(target_sub);
        }
        match vocal {
            Some(v) if self.current_sub > 0.0 => original - self.current_sub * v,
            _ => original,
        }
    }
}

impl Default for KaraokeMixer {
    fn default() -> Self {
        Self::new()
    }
}

/// Pinned model metadata for on-demand karaoke model downloads.
#[derive(Clone, Debug)]
pub struct KaraokeModelSpec {
    pub filename: String,
    pub url: String,
    pub sha256: String,
    pub size_bytes: Option<u64>,
}

/// Pinned HTDemucs fine-tuned vocals ONNX model (MIT license, 44.1 kHz stereo, 7.8 s windows).
/// Source: https://huggingface.co/StemSplitio/htdemucs-ft-vocals-onnx
pub fn pinned_model() -> KaraokeModelSpec {
    KaraokeModelSpec {
        filename: "htdemucs_ft_vocals.onnx".into(),
        url: "https://huggingface.co/StemSplitio/htdemucs-ft-vocals-onnx/resolve/main/htdemucs_ft_vocals.onnx".into(),
        sha256: "8c5d5e2da1f27050240bb80236673307ee3b40d4b064066d9350f4d64bfd544d".into(),
        size_bytes: Some(316_446_953),
    }
}

/// Returns the cached path for `spec` inside `cache_dir` (which is typically `<cache>/models`).
pub fn model_cache_path(cache_dir: &Path, spec: &KaraokeModelSpec) -> PathBuf {
    cache_dir.join(&spec.filename)
}

async fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<bool> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;

    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("open cached model {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await.context("read cached model")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = format!("{:x}", hasher.finalize());
    Ok(digest.eq_ignore_ascii_case(expected_hex))
}

/// Ensures the karaoke model described by `spec` is present in `cache_dir`, downloading it
/// to a temporary file, verifying its SHA-256 digest, and atomically renaming it into place.
pub async fn ensure_model(
    client: &reqwest::Client,
    cache_dir: &Path,
    spec: &KaraokeModelSpec,
    cancel: Arc<AtomicBool>,
    on_progress: impl Fn(u64, Option<u64>) + Send + Sync,
) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;

    let final_path = model_cache_path(cache_dir, spec);
    if tokio::fs::metadata(&final_path)
        .await
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    {
        if verify_file_sha256(&final_path, &spec.sha256).await? {
            return Ok(final_path);
        }
        let _ = tokio::fs::remove_file(&final_path).await;
    }

    if cancel.load(Ordering::Acquire) {
        bail!("karaoke model download cancelled");
    }

    tokio::fs::create_dir_all(cache_dir)
        .await
        .with_context(|| format!("create model cache directory {}", cache_dir.display()))?;

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp_path = cache_dir.join(format!(
        ".{}.part.{}.{}",
        spec.filename,
        std::process::id(),
        nonce
    ));

    let download_res: Result<()> = async {
        let mut response = client
            .get(&spec.url)
            .send()
            .await
            .context("request karaoke model download")?
            .error_for_status()
            .context("karaoke model download returned error status")?;

        let total = response.content_length().or(spec.size_bytes);
        let mut file = tokio::fs::File::create(&temp_path)
            .await
            .context("create temporary model file")?;
        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;

        while let Some(chunk) = response
            .chunk()
            .await
            .context("read karaoke model download chunk")?
        {
            if cancel.load(Ordering::Acquire) {
                bail!("karaoke model download cancelled");
            }
            file.write_all(&chunk)
                .await
                .context("write karaoke model chunk")?;
            hasher.update(&chunk);
            downloaded += chunk.len() as u64;
            on_progress(downloaded, total);
        }

        if cancel.load(Ordering::Acquire) {
            bail!("karaoke model download cancelled");
        }

        file.flush().await.context("flush temporary model file")?;
        drop(file);

        let actual: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if !actual.eq_ignore_ascii_case(&spec.sha256) {
            bail!(
                "karaoke model checksum mismatch for {}: expected {}, got {}",
                spec.filename,
                spec.sha256,
                actual
            );
        }

        tokio::fs::rename(&temp_path, &final_path)
            .await
            .context("rename verified karaoke model into cache")?;
        Ok(())
    }
    .await;

    if let Err(err) = download_res {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(err);
    }

    Ok(final_path)
}

fn resolve_ort_dylib() -> PathBuf {
    if let Ok(path) = std::env::var("ORT_DYLIB_PATH")
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }
    #[cfg(target_os = "macos")]
    const LIB_NAME: &str = "libonnxruntime.dylib";
    #[cfg(not(target_os = "macos"))]
    const LIB_NAME: &str = "libonnxruntime.so";

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        #[cfg(target_os = "macos")]
        {
            // Inside Sonora.app/Contents/MacOS/sonora -> ../Frameworks/libonnxruntime.dylib
            let framework = dir.join("../Frameworks").join(LIB_NAME);
            if framework.exists() {
                return framework;
            }
        }
        let sibling = dir.join(LIB_NAME);
        if sibling.exists() {
            return sibling;
        }
        #[cfg(not(target_os = "macos"))]
        {
            let lib_dir = dir.join("../lib").join(LIB_NAME);
            if lib_dir.exists() {
                return lib_dir;
            }
        }
    }
    PathBuf::from(LIB_NAME)
}

/// Real ONNX Runtime vocal separator backed by HTDemucs (`htdemucs_ft_vocals.onnx`).
pub struct OrtVocalSeparator {
    session: ort::session::Session,
    segment_len: usize,
}

impl OrtVocalSeparator {
    pub fn load(model_path: &Path) -> Result<Self> {
        let dylib = resolve_ort_dylib();
        let env = ort::init_from(&dylib)
            .map_err(|e| anyhow::anyhow!("load ONNX Runtime library ({}): {e}", dylib.display()))?
            .with_name("sonora-karaoke")
            .build()
            .map_err(|e| anyhow::anyhow!("create ONNX Runtime environment: {e}"))?;
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut builder = ort::session::Session::builder(&env)
            .map_err(|e| anyhow::anyhow!("create ONNX Runtime session builder: {e}"))?;
        #[cfg(target_os = "macos")]
        {
            // Prefer CoreML on Apple Silicon / macOS with automatic CPU fallback.
            builder = builder
                .with_execution_providers([ort::ep::CoreML::default().build()])
                .map_err(|e| anyhow::anyhow!("configure CoreML execution provider: {e}"))?;
        }
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 4))
            .unwrap_or(2);
        let session = builder
            .with_intra_threads(threads)
            .map_err(|e| anyhow::anyhow!("configure intra-op threads: {e}"))?
            .commit_from_file(model_path)
            .map_err(|e| anyhow::anyhow!("load ONNX model from {}: {e}", model_path.display()))?;
        Ok(Self {
            session,
            segment_len: DEFAULT_SEGMENT_LEN,
        })
    }

    pub fn factory(model_path: PathBuf) -> SeparatorFactory {
        Arc::new(move || Ok(Box::new(Self::load(&model_path)?)))
    }
}

impl VocalSeparator for OrtVocalSeparator {
    fn segment_len(&self) -> usize {
        self.segment_len
    }

    fn vocals(&mut self, stereo_44k: &[f32]) -> Result<Vec<f32>> {
        let seg = self.segment_len;
        if stereo_44k.len() != seg * 2 {
            bail!(
                "expected {} interleaved stereo samples, got {}",
                seg * 2,
                stereo_44k.len()
            );
        }

        // Convert interleaved [L0, R0, ...] to planar [L..., R...] and compute
        // Demucs reference normalization (mean/std of mono reference (L + R) / 2).
        let mut planar = vec![0.0f32; seg * 2];
        let mut sum = 0.0f64;
        for i in 0..seg {
            let l = stereo_44k[i * 2];
            let r = stereo_44k[i * 2 + 1];
            planar[i] = l;
            planar[seg + i] = r;
            sum += 0.5 * (f64::from(l) + f64::from(r));
        }
        let mean = (sum / seg as f64) as f32;
        let mut var = 0.0f64;
        for i in 0..seg {
            let m = 0.5 * (planar[i] + planar[seg + i]) - mean;
            var += f64::from(m) * f64::from(m);
        }
        let std = (var / seg as f64).sqrt() as f32;
        let denom = std + 1e-8;
        for v in &mut planar {
            *v = (*v - mean) / denom;
        }

        let input = ort::value::Tensor::from_array(([1usize, 2, seg], planar))
            .context("build ONNX input tensor")?;
        let outputs = self
            .session
            .run(ort::inputs!["mix" => input])
            .context("run HTDemucs ONNX inference")?;

        let (shape, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .context("extract ONNX vocals tensor")?;

        // Support both 4-stem output (1, 4, 2, seg) with vocals at stem index 3
        // and vocals-only output (1, 2, seg).
        let (left, right) = match shape.as_ref() {
            [1, 4, 2, s] if *s as usize == seg => {
                let vocals_offset = 3 * 2 * seg;
                (
                    &data[vocals_offset..vocals_offset + seg],
                    &data[vocals_offset + seg..vocals_offset + 2 * seg],
                )
            }
            [1, 2, s] if *s as usize == seg => (&data[..seg], &data[seg..2 * seg]),
            other => bail!("unexpected HTDemucs output tensor shape: {other:?}"),
        };

        let mut interleaved = Vec::with_capacity(seg * 2);
        for i in 0..seg {
            interleaved.push(left[i] * std + mean);
            interleaved.push(right[i] * std + mean);
        }
        Ok(interleaved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct CountingSep {
        seg: usize,
        calls: Arc<AtomicUsize>,
    }

    impl VocalSeparator for CountingSep {
        fn segment_len(&self) -> usize {
            self.seg
        }

        fn vocals(&mut self, stereo_44k: &[f32]) -> Result<Vec<f32>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(stereo_44k.iter().map(|&s| s * 0.5).collect())
        }
    }

    #[test]
    fn worker_drops_already_played_packets_and_catches_up() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let factory: SeparatorFactory = Arc::new(move || {
            Ok(Box::new(CountingSep {
                seg: 1024,
                calls: c.clone(),
            }))
        });
        let epoch = Arc::new(AtomicU64::new(1));
        let worker = KaraokeWorker::spawn(factory, epoch, Arc::new(|_| {}));

        // Submit 4 packets marked already-played (expired) — worker must skip them without inference.
        for _ in 0..4 {
            let slot = VocalSlot::new();
            slot.mark_expired();
            worker.submit_packet(1, 1, 44_100, 2, vec![0.5; 2048], slot);
        }
        worker.wait_idle();
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "expired packets must be dropped without running separator"
        );

        // Now submit fresh unplayed packets and verify separation recovers immediately.
        let fresh_slot = VocalSlot::new();
        worker.submit_packet(1, 1, 44_100, 2, vec![0.5; 2048], fresh_slot.clone());
        worker.end_track(1, 1);
        worker.wait_idle();
        assert!(
            fresh_slot.is_ready(),
            "fresh unplayed packet must be separated after dropping expired backlog"
        );
        assert!(calls.load(Ordering::Relaxed) >= 1);
    }

    #[test]
    fn mixer_pre_gap_fade_reaches_original_smoothly_without_step() {
        let mut mixer = KaraokeMixer::new();
        let rate = 44_100;
        let channels = 2;
        // Ramp into full subtraction (current_sub -> 1.0) first.
        for _ in 0..40_000 {
            mixer.mix_sample(1.0, Some(0.8), true, 0.0, rate, channels);
        }
        // Now simulate a 2048-sample packet whose next packet is missing vocals.
        let total = 2048usize;
        let mut prev = mixer.mix_sample(1.0, Some(0.8), true, 0.0, rate, channels);
        let mut max_step = 0.0f32;
        for i in 0..total {
            let remaining = total - i;
            let cur = mixer.mix_sample_with_fade(
                1.0,
                Some(0.8),
                true,
                0.0,
                Some(remaining),
                rate,
                channels,
            );
            max_step = max_step.max((cur - prev).abs());
            prev = cur;
        }
        // First sample of the missing-vocals packet returns original (1.0).
        let next_packet_sample = mixer.mix_sample(1.0, None, true, 0.0, rate, channels);
        let boundary_jump = (next_packet_sample - prev).abs();
        assert!(
            max_step < 0.01,
            "pre-gap ramp should be smooth per sample, got max_step={max_step}"
        );
        assert!(
            boundary_jump < 0.01,
            "transition into missing-vocals packet must not click, got boundary_jump={boundary_jump}"
        );
    }

    #[test]
    fn worker_preload_initializes_separator_before_first_packet() {
        let loaded = Arc::new(AtomicUsize::new(0));
        let l = loaded.clone();
        let factory: SeparatorFactory = Arc::new(move || {
            l.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(CountingSep {
                seg: 1024,
                calls: Arc::new(AtomicUsize::new(0)),
            }))
        });
        let epoch = Arc::new(AtomicU64::new(1));
        let worker = KaraokeWorker::spawn(factory, epoch, Arc::new(|_| {}));
        worker.preload();
        worker.wait_idle();
        assert_eq!(
            loaded.load(Ordering::Relaxed),
            1,
            "preload() must initialize separator before any packets arrive"
        );
    }
}
