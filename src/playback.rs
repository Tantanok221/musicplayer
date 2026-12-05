use crate::{
    listening::{AudibleListen, AudioProgress, ListenReport, ListenSession, ListenTracker},
    model::*,
    server::Server,
    visualizer::{FFT_SIZE, SampleTap},
};
use anyhow::Result;
use flume::{Receiver, Sender};
use rodio::cpal::traits::{DeviceTrait, HostTrait};
use rodio::{Decoder, Source};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use stream_download::{Settings, StreamDownload, storage::temp::TempStorageProvider};

const CHUNK: usize = 2048;
/// How long playback may sit buffering with no audio before it stops with an error.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// After this much buffering, pressing Play reconnects instead of waiting on the stalled stream.
const STALL_RECONNECT: Duration = Duration::from_secs(4);
#[cfg(target_os = "macos")]
const OUTPUT_INTERRUPTED: &str =
    "Audio output changed or Mac woke from sleep. Press Play to resume.";
#[cfg(not(target_os = "macos"))]
const OUTPUT_INTERRUPTED: &str =
    "Audio output changed or the computer woke from sleep. Press Play to resume.";
/// How long the running stream has waited for audio while playing. A pause stops
/// this clock without resetting it: pressing Play on a stream that was stuck
/// still reconnects, but a brief wait before a long pause never becomes one.
#[derive(Debug, Default)]
struct Stall {
    since: Option<Instant>,
    before: Duration,
}
impl Stall {
    /// Audio is flowing again, or a new stream started.
    fn clear(&mut self) {
        *self = Self::default();
    }
    /// Playing with no audio: counts this moment and returns the total wait.
    fn waiting(&mut self, now: Instant) -> Duration {
        let since = *self.since.get_or_insert(now);
        self.before + now.saturating_duration_since(since)
    }
    fn pause(&mut self, now: Instant) {
        if let Some(since) = self.since.take() {
            self.before += now.saturating_duration_since(since);
        }
    }
    fn elapsed(&self, now: Instant) -> Duration {
        self.before
            + self
                .since
                .map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }
}
/// The longest wait for the server to start sending a track.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);
mod output;
mod queue;
pub use queue::QueueEdit;
use queue::{QueueEdits, ShuffleOrder};

#[cfg(feature = "test-support")]
pub mod test_support;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AudioFormat {
    rate: rodio::SampleRate,
    channels: rodio::ChannelCount,
}
impl AudioFormat {
    fn of(source: &impl Source) -> Self {
        Self {
            rate: source.sample_rate(),
            channels: source.channels(),
        }
    }
    fn samples_per_second(self) -> u64 {
        u64::from(self.rate.get()) * u64::from(self.channels.get())
    }
    fn chunk_size(self) -> usize {
        let channels = usize::from(self.channels.get());
        CHUNK.max(channels) / channels * channels
    }
}

type HttpDecoder = Decoder<StreamDownload<TempStorageProvider>>;

/// Where queued music goes relative to what is playing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// Right after the current track.
    Next,
    /// After the last queued track of the current track's album run.
    AfterAlbum,
    /// At the end of the queue.
    Last,
}

#[derive(Clone)]
pub enum PlayerCommand {
    Server(Server),
    Replace(Vec<Arc<Track>>, usize),
    Restore(Vec<Arc<Track>>, usize, f64, Option<ListenSession>),
    /// Restore an account's queue and change its persistence owner atomically.
    RestoreAccount {
        namespace: String,
        tracks: Vec<Arc<Track>>,
        index: usize,
        position: f64,
        listen: Option<ListenSession>,
        shuffle_positions: Option<Vec<usize>>,
    },
    Insert(Vec<Arc<Track>>, Placement),
    Remove(usize),
    Move(usize, usize),
    EditQueue(u64, QueueEdit),
    UndoQueue,
    Toggle,
    Play,
    Pause,
    Next,
    JumpTo(usize),
    Previous,
    Seek(f64),
    Preferences(Box<Preferences>),
    UpdateTrack(Arc<Track>),
    /// A rescan gave a queued song a new ID: replace the old ID's entries.
    RetagTrack(String, Arc<Track>),
    SaveQueue(Sender<SavedQueue>),
    /// Sets (or clears) the verified ONNX model path used for real-time karaoke separation.
    KaraokeModel(Option<std::path::PathBuf>),
    /// Reports download/availability status from the service worker so snapshots stay in sync.
    KaraokeStatus(crate::karaoke::KaraokeStatus),
    /// Live vocal gain preview while dragging the slider (persisted on release).
    KaraokeVocalGain(f32),
    Retry,
    ClearError,
    Shutdown,
}
#[derive(Clone, Debug)]
pub enum PlayerEvent {
    Snapshot(PlaybackSnapshot),
    Persist(String, SavedQueue),
    Scrobble(ListenReport),
    KaraokeStatus(crate::karaoke::KaraokeStatus),
    Error(String),
}

#[derive(Clone)]
pub struct PlayerHandle {
    tx: Sender<PlayerCommand>,
    clock: Arc<Clock>,
}
impl PlayerHandle {
    /// A silent command endpoint for controlled application tests. No actors,
    /// devices, decoders, network requests or OS media controls are started.
    #[cfg(feature = "test-support")]
    pub(crate) fn controlled() -> (Self, Receiver<PlayerCommand>) {
        let (tx, rx) = flume::unbounded();
        (
            Self {
                tx,
                clock: Arc::new(Clock::default()),
            },
            rx,
        )
    }

    pub fn send(&self, command: PlayerCommand) {
        let _ = self.tx.send(command);
    }
    /// Fills `out` with the latest output window and returns its sample rate,
    /// or `None` while nothing is audible.
    pub fn spectrum_input(&self, out: &mut [f32; FFT_SIZE]) -> Option<u32> {
        if self.clock.playing.load(Ordering::Relaxed)
            && !self.clock.buffering.load(Ordering::Relaxed)
        {
            Some(self.clock.tap.latest(out)).filter(|rate| *rate > 0)
        } else {
            None
        }
    }
    pub fn start(runtime: tokio::runtime::Handle) -> (Self, Receiver<PlayerEvent>) {
        let (tx, rx) = flume::unbounded();
        let (events, event_rx) = flume::unbounded();
        let clock = Arc::new(Clock::default());
        let playback_clock = clock.clone();
        std::thread::Builder::new()
            .name("sonora-player".into())
            .spawn(move || {
                if let Err(error) = run(
                    rx,
                    events.clone(),
                    runtime,
                    playback_clock,
                    PlaybackPlatform::Native,
                ) {
                    let _ =
                        events.send(PlayerEvent::Error(format!("Audio unavailable: {error:#}")));
                }
            })
            .expect("Could not start player thread");
        (Self { tx, clock }, event_rx)
    }
}

type CancelDownload = Box<dyn Fn() + Send>;
struct Clock {
    listen_tx: Sender<AudioProgress>,
    listen_rx: Receiver<AudioProgress>,
    karaoke_status_tx: Sender<crate::karaoke::KaraokeStatus>,
    karaoke_status_rx: Receiver<crate::karaoke::KaraokeStatus>,
    epoch: Arc<AtomicU64>,
    active: AtomicUsize,
    active_listen: AtomicU64,
    boundary: AtomicU64,
    samples: AtomicU64,
    samples_per_second: AtomicU64,
    position_base: AtomicU64,
    playing: AtomicBool,
    buffering: AtomicBool,
    finished: AtomicBool,
    volume: AtomicU64,
    karaoke_enabled: AtomicBool,
    vocal_gain: AtomicU32,
    tap: SampleTap,
    /// Cancels each HTTP download by the epoch that opened it. A stalled download
    /// blocks its decoder's reads, so stale ones must be cancelled to release them.
    downloads: Mutex<Vec<(u64, CancelDownload)>>,
}
impl Default for Clock {
    fn default() -> Self {
        let (listen_tx, listen_rx) = flume::unbounded();
        let (karaoke_status_tx, karaoke_status_rx) = flume::unbounded();
        Self {
            listen_tx,
            listen_rx,
            karaoke_status_tx,
            karaoke_status_rx,
            epoch: Arc::new(AtomicU64::new(0)),
            active: AtomicUsize::new(usize::MAX),
            active_listen: AtomicU64::new(0),
            boundary: AtomicU64::new(0),
            samples: AtomicU64::new(0),
            samples_per_second: AtomicU64::new(1),
            position_base: AtomicU64::new(0),
            playing: AtomicBool::new(false),
            buffering: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            volume: AtomicU64::new(0.7f64.to_bits()),
            karaoke_enabled: AtomicBool::new(false),
            vocal_gain: AtomicU32::new(0.0f32.to_bits()),
            tap: SampleTap::default(),
            downloads: Mutex::default(),
        }
    }
}
impl Clock {
    fn position(&self) -> f64 {
        f64::from_bits(self.position_base.load(Ordering::Relaxed))
            + self.samples.load(Ordering::Relaxed) as f64
                / self.samples_per_second.load(Ordering::Relaxed).max(1) as f64
    }
    fn track_download(&self, epoch: u64, source: &StreamDownload<TempStorageProvider>) {
        let token = source.cancellation_token();
        let mut downloads = self.downloads.lock().unwrap();
        // Checked under the lock, so a concurrent `cancel_stale_downloads` cannot miss it.
        if self.epoch.load(Ordering::Acquire) == epoch {
            downloads.push((epoch, Box::new(move || token.cancel())));
        } else {
            token.cancel();
        }
    }
    /// Unblocks decoders from earlier epochs, which may be waiting on a dead connection.
    fn cancel_stale_downloads(&self) {
        let mut downloads = self.downloads.lock().unwrap();
        let epoch = self.epoch.load(Ordering::Acquire);
        downloads.retain(|(started, cancel)| {
            let current = *started == epoch;
            if !current {
                cancel();
            }
            current
        });
    }
}
/// Resolves once the player has moved on from `epoch`.
async fn superseded(clock: Arc<Clock>, epoch: u64) {
    while clock.epoch.load(Ordering::Acquire) == epoch {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
/// Aborts a prefetch when the decoder exits early; a finished download is dropped and cancelled.
struct Prefetch(Option<tokio::task::JoinHandle<Result<StreamDownload<TempStorageProvider>>>>);
impl Drop for Prefetch {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}
struct Packet {
    listen: Option<Arc<AudibleListen>>,
    epoch: u64,
    index: usize,
    position: Option<f64>,
    format: AudioFormat,
    samples: Vec<f32>,
    vocals: Option<Arc<crate::karaoke::VocalSlot>>,
    end: bool,
}
struct BufferedAudio {
    clock: Arc<Clock>,
    rx: Receiver<Packet>,
    format: AudioFormat,
    format_changes: Sender<Packet>,
    pending: Option<Packet>,
    waiting_format: Option<u64>,
    reported: usize,
    listen_started_ms: i64,
    packet: Option<Packet>,
    packet_vocals: Option<Vec<f32>>,
    karaoke: crate::karaoke::KaraokeMixer,
    offset: usize,
    visual_sum: f32,
    visual_channel: u16,
    visual_epoch: u64,
}
impl BufferedAudio {
    fn new(
        clock: Arc<Clock>,
        rx: Receiver<Packet>,
        format_changes: Sender<Packet>,
        format: AudioFormat,
        first: Option<Packet>,
    ) -> Self {
        Self {
            clock,
            rx,
            format,
            format_changes,
            pending: first,
            waiting_format: None,
            reported: 0,
            listen_started_ms: 0,
            packet: None,
            packet_vocals: None,
            karaoke: crate::karaoke::KaraokeMixer::new(),
            offset: 0,
            visual_sum: 0.,
            visual_channel: 0,
            visual_epoch: 0,
        }
    }
}
impl BufferedAudio {
    fn report_progress(&mut self) {
        if self.offset > self.reported
            && let Some(packet) = &self.packet
        {
            if let Some(listen) = &packet.listen {
                let _ = self.clock.listen_tx.send(AudioProgress {
                    listen: listen.clone(),
                    seconds: (self.offset - self.reported) as f64
                        / self.format.samples_per_second() as f64,
                    started_ms: self.listen_started_ms,
                    epoch: packet.epoch,
                });
            }
            self.reported = self.offset;
        }
    }
}
impl Drop for BufferedAudio {
    fn drop(&mut self) {
        self.report_progress();
    }
}
fn drain_listens(
    clock: &Clock,
    tracker: &mut ListenTracker,
    current: &mut Option<u64>,
    events: &Sender<PlayerEvent>,
) {
    for progress in clock.listen_rx.try_iter() {
        if progress.epoch == clock.epoch.load(Ordering::Acquire) {
            *current = Some(progress.listen.id);
        }
        for report in tracker.observe(progress) {
            let _ = events.send(PlayerEvent::Scrobble(report));
        }
    }
}
impl Iterator for BufferedAudio {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if !self.clock.playing.load(Ordering::Relaxed) {
            self.report_progress();
            return Some(0.);
        }
        let epoch = self.clock.epoch.load(Ordering::Acquire);
        if self.visual_epoch != epoch {
            self.visual_epoch = epoch;
            self.visual_sum = 0.;
            self.visual_channel = 0;
            self.waiting_format = None;
            self.packet_vocals = None;
            self.karaoke.reset();
            self.clock.tap.reset();
        }
        if self.waiting_format == Some(epoch) {
            return Some(0.);
        }
        if self.packet.as_ref().is_some_and(|p| p.epoch != epoch) {
            self.report_progress();
            self.packet = None;
            self.packet_vocals = None;
            self.offset = 0;
        }
        if self
            .packet
            .as_ref()
            .is_none_or(|p| self.offset >= p.samples.len())
        {
            self.report_progress();
            self.packet = None;
            self.packet_vocals = None;
            while let Some(packet) = self.pending.take().or_else(|| self.rx.try_recv().ok()) {
                if packet.epoch != epoch {
                    continue;
                }
                if packet.end {
                    self.clock.finished.store(true, Ordering::Release);
                    return Some(0.);
                }
                if packet.format != self.format {
                    // The player actor reopens the output at the next source's format.
                    // Hand off the complete first packet without consuming any samples.
                    self.waiting_format = Some(epoch);
                    self.clock.buffering.store(true, Ordering::Relaxed);
                    let _ = self.format_changes.send(packet);
                    return Some(0.);
                }
                if packet.position.is_some() {
                    self.listen_started_ms = chrono::Utc::now().timestamp_millis();
                    if let Some(listen) = &packet.listen {
                        self.clock.active_listen.store(listen.id, Ordering::Relaxed);
                        let _ = self.clock.listen_tx.send(AudioProgress {
                            listen: listen.clone(),
                            seconds: 0.,
                            started_ms: self.listen_started_ms,
                            epoch: packet.epoch,
                        });
                    }
                }
                if let Some(position) = packet.position {
                    self.clock
                        .position_base
                        .store(position.to_bits(), Ordering::Relaxed);
                    self.clock.samples.store(0, Ordering::Relaxed);
                    self.clock
                        .samples_per_second
                        .store(self.format.samples_per_second(), Ordering::Relaxed);
                    self.clock.active.store(packet.index, Ordering::Release);
                    self.clock.boundary.fetch_add(1, Ordering::Release);
                }
                self.clock.active.store(packet.index, Ordering::Release);
                self.clock.tap.set_rate(self.format.rate.get());
                let karaoke_on = self.clock.karaoke_enabled.load(Ordering::Relaxed);
                let vocals = match packet.vocals.as_ref() {
                    Some(slot) => match slot.try_take() {
                        Some(v) => Some(v),
                        None => {
                            if karaoke_on {
                                slot.mark_expired();
                            }
                            None
                        }
                    },
                    None => None,
                };
                if let Some(status) = self.karaoke.on_packet(karaoke_on, vocals.is_some()) {
                    let _ = self.clock.karaoke_status_tx.send(status);
                }
                self.packet_vocals = vocals;
                self.packet = Some(packet);
                self.offset = 0;
                self.reported = 0;
                break;
            }
        }
        if let Some(packet) = &self.packet
            && let Some(sample) = packet.samples.get(self.offset)
        {
            let karaoke_on = self.clock.karaoke_enabled.load(Ordering::Relaxed);
            if karaoke_on && self.packet_vocals.is_some() && self.pending.is_none() {
                self.pending = self.rx.try_recv().ok();
            }
            let fade_out_samples = if karaoke_on
                && self.packet_vocals.is_some()
                && self.pending.as_ref().is_some_and(|next| {
                    next.epoch == epoch
                        && !next.end
                        && next.vocals.as_ref().is_some_and(|s| !s.is_ready())
                }) {
                Some(packet.samples.len().saturating_sub(self.offset))
            } else {
                None
            };
            let vocal = self
                .packet_vocals
                .as_ref()
                .and_then(|v| v.get(self.offset).copied());
            self.offset += 1;
            self.clock.samples.fetch_add(1, Ordering::Relaxed);
            self.clock.buffering.store(false, Ordering::Relaxed);
            let vocal_gain = f32::from_bits(self.clock.vocal_gain.load(Ordering::Relaxed));
            let mixed = self.karaoke.mix_sample_with_fade(
                *sample,
                vocal,
                karaoke_on,
                vocal_gain,
                fade_out_samples,
                self.format.rate.get(),
                self.format.channels.get(),
            );
            let volume = f64::from_bits(self.clock.volume.load(Ordering::Relaxed)) as f32;
            let output = mixed * volume;
            self.visual_sum += output;
            self.visual_channel += 1;
            let channels = self.format.channels.get();
            if self.visual_channel >= channels {
                self.clock.tap.push(self.visual_sum / f32::from(channels));
                self.visual_sum = 0.;
                self.visual_channel = 0;
            }
            if self.offset == packet.samples.len() {
                self.report_progress();
            }
            return Some(output);
        }
        self.clock.buffering.store(true, Ordering::Relaxed);
        Some(0.)
    }
}
impl Source for BufferedAudio {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> rodio::ChannelCount {
        self.format.channels
    }
    fn sample_rate(&self) -> rodio::SampleRate {
        self.format.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

/// Resolves Smart mode against the queue: one album keeps its intended
/// dynamics, while mixed queues level every track.
pub fn effective_gain_mode(mode: &GainMode, queue: &[Arc<Track>]) -> GainMode {
    match mode {
        GainMode::Smart => {
            let album = queue.first().map(|track| track.album_id.as_str());
            if album.is_some_and(|album| {
                !album.is_empty() && queue.iter().all(|track| track.album_id == album)
            }) {
                GainMode::Album
            } else {
                GainMode::Track
            }
        }
        mode => mode.clone(),
    }
}

/// Real tags sit far inside this range; clamping keeps a corrupt tag from
/// overflowing the gain factor to infinity and turning samples into NaN.
const MAX_REPLAY_GAIN_DB: f32 = 60.;

pub fn replay_gain(gain: Option<&ReplayGain>, mode: &GainMode) -> f32 {
    let Some(gain) = gain else {
        return 1.;
    };
    let (db, peak) = match mode {
        GainMode::Off => return 1.,
        GainMode::Track | GainMode::Smart => (gain.track_gain, gain.track_peak),
        GainMode::Album => {
            if gain.album_gain.is_some() {
                (gain.album_gain, gain.album_peak)
            } else {
                (gain.track_gain, gain.track_peak)
            }
        }
    };
    let db = db
        .filter(|v| v.is_finite())
        .map_or(0., |v| v.clamp(-MAX_REPLAY_GAIN_DB, MAX_REPLAY_GAIN_DB));
    let mut factor = 10f32.powf(db / 20.);
    if let Some(peak) = peak.filter(|p| p.is_finite() && *p > 0.) {
        factor = factor.min(1. / peak);
    }
    factor
}

async fn stream(server: &Server, track: &Track) -> Result<StreamDownload<TempStorageProvider>> {
    let params = [("id", track.id.clone()), ("format", "raw".into())];
    let url = server.url("stream", &params)?;
    let open = StreamDownload::new_http(
        url,
        TempStorageProvider::with_prefix("sonora-audio-"),
        Settings::default()
            .prefetch_bytes(128 * 1024)
            .retry_timeout(Duration::from_secs(15)),
    );
    match tokio::time::timeout(OPEN_TIMEOUT, open).await {
        Ok(Ok(source)) => Ok(source),
        Ok(Err(_)) | Err(_) => Err(anyhow::anyhow!(UNREACHABLE)),
    }
}
const UNREACHABLE: &str = "Cannot reach the server";
fn decoder(source: StreamDownload<TempStorageProvider>, suffix: &str) -> Result<HttpDecoder> {
    let mut builder = Decoder::builder()
        .with_seekable(true)
        .with_gapless(true)
        .with_hint(suffix);
    if let Some(len) = source.content_length() {
        builder = builder.with_byte_len(len);
    }
    Ok(builder.with_data(source).build()?)
}

fn send_packet(tx: &Sender<Packet>, mut packet: Packet, clock: &Clock) -> bool {
    loop {
        if clock.epoch.load(Ordering::Acquire) != packet.epoch {
            return false;
        }
        match tx.send_timeout(packet, Duration::from_millis(50)) {
            Ok(()) => return true,
            Err(flume::SendTimeoutError::Timeout(value)) => packet = value,
            Err(_) => return false,
        }
    }
}

/// Target lookahead ahead of `bounded(96)` when karaoke is enabled: covers one
/// HTDemucs 7.8 s window plus one ~5.85 s hop plus inference headroom so steady-state
/// packets always have separated vocals ready before playback reaches them.
const KARAOKE_LOOKAHEAD_SECS: usize = 16;

#[derive(Default)]
struct KaraokeLookahead {
    queue: std::collections::VecDeque<(Packet, usize)>,
    buffered_frames: usize,
}

impl KaraokeLookahead {
    fn drain_ready(&mut self, tx: &Sender<Packet>, clock: &Clock, epoch: u64) -> bool {
        while let Some((packet, frames)) = self.queue.pop_front() {
            if clock.epoch.load(Ordering::Acquire) != epoch {
                return false;
            }
            match tx.try_send(packet) {
                Ok(()) => {
                    self.buffered_frames = self.buffered_frames.saturating_sub(frames);
                }
                Err(flume::TrySendError::Full(packet)) => {
                    self.queue.push_front((packet, frames));
                    return true;
                }
                Err(flume::TrySendError::Disconnected(_)) => return false,
            }
        }
        true
    }

    fn push(
        &mut self,
        packet: Packet,
        tx: &Sender<Packet>,
        clock: &Clock,
        epoch: u64,
        target_frames: usize,
    ) -> bool {
        if target_frames == 0 && self.queue.is_empty() {
            return send_packet(tx, packet, clock);
        }
        let channels = usize::from(packet.format.channels.get()).max(1);
        let frames = packet.samples.len() / channels;
        self.buffered_frames += frames;
        self.queue.push_back((packet, frames));
        if !self.drain_ready(tx, clock, epoch) {
            return false;
        }
        while self.buffered_frames > target_frames {
            let Some((front, front_frames)) = self.queue.pop_front() else {
                break;
            };
            self.buffered_frames = self.buffered_frames.saturating_sub(front_frames);
            if !send_packet(tx, front, clock) {
                return false;
            }
        }
        true
    }

    fn flush_all(&mut self, tx: &Sender<Packet>, clock: &Clock) -> bool {
        while let Some((front, front_frames)) = self.queue.pop_front() {
            self.buffered_frames = self.buffered_frames.saturating_sub(front_frames);
            if !send_packet(tx, front, clock) {
                return false;
            }
        }
        true
    }
}

/// The queue and repeat mode a running decoder follows. The player edits it in
/// place so repeat, shuffle, and queue additions apply at the next track
/// boundary without restarting the audible track.
#[derive(Default)]
struct Plan {
    queue: Vec<Arc<Track>>,
    repeat: RepeatMode,
    /// Tracks the decoder has started in this epoch, and the latest one. The
    /// player rewrites that index when it reorders the queue around it.
    begun: u64,
    decoding: Option<(usize, String)>,
    finished: bool,
}
impl Plan {
    fn shared(queue: Vec<Arc<Track>>, repeat: RepeatMode) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            queue,
            repeat,
            ..Default::default()
        }))
    }

    fn next(&self, index: usize) -> Option<(usize, Arc<Track>)> {
        let next = match self.repeat {
            RepeatMode::One => index,
            _ if index + 1 < self.queue.len() => index + 1,
            RepeatMode::All => 0,
            RepeatMode::Off => return None,
        };
        self.queue.get(next).map(|track| (next, track.clone()))
    }

    fn commit(&mut self, index: usize, track: Option<&Arc<Track>>) {
        match track {
            Some(track) => {
                self.begun += 1;
                self.decoding = Some((index, track.id.clone()));
            }
            None => self.finished = true,
        }
    }

    /// Applies an edited queue and repeat mode. Returns false when the decoder
    /// has already moved past the audible track toward a different next track,
    /// or stopped where the edit now continues, so only a restart can honor it.
    fn retarget(
        &mut self,
        queue: &[Arc<Track>],
        repeat: RepeatMode,
        audible: Option<usize>,
        audible_begun: u64,
    ) -> bool {
        self.queue = queue.to_vec();
        self.repeat = repeat;
        let expected = audible
            .and_then(|index| self.next(index))
            .map(|(index, track)| (index, track.id.clone()));
        if self.begun > audible_begun.max(1) {
            self.decoding == expected
        } else {
            if let (Some(audible), Some((index, _))) = (audible, self.decoding.as_mut()) {
                *index = audible;
            }
            !self.finished || expected.is_none()
        }
    }
}

fn insertion_point(queue: &[Arc<Track>], index: Option<usize>, placement: Placement) -> usize {
    let Some(current) = index.filter(|i| *i < queue.len()) else {
        return if placement == Placement::Last {
            queue.len()
        } else {
            0
        };
    };
    match placement {
        Placement::Next => current + 1,
        Placement::AfterAlbum => {
            let album = &queue[current].album_id;
            if album.is_empty() {
                return current + 1;
            }
            current
                + 1
                + queue[current + 1..]
                    .iter()
                    .take_while(|track| &track.album_id == album)
                    .count()
        }
        Placement::Last => queue.len(),
    }
}

struct DecodeRequest {
    listen_id: u64,
    plan: Arc<Mutex<Plan>>,
    index: usize,
    position: f64,
    prefs: Preferences,
    server: Server,
    epoch: u64,
}
fn decode_queue(
    request: DecodeRequest,
    tx: Sender<Packet>,
    clock: Arc<Clock>,
    errors: Sender<(u64, String)>,
    runtime: tokio::runtime::Handle,
    karaoke: Option<crate::karaoke::KaraokeWorker>,
) {
    let DecodeRequest {
        mut listen_id,
        plan,
        mut index,
        mut position,
        prefs,
        server,
        epoch,
    } = request;
    // Start the next HTTP buffer while the current decoder still has queued PCM.
    let mut prefetched = Prefetch(None);
    let mut lookahead = KaraokeLookahead::default();
    let mut final_format = None;
    let mut current = {
        let mut plan = plan.lock().unwrap();
        let track = plan.queue.get(index).cloned();
        plan.commit(index, track.as_ref());
        track
    };
    while let Some(track) = current.take() {
        if clock.epoch.load(Ordering::Acquire) != epoch {
            return;
        }
        let next = plan.lock().unwrap().next(index);
        let prefetch = prefetched.0.take();
        // Waiting for the server must not outlive a pause, skip, or seek.
        let opened = runtime.block_on(async {
            tokio::select! {
                source = async {
                    match prefetch {
                        Some(task) => task.await.map_err(anyhow::Error::from).and_then(|v| v),
                        None => stream(&server, &track).await,
                    }
                } => Some(source),
                () = superseded(clock.clone(), epoch) => None,
            }
        });
        let Some(opened) = opened else {
            return;
        };
        let source = match opened {
            Ok(source) => source,
            Err(_) => {
                let _ = errors.send((
                    epoch,
                    format!(
                        "Cannot reach the server to play “{}”. Check your internet connection, then press Retry.",
                        track.title
                    ),
                ));
                return;
            }
        };
        clock.track_download(epoch, &source);
        let decoded = decoder(source, &track.suffix);
        if clock.epoch.load(Ordering::Acquire) != epoch {
            return;
        }
        let mut decoded = match decoded {
            Ok(d) => d,
            Err(_) => {
                let _=errors.send((epoch,format!("Could not decode the original audio for “{}”. Check the file format and connection, then retry. No transcoding was applied.",track.title)));
                return;
            }
        };
        if position > 0.
            && let Err(error) = decoded.try_seek(Duration::from_secs_f64(position))
        {
            let _ = errors.send((epoch, format!("Could not seek this track: {error}")));
            return;
        }
        if let Some((_, track)) = next.clone() {
            let server = server.clone();
            prefetched.0 = Some(runtime.spawn(async move { stream(&server, &track).await }));
        }
        let listen = Arc::new(AudibleListen {
            id: listen_id,
            account: server.account.namespace(),
            track: track.clone(),
        });
        // Chosen once per track so queue edits never change level mid-song.
        let mode = effective_gain_mode(&prefs.gain, &plan.lock().unwrap().queue);
        let gain = replay_gain(track.replay_gain.as_ref(), &mode);
        let format = AudioFormat::of(&decoded);
        final_format = Some(format);
        let mut pcm = decoded;
        let mut first = true;
        let mut submitted_karaoke = false;
        let track_seq = listen_id;
        loop {
            if clock.epoch.load(Ordering::Acquire) != epoch {
                return;
            }
            let samples = pcm
                .by_ref()
                .take(format.chunk_size())
                .map(|v| v * gain)
                .collect::<Vec<_>>();
            if samples.is_empty() {
                // A cancelled download ends the decoder early; that is not the end of the track.
                if clock.epoch.load(Ordering::Acquire) != epoch {
                    return;
                }
                break;
            }
            let karaoke_on = clock.karaoke_enabled.load(Ordering::Relaxed) && karaoke.is_some();
            let vocals = if karaoke_on && let Some(worker) = karaoke.as_ref() {
                let slot = crate::karaoke::VocalSlot::new();
                worker.submit_packet(
                    epoch,
                    track_seq,
                    format.rate.get(),
                    format.channels.get(),
                    samples.clone(),
                    slot.clone(),
                );
                submitted_karaoke = true;
                Some(slot)
            } else {
                None
            };
            let target_frames = if karaoke_on {
                format.rate.get() as usize * KARAOKE_LOOKAHEAD_SECS
            } else {
                0
            };
            if !lookahead.push(
                Packet {
                    listen: Some(listen.clone()),
                    epoch,
                    index,
                    position: first.then_some(position),
                    format,
                    samples,
                    vocals,
                    end: false,
                },
                &tx,
                &clock,
                epoch,
                target_frames,
            ) {
                return;
            }
            first = false;
        }
        if submitted_karaoke && let Some(worker) = karaoke.as_ref() {
            worker.end_track(epoch, track_seq);
        }
        position = 0.;
        // Choosing and recording the next track under one lock lets the player
        // tell whether an edit arrived before or after this decision.
        let planned = {
            let mut plan = plan.lock().unwrap();
            let planned = plan.next(plan.decoding.as_ref().map_or(index, |(at, _)| *at));
            plan.commit(
                planned.as_ref().map_or(index, |(next, _)| *next),
                planned.as_ref().map(|(_, track)| track),
            );
            planned
        };
        if planned.as_ref().map(|(_, track)| &track.id) != next.as_ref().map(|(_, track)| &track.id)
            && let Some(task) = prefetched.0.take()
        {
            task.abort();
        }
        if let Some((next, track)) = planned {
            listen_id = rand::random();
            index = next;
            current = Some(track);
        }
    }
    if !lookahead.flush_all(&tx, &clock) {
        return;
    }
    if let Some(format) = final_format {
        send_packet(
            &tx,
            Packet {
                listen: None,
                epoch,
                index,
                position: None,
                format,
                samples: vec![],
                vocals: None,
                end: true,
            },
            &clock,
        );
    }
}

fn default_output_id() -> Option<String> {
    rodio::cpal::default_host()
        .default_output_device()
        .and_then(|d| d.id().ok())
        .map(|id| id.to_string())
}
fn open_output(
    clock: Arc<Clock>,
    rx: Receiver<Packet>,
    errors: Sender<rodio::cpal::Error>,
    format_changes: Sender<Packet>,
    first: Packet,
) -> Result<rodio::MixerDeviceSink> {
    let format = first.format;
    let device = rodio::cpal::default_host()
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("No audio output device available"))?;
    let mut output = output::open_device(&device, format, errors)?;
    output.log_on_drop(false);
    let source = BufferedAudio::new(clock, rx, format_changes, format, Some(first));
    output
        .mixer()
        .add(output::adapt(source, output.config().sample_rate())?);
    Ok(output)
}

#[derive(PartialEq)]
struct SnapshotStamp {
    playing: bool,
    buffering: bool,
    position: u64,
    index: Option<usize>,
    revision: u64,
    error: Option<String>,
}
fn media_command(event: souvlaki::MediaControlEvent) -> Option<PlayerCommand> {
    use souvlaki::MediaControlEvent as M;
    Some(match event {
        M::Play => PlayerCommand::Play,
        M::Pause => PlayerCommand::Pause,
        M::Toggle => PlayerCommand::Toggle,
        M::Next => PlayerCommand::Next,
        M::Previous => PlayerCommand::Previous,
        M::SetPosition(p) => PlayerCommand::Seek(p.0.as_secs_f64()),
        _ => return None,
    })
}

#[cfg(feature = "test-support")]
type HeadlessOutput = Arc<Mutex<Option<String>>>;

enum PlaybackPlatform {
    Native,
    /// No media controls; the output device id is whatever the test scripts.
    #[cfg(feature = "test-support")]
    Headless(HeadlessOutput),
    /// Decoder requests go to the test, and the output device id is scripted.
    #[cfg(feature = "test-support")]
    Scripted(Sender<DecodeRequest>, HeadlessOutput),
}

impl PlaybackPlatform {
    fn output_id(&self) -> Option<String> {
        match self {
            Self::Native => default_output_id(),
            #[cfg(feature = "test-support")]
            Self::Headless(output) => output.lock().unwrap().clone(),
            #[cfg(feature = "test-support")]
            Self::Scripted(_, output) => output.lock().unwrap().clone(),
        }
    }

    fn media_controls(&self) -> Option<souvlaki::MediaControls> {
        match self {
            Self::Native => souvlaki::MediaControls::new(souvlaki::PlatformConfig {
                dbus_name: "sonora",
                display_name: "Sonora",
                hwnd: None,
            })
            .ok(),
            #[cfg(feature = "test-support")]
            Self::Headless(_) => None,
            #[cfg(feature = "test-support")]
            Self::Scripted(..) => None,
        }
    }
}

fn run(
    commands: Receiver<PlayerCommand>,
    events: Sender<PlayerEvent>,
    runtime: tokio::runtime::Handle,
    clock: Arc<Clock>,
    platform: PlaybackPlatform,
) -> Result<()> {
    let (pcm_tx, pcm_rx) = flume::bounded(96);
    let (error_tx, error_rx) = flume::unbounded();
    let (device_errors, device_error_rx) = flume::unbounded();
    let (format_changes, format_rx) = flume::unbounded::<Packet>();
    // Wait for decoded audio before opening a device: metadata can be incomplete.
    let mut output: Option<rodio::MixerDeviceSink> = None;
    let mut output_id = platform.output_id();
    let mut last_device_check = Instant::now();
    let mut queue: Vec<Arc<Track>> = Vec::new();
    let mut queue_account = String::new();
    let mut queue_edits = QueueEdits::default();
    let mut index = None;
    let mut base_position = 0.;
    let mut server: Option<Server> = None;
    let mut prefs = Preferences::default();
    let mut error = if output_id.is_none() {
        Some("No audio output available. Connect a device and retry.".into())
    } else {
        None
    };
    let mut last_snapshot = Instant::now();
    let mut last_persist = Instant::now();
    let mut last_boundary = 0;
    let mut revision = 0;
    let mut snapshot_stamp = None;
    let mut published_queue = Arc::new(Vec::new());
    let mut queue_dirty = true;
    let mut last_media = Instant::now();
    let mut media_playing = None;
    let mut tracker = ListenTracker::default();
    let mut listen_seed = None;
    let mut last_tick = Instant::now();
    let mut started = false;
    let mut plan = Plan::shared(Vec::new(), RepeatMode::Off);
    // The queue order before shuffling, kept in step with later edits.
    let mut original: Option<ShuffleOrder> = None;
    let mut plan_boundary = 0;
    let mut pending_output: Option<(Packet, Instant)> = None;
    let mut karaoke_worker: Option<crate::karaoke::KaraokeWorker> = None;
    let mut karaoke_status = crate::karaoke::KaraokeStatus::Off;
    // How long the current stream has waited for audio; cleared once samples flow.
    let mut stall = Stall::default();
    let mut media = platform.media_controls();
    // OS callbacks enter the same command queue as UI actions.
    let (media_tx, media_rx) = flume::unbounded();
    if let Some(controls) = media.as_mut() {
        let _ = controls.attach(move |event| {
            let _ = media_tx.send(event);
        });
    }
    let position = |clock: &Clock| clock.position();
    // Re-plans the running decoder; true when the stream must restart instead.
    let replan = |plan: &Mutex<Plan>,
                  queue: &[Arc<Track>],
                  repeat: RepeatMode,
                  index: Option<usize>,
                  plan_boundary: u64| {
        let audible_begun = clock.boundary.load(Ordering::Acquire) - plan_boundary;
        !plan
            .lock()
            .unwrap()
            .retarget(queue, repeat, index, audible_begun)
    };
    loop {
        let mut batch = VecDeque::new();
        // Media keys and UI commands wake immediately. A paused player only checks
        // device changes once per second, instead of spinning 25 times per second.
        let wait = if clock.playing.load(Ordering::Relaxed) || pending_output.is_some() {
            Duration::from_millis(40)
        } else {
            Duration::from_secs(1)
        };
        match flume::Selector::new()
            .recv(&commands, |command| command.map(Some))
            .recv(&media_rx, |event| event.map(media_command))
            .wait_timeout(wait)
        {
            Ok(Ok(Some(command))) => batch.push_back(command),
            Ok(Err(_)) => break,
            _ => {}
        }
        batch.extend(commands.try_iter());
        let persist_dirty = !batch.is_empty();
        let elapsed = last_tick.elapsed().as_secs_f64();
        last_tick = Instant::now();
        if last_device_check.elapsed() >= Duration::from_secs(1) {
            let device = platform.output_id();
            let failed = device_error_rx.try_iter().next().is_some();
            let paused = started && !clock.playing.load(Ordering::Relaxed);
            if (device != output_id || failed || elapsed > 3.) && paused && device.is_some() {
                // Paused: keep the decoder and its buffered audio. Only the output
                // closes, and reopens on the current device from the same stream.
                drop(output.take());
                output_id = device;
            } else if device != output_id || failed || elapsed > 3. {
                base_position = if started {
                    position(&clock)
                } else {
                    base_position
                };
                let was_playing = clock.playing.swap(false, Ordering::AcqRel);
                clock.epoch.fetch_add(1, Ordering::AcqRel);
                started = false;
                drop(output.take());
                output_id = device;
                if output_id.is_none() {
                    error = Some("Audio output disconnected. Connect a device and retry.".into());
                } else if was_playing {
                    error = Some(OUTPUT_INTERRUPTED.into());
                }
            }
            last_device_check = Instant::now();
        }
        drain_listens(&clock, &mut tracker, &mut listen_seed, &events);
        for status in clock.karaoke_status_rx.try_iter() {
            if karaoke_status != status {
                karaoke_status = status.clone();
                let _ = events.send(PlayerEvent::KaraokeStatus(status));
                revision += 1;
            }
        }
        let active = clock.active.load(Ordering::Acquire);
        let boundary = clock.boundary.load(Ordering::Acquire);
        if active != usize::MAX && boundary != last_boundary {
            index = Some(active);
            let audible_id = clock.active_listen.load(Ordering::Relaxed);
            if audible_id != 0 {
                listen_seed = Some(audible_id);
            }
            last_boundary = boundary;
            if let Some(track) = queue.get(active)
                && let Some(media) = media.as_mut()
            {
                let _ = media.set_metadata(souvlaki::MediaMetadata {
                    title: Some(&track.title),
                    artist: Some(track.artist_label()),
                    album: Some(&track.album),
                    duration: Some(Duration::from_secs_f64(track.duration.max(0.))),
                    ..Default::default()
                });
            }
        }
        let mut restart = false;
        for mut command in batch {
            revision += 1;
            let mut reset_queue_edits = matches!(
                &command,
                PlayerCommand::Replace(..)
                    | PlayerCommand::Restore(..)
                    | PlayerCommand::RestoreAccount { .. }
                    | PlayerCommand::Insert(..)
                    | PlayerCommand::Remove(..)
                    | PlayerCommand::Move(..)
            );
            queue_dirty |= matches!(
                &command,
                PlayerCommand::Replace(..)
                    | PlayerCommand::Restore(..)
                    | PlayerCommand::RestoreAccount { .. }
                    | PlayerCommand::Insert(..)
                    | PlayerCommand::Remove(..)
                    | PlayerCommand::Move(..)
                    | PlayerCommand::UpdateTrack(..)
                    | PlayerCommand::RetagTrack(..)
            );
            let restored_positions = match &mut command {
                PlayerCommand::RestoreAccount {
                    namespace,
                    shuffle_positions,
                    ..
                } => {
                    queue_account = std::mem::take(namespace);
                    shuffle_positions.take()
                }
                _ => None,
            };
            match command {
                PlayerCommand::Shutdown => {
                    clock.epoch.fetch_add(1, Ordering::AcqRel);
                    drop(output.take());
                    drain_listens(&clock, &mut tracker, &mut listen_seed, &events);
                    let _ = events.send(PlayerEvent::Persist(
                        queue_account,
                        SavedQueue {
                            listen: tracker.session(listen_seed),
                            ids: queue.iter().map(|t| t.id.clone()).collect(),
                            shuffle_positions: original.as_ref().map(ShuffleOrder::saved_positions),
                            index,
                            position: if started {
                                position(&clock)
                            } else {
                                base_position
                            },
                        },
                    ));
                    return Ok(());
                }
                PlayerCommand::Server(value) => server = Some(value),
                PlayerCommand::UpdateTrack(track) => {
                    let id = track.id.clone();
                    retag(&mut queue, &mut queue_edits, &id, &track);
                }
                PlayerCommand::RetagTrack(old, track) => {
                    retag(&mut queue, &mut queue_edits, &old, &track);
                }
                PlayerCommand::SaveQueue(reply) => {
                    let _ = reply.send(SavedQueue {
                        listen: tracker.session(listen_seed),
                        ids: queue.iter().map(|t| t.id.clone()).collect(),
                        shuffle_positions: original.as_ref().map(ShuffleOrder::saved_positions),
                        index,
                        position: if started {
                            position(&clock)
                        } else {
                            base_position
                        },
                    });
                }
                PlayerCommand::Replace(mut tracks, at) => {
                    let at = at.min(tracks.len().saturating_sub(1));
                    original = None;
                    if prefs.shuffle && !tracks.is_empty() {
                        let mut order = ShuffleOrder::new(tracks.len());
                        let current = tracks.remove(at);
                        tracks.insert(0, current);
                        order.move_entry(at, 0);
                        order.shuffle(&mut tracks, 1);
                        original = Some(order);
                        index = Some(0);
                    } else {
                        index = (!tracks.is_empty()).then_some(at);
                    }
                    queue = tracks;
                    base_position = 0.;
                    listen_seed = None;
                    clock.playing.store(true, Ordering::Relaxed);
                    restart = true;
                }
                PlayerCommand::Restore(tracks, at, pos, listen)
                | PlayerCommand::RestoreAccount {
                    tracks,
                    index: at,
                    position: pos,
                    listen,
                    ..
                } => {
                    clock.epoch.fetch_add(1, Ordering::AcqRel);
                    drop(output.take());
                    pending_output = None;
                    listen_seed = None;
                    if let Some(listen) = listen.filter(|listen| {
                        tracks
                            .get(at)
                            .is_some_and(|track| track.id == listen.track_id)
                    }) {
                        listen_seed = Some(listen.id);
                        tracker.restore(listen);
                    }
                    queue = tracks;
                    index = (!queue.is_empty()).then_some(at.min(queue.len().saturating_sub(1)));
                    original = restored_positions
                        .filter(|positions| positions.len() == queue.len())
                        .and_then(ShuffleOrder::from_saved);
                    if !prefs.shuffle
                        && let Some(order) = original.take()
                    {
                        (queue, index) = order.restore(std::mem::take(&mut queue), index);
                    }
                    base_position = pos;
                    clock.samples.store(0, Ordering::Relaxed);
                    clock.position_base.store(pos.to_bits(), Ordering::Relaxed);
                    clock.playing.store(false, Ordering::Relaxed);
                    restart = false;
                    started = false;
                }
                PlayerCommand::Insert(tracks, placement) => {
                    let at = insertion_point(&queue, index, placement);
                    if let Some(original) = original.as_mut() {
                        original.insert(at, tracks.len(), placement == Placement::Last);
                    }
                    queue.splice(at..at, tracks);
                    if started && replan(&plan, &queue, prefs.repeat, index, plan_boundary) {
                        base_position = position(&clock);
                        restart = true;
                    }
                }
                PlayerCommand::Remove(at) => {
                    if at < queue.len() {
                        base_position = if started {
                            position(&clock)
                        } else {
                            base_position
                        };
                        queue.remove(at);
                        if let Some(original) = original.as_mut() {
                            original.remove(at);
                        }
                        if let Some(i) = index {
                            if at < i {
                                index = Some(i - 1)
                            } else if at == i {
                                listen_seed = None;
                                index = (!queue.is_empty())
                                    .then_some(i.min(queue.len().saturating_sub(1)));
                                base_position = 0.;
                            }
                        }
                        restart = true;
                    }
                }
                PlayerCommand::Move(from, to) => {
                    if from < queue.len() && to < queue.len() {
                        base_position = if started {
                            position(&clock)
                        } else {
                            base_position
                        };
                        let track = queue.remove(from);
                        queue.insert(to, track);
                        if let Some(original) = original.as_mut() {
                            original.move_entry(from, to);
                        }
                        index = index.map(|i| {
                            if i == from {
                                to
                            } else if from < i && i <= to {
                                i - 1
                            } else if to <= i && i < from {
                                i + 1
                            } else {
                                i
                            }
                        });
                        restart |= started;
                    }
                }
                PlayerCommand::EditQueue(version, edit) => {
                    if queue_edits.apply(version, &edit, &mut queue, &mut original, index) {
                        queue_dirty = true;
                        if started && replan(&plan, &queue, prefs.repeat, index, plan_boundary) {
                            base_position = position(&clock);
                            restart = true;
                        }
                    }
                }
                PlayerCommand::UndoQueue => {
                    let previous_index = index;
                    if queue_edits.undo(&mut queue, &mut original, &mut index) {
                        queue_dirty = true;
                        if started
                            && (index != previous_index
                                || replan(&plan, &queue, prefs.repeat, index, plan_boundary))
                        {
                            base_position = position(&clock);
                            restart = true;
                        }
                    }
                }
                PlayerCommand::Toggle | PlayerCommand::Play => {
                    let play = matches!(command, PlayerCommand::Play)
                        || !clock.playing.load(Ordering::Relaxed);
                    if play && index.is_none() && !queue.is_empty() {
                        index = Some(0);
                        base_position = 0.;
                        listen_seed = None;
                    }
                    clock.playing.store(play, Ordering::Relaxed);
                    if !play {
                        stall.pause(Instant::now());
                    }
                    // A stream stuck buffering reconnects when Play is pressed again.
                    let stalled = stall.elapsed(Instant::now()) >= STALL_RECONNECT;
                    if play && started && stalled {
                        base_position = position(&clock);
                    }
                    // Never clear a restart an earlier command in this batch asked for.
                    restart |= play && (!started || stalled);
                }
                PlayerCommand::Pause => {
                    clock.playing.store(false, Ordering::Relaxed);
                    stall.pause(Instant::now());
                }
                PlayerCommand::JumpTo(at) => {
                    if at < queue.len() {
                        listen_seed = None;
                        index = Some(at);
                        base_position = 0.;
                        clock.playing.store(true, Ordering::Relaxed);
                        restart = true;
                    }
                }
                PlayerCommand::Next => {
                    if let Some(i) = index {
                        listen_seed = None;
                        index = if i + 1 < queue.len() {
                            Some(i + 1)
                        } else if prefs.repeat == RepeatMode::All {
                            Some(0)
                        } else {
                            None
                        };
                        base_position = 0.;
                        restart = true;
                    }
                }
                PlayerCommand::Previous => {
                    if let Some(i) = index {
                        listen_seed = None;
                        index = Some(if position(&clock) > 3. {
                            i
                        } else {
                            i.saturating_sub(1)
                        });
                        base_position = 0.;
                        restart = true;
                    }
                }
                PlayerCommand::Seek(pos) => {
                    if pos.is_finite() {
                        base_position = pos.clamp(
                            0.,
                            index
                                .and_then(|i| queue.get(i))
                                .map_or(0., |t| t.duration.max(0.)),
                        );
                        restart = true;
                    }
                }
                PlayerCommand::Preferences(value) => {
                    let regain = prefs.gain != value.gain;
                    let shuffled = !prefs.shuffle && value.shuffle;
                    let unshuffled = prefs.shuffle && !value.shuffle && original.is_some();
                    reset_queue_edits = shuffled || unshuffled;
                    let replanned = shuffled || unshuffled || prefs.repeat != value.repeat;
                    if shuffled && let Some(i) = index {
                        let mut order = ShuffleOrder::new(queue.len());
                        order.shuffle(&mut queue, i + 1);
                        original = Some(order);
                        queue_dirty = true;
                    }
                    if unshuffled && let Some(order) = original.take() {
                        (queue, index) = order.restore(std::mem::take(&mut queue), index);
                        queue_dirty = true;
                    }
                    let karaoke_toggled = prefs.karaoke != value.karaoke;
                    prefs = *value;
                    clock.volume.store(
                        (prefs.volume.clamp(0., 1.) as f64).to_bits(),
                        Ordering::Relaxed,
                    );
                    clock
                        .karaoke_enabled
                        .store(prefs.karaoke, Ordering::Relaxed);
                    clock.vocal_gain.store(
                        prefs.karaoke_vocal_gain.clamp(0., 1.).to_bits(),
                        Ordering::Relaxed,
                    );
                    if karaoke_toggled {
                        if !prefs.karaoke {
                            if let Some(worker) = karaoke_worker.as_ref() {
                                worker.reset();
                            }
                            karaoke_status = crate::karaoke::KaraokeStatus::Off;
                            let _ = events.send(PlayerEvent::KaraokeStatus(karaoke_status.clone()));
                        } else if karaoke_worker.is_some() && started {
                            karaoke_status = crate::karaoke::KaraokeStatus::Preparing;
                            let _ = events.send(PlayerEvent::KaraokeStatus(karaoke_status.clone()));
                            base_position = position(&clock);
                            restart = true;
                        }
                    }
                    if started
                        && (regain
                            || (replanned
                                && replan(&plan, &queue, prefs.repeat, index, plan_boundary)))
                    {
                        base_position = position(&clock);
                        restart = true;
                    }
                }
                PlayerCommand::KaraokeModel(path) => {
                    karaoke_worker = path.map(|model_path| {
                        let status_tx = clock.karaoke_status_tx.clone();
                        let worker = crate::karaoke::KaraokeWorker::spawn(
                            crate::karaoke::OrtVocalSeparator::factory(model_path),
                            clock.epoch.clone(),
                            Arc::new(move |status| {
                                let _ = status_tx.send(status);
                            }),
                        );
                        worker.preload();
                        worker
                    });
                    if prefs.karaoke && karaoke_worker.is_some() {
                        karaoke_status = crate::karaoke::KaraokeStatus::Preparing;
                        let _ = events.send(PlayerEvent::KaraokeStatus(karaoke_status.clone()));
                        if started {
                            base_position = position(&clock);
                            restart = true;
                        }
                    }
                }
                PlayerCommand::KaraokeStatus(status) => {
                    if karaoke_status != status {
                        karaoke_status = status.clone();
                        let _ = events.send(PlayerEvent::KaraokeStatus(status));
                    }
                }
                PlayerCommand::KaraokeVocalGain(gain) => {
                    prefs.karaoke_vocal_gain = gain.clamp(0.0, 1.0);
                    clock
                        .vocal_gain
                        .store(prefs.karaoke_vocal_gain.to_bits(), Ordering::Relaxed);
                }
                PlayerCommand::ClearError => {
                    error = None;
                }
                PlayerCommand::Retry => {
                    base_position = if started {
                        position(&clock)
                    } else {
                        base_position
                    };
                    clock.playing.store(true, Ordering::Relaxed);
                    restart = true;
                }
            }
            if reset_queue_edits {
                queue_edits.reset(queue.len());
            }
        }
        if restart {
            stall.clear();
            let epoch = clock.epoch.fetch_add(1, Ordering::AcqRel) + 1;
            clock.finished.store(false, Ordering::Relaxed);
            clock.buffering.store(true, Ordering::Relaxed);
            clock.active.store(usize::MAX, Ordering::Release);
            clock.samples.store(0, Ordering::Relaxed);
            clock
                .position_base
                .store(base_position.to_bits(), Ordering::Relaxed);
            pending_output = None;
            drop(output.take());
            output_id = platform.output_id();
            if let (Some(at), Some(server), true) = (index, server.clone(), output_id.is_some()) {
                plan = Plan::shared(queue.clone(), prefs.repeat);
                plan_boundary = clock.boundary.load(Ordering::Acquire);
                let request = DecodeRequest {
                    listen_id: *listen_seed.get_or_insert_with(rand::random),
                    plan: plan.clone(),
                    index: at,
                    position: base_position,
                    prefs: prefs.clone(),
                    server,
                    epoch,
                };
                let tx = pcm_tx.clone();
                let clock = clock.clone();
                let errors = error_tx.clone();
                let runtime = runtime.clone();
                let karaoke = karaoke_worker.clone();
                match &platform {
                    #[cfg(feature = "test-support")]
                    PlaybackPlatform::Scripted(requests, _) => requests.send(request)?,
                    _ => {
                        std::thread::Builder::new()
                            .name("sonora-decoder".into())
                            .spawn(move || {
                                decode_queue(request, tx, clock, errors, runtime, karaoke)
                            })?;
                    }
                }
                started = true;
                error = None;
            } else {
                started = false;
                clock.playing.store(false, Ordering::Relaxed);
                if index.is_some() {
                    error = Some(
                        if output_id.is_none() {
                            "No audio output available. Connect a device and retry."
                        } else {
                            "Connect to your server to play music."
                        }
                        .into(),
                    );
                }
            }
        }
        // A format change is requested only after all earlier PCM has been consumed.
        let epoch = clock.epoch.load(Ordering::Acquire);
        if pending_output
            .as_ref()
            .is_some_and(|(packet, _)| packet.epoch != epoch)
        {
            pending_output = None;
        }
        if let Some(first) = format_rx.try_iter().find(|packet| packet.epoch == epoch) {
            // The callback has filled an OS buffer, which may not have played yet.
            // Leave two buffer periods to drain before closing the old device stream.
            let drain =
                output
                    .as_ref()
                    .map_or(Duration::ZERO, |sink| match *sink.config().buffer_size() {
                        rodio::cpal::BufferSize::Fixed(frames) => Duration::from_secs_f64(
                            2. * frames as f64 / f64::from(sink.config().sample_rate().get()),
                        ),
                        rodio::cpal::BufferSize::Default => Duration::from_millis(200),
                    });
            pending_output = Some((first, Instant::now() + drain));
        }
        if pending_output.is_none() && output.is_none() && started {
            pending_output = pcm_rx
                .try_iter()
                .find(|packet| packet.epoch == epoch)
                .map(|packet| (packet, Instant::now()));
        }
        let next_output = if pending_output
            .as_ref()
            .is_some_and(|(_, ready)| Instant::now() >= *ready)
        {
            pending_output.take().map(|(packet, _)| packet)
        } else {
            None
        };
        if let Some(first) = next_output {
            if first.end {
                clock.finished.store(true, Ordering::Release);
            } else {
                let format = first.format;
                let next_index = first.index;
                let next_position = first.position.unwrap_or(0.);
                drop(output.take());
                match open_output(
                    clock.clone(),
                    pcm_rx.clone(),
                    device_errors.clone(),
                    format_changes.clone(),
                    first,
                ) {
                    Ok(sink) => {
                        output = Some(sink);
                        last_tick = Instant::now();
                        last_device_check = Instant::now();
                    }
                    Err(output_error) => {
                        index = Some(next_index);
                        base_position = next_position;
                        started = false;
                        clock.playing.store(false, Ordering::Relaxed);
                        clock.buffering.store(false, Ordering::Relaxed);
                        clock.epoch.fetch_add(1, Ordering::AcqRel);
                        error = Some(format!(
                            "Could not open audio output for this track ({} Hz, {} channels): {output_error:#}. Check the output device and retry.",
                            format.rate, format.channels,
                        ));
                    }
                }
            }
        }
        for (epoch, message) in error_rx.try_iter() {
            if epoch == clock.epoch.load(Ordering::Acquire) {
                base_position = position(&clock);
                started = false;
                pending_output = None;
                error = Some(message);
                clock.playing.store(false, Ordering::Relaxed);
                clock.buffering.store(false, Ordering::Relaxed);
                clock.epoch.fetch_add(1, Ordering::AcqRel);
                drop(output.take());
            }
        }
        if !(started && clock.buffering.load(Ordering::Relaxed)) {
            stall.clear();
        } else if !clock.playing.load(Ordering::Relaxed) {
            stall.pause(Instant::now());
        } else if stall.waiting(Instant::now()) >= STALL_TIMEOUT {
            stall.clear();
            base_position = position(&clock);
            started = false;
            pending_output = None;
            error = Some(
                "Lost connection to the server while buffering. Check your internet connection, then press Retry."
                    .into(),
            );
            clock.playing.store(false, Ordering::Relaxed);
            clock.buffering.store(false, Ordering::Relaxed);
            clock.epoch.fetch_add(1, Ordering::AcqRel);
            drop(output.take());
        }
        clock.cancel_stale_downloads();
        if clock.finished.swap(false, Ordering::AcqRel) {
            listen_seed = None;
            clock.playing.store(false, Ordering::Relaxed);
            clock.buffering.store(false, Ordering::Relaxed);
            started = false;
            base_position = 0.;
        }
        if persist_dirty || last_snapshot.elapsed() >= Duration::from_millis(200) {
            let pos = if started {
                position(&clock)
            } else {
                base_position
            };
            let playing = clock.playing.load(Ordering::Relaxed);
            let track = index.and_then(|i| queue.get(i)).cloned();
            let stamp = SnapshotStamp {
                playing,
                buffering: clock.buffering.load(Ordering::Relaxed) && playing,
                position: pos.to_bits(),
                index,
                revision,
                error: error.clone(),
            };
            let changed = snapshot_stamp.as_ref() != Some(&stamp);
            if let Some(media) = media.as_mut()
                && (media_playing != Some(playing)
                    || (changed && (!playing || last_media.elapsed() >= Duration::from_secs(1))))
            {
                let state = if playing {
                    souvlaki::MediaPlayback::Playing {
                        progress: Some(souvlaki::MediaPosition(Duration::from_secs_f64(
                            pos.max(0.),
                        ))),
                    }
                } else {
                    souvlaki::MediaPlayback::Paused {
                        progress: Some(souvlaki::MediaPosition(Duration::from_secs_f64(
                            pos.max(0.),
                        ))),
                    }
                };
                let _ = media.set_playback(state);
                media_playing = Some(playing);
                last_media = Instant::now();
            }
            if queue_dirty {
                published_queue = Arc::new(queue.clone());
                queue_dirty = false;
            }
            if changed {
                snapshot_stamp = Some(stamp);
                let _ = events.send(PlayerEvent::Snapshot(PlaybackSnapshot {
                    sync: Some(Arc::new(crate::sync::PlaybackObservation {
                        namespace: queue_account.clone(),
                        revision,
                        volume: crate::sync::volume(prefs.volume),
                        shuffle: prefs.shuffle,
                        repeat: crate::sync::repeat(prefs.repeat),
                    })),
                    duration: track.as_ref().map_or(0., |t| t.duration),
                    track,
                    playing,
                    buffering: clock.buffering.load(Ordering::Relaxed) && playing,
                    position: pos,
                    index,
                    queue: published_queue.clone(),
                    queue_ids: queue_edits.ids(),
                    queue_revision: queue_edits.revision(),
                    can_undo_queue: queue_edits.can_undo(),
                    error: error.clone(),
                    karaoke_status: karaoke_status.clone(),
                }));
            }
            last_snapshot = Instant::now();
        }
        if persist_dirty
            || (clock.playing.load(Ordering::Relaxed)
                && last_persist.elapsed() >= Duration::from_secs(3))
        {
            let _ = events.send(PlayerEvent::Persist(
                queue_account.clone(),
                SavedQueue {
                    listen: tracker.session(listen_seed),
                    ids: queue.iter().map(|t| t.id.clone()).collect(),
                    shuffle_positions: original.as_ref().map(ShuffleOrder::saved_positions),
                    index,
                    position: if started {
                        position(&clock)
                    } else {
                        base_position
                    },
                },
            ));
            last_persist = Instant::now();
        }
        // Reopen the output after a device failure through Retry; source state stays in the actor.
    }
    clock.epoch.fetch_add(1, Ordering::AcqRel);
    Ok(())
}

fn retag(queue: &mut [Arc<Track>], edits: &mut QueueEdits, old: &str, track: &Arc<Track>) {
    edits.retag(old, track);
    for queued in queue {
        if queued.id == old {
            *queued = track.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stall_counts_only_waiting_while_playing() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut stall = Stall::default();
        assert_eq!(stall.waiting(at(0)), Duration::ZERO);
        assert_eq!(stall.waiting(at(1)), Duration::from_secs(1));
        // A long pause adds nothing.
        stall.pause(at(1));
        assert_eq!(stall.elapsed(at(60)), Duration::from_secs(1));
        // Waiting again after Play continues from the earlier total.
        assert_eq!(stall.waiting(at(60)), Duration::from_secs(1));
        assert_eq!(stall.waiting(at(64)), Duration::from_secs(5));
        stall.pause(at(64));
        stall.pause(at(70));
        assert_eq!(stall.elapsed(at(90)), Duration::from_secs(5));
        stall.clear();
        assert_eq!(stall.elapsed(at(90)), Duration::ZERO);
    }
    fn format(rate: u32, channels: u16) -> AudioFormat {
        AudioFormat {
            rate: rate.try_into().unwrap(),
            channels: channels.try_into().unwrap(),
        }
    }
    fn test_source(clock: Arc<Clock>, rx: Receiver<Packet>) -> BufferedAudio {
        let (format_changes, _) = flume::unbounded();
        BufferedAudio::new(clock, rx, format_changes, format(48_000, 2), None)
    }

    #[test]
    fn converted_output_keeps_source_time_and_hands_off_the_next_format() {
        let clock = Arc::new(Clock::default());
        clock.volume.store(1f64.to_bits(), Ordering::Relaxed);
        clock.playing.store(true, Ordering::Relaxed);
        clock.epoch.store(1, Ordering::Release);
        let (tx, rx) = flume::bounded(2);
        let (changes, change_rx) = flume::unbounded();
        for (index, audio_format, samples, position) in [
            (0, format(96_000, 2), vec![0.1; 192_000], 2.),
            (1, format(44_100, 1), vec![0.2; 4_410], 0.),
        ] {
            tx.send(Packet {
                listen: None,
                epoch: 1,
                index,
                position: Some(position),
                format: audio_format,
                samples,
                end: false,
                vocals: None,
            })
            .unwrap();
        }
        let source = BufferedAudio::new(
            clock.clone(),
            rx.clone(),
            changes.clone(),
            format(96_000, 2),
            None,
        );
        let mut converted = output::adapt(source, 44_100.try_into().unwrap()).unwrap();
        for _ in 0..44_100 {
            assert!(converted.next().unwrap().is_finite());
        }
        assert!(
            (clock.position() - 2.5).abs() < 0.01,
            "source time follows output duration, allowing the bounded conversion buffer"
        );
        for _ in 0..44_100 {
            assert!(converted.next().unwrap().is_finite());
        }
        assert!((clock.position() - 3.).abs() < 0.000_001);
        let next = change_rx.try_recv().unwrap();
        assert_eq!(next.index, 1);
        assert_eq!(
            next.samples.len(),
            4_410,
            "retain the next source's entire first packet"
        );
        drop(converted);
        let mut next =
            BufferedAudio::new(clock.clone(), rx, changes, format(44_100, 1), Some(next));
        assert_eq!(
            next.by_ref().take(4_410).collect::<Vec<_>>(),
            vec![0.2; 4_410]
        );
        assert!((clock.position() - 0.1).abs() < 0.000_001);
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn original_streams_keep_native_rates_channels_and_pcm_without_transcoding() {
        use axum::{Router, extract::Query, routing::get};
        use std::{collections::HashMap, io::Cursor};

        let mut files = HashMap::new();
        let mut expected = Vec::new();
        let formats = [format(44_100, 1), format(96_000, 2), format(48_000, 2)];
        for (index, format) in formats.into_iter().enumerate() {
            let mut bytes = Cursor::new(Vec::new());
            let samples = (0..format.samples_per_second() as usize / 10)
                .map(|sample| (sample % 2000) as i16 - 1000)
                .collect::<Vec<_>>();
            {
                let mut writer = hound::WavWriter::new(
                    &mut bytes,
                    hound::WavSpec {
                        channels: format.channels.get(),
                        sample_rate: format.rate.get(),
                        bits_per_sample: 16,
                        sample_format: hound::SampleFormat::Int,
                    },
                )
                .unwrap();
                for sample in &samples {
                    writer.write_sample(*sample).unwrap();
                }
                writer.finalize().unwrap();
            }
            files.insert(index.to_string(), bytes.into_inner());
            expected.push(
                samples
                    .into_iter()
                    .map(|sample| sample as f32 / 32768.)
                    .collect::<Vec<_>>(),
            );
        }
        let app = Router::new().route(
            "/rest/stream.view",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let files = files.clone();
                async move {
                    assert_eq!(params.get("format").map(String::as_str), Some("raw"));
                    assert!(!params.contains_key("maxBitRate"));
                    files[&params["id"]].clone()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let http = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let server = Server::new(
            crate::platform::Account {
                url: format!("http://{address}"),
                username: "fixture-user".into(),
            },
            "fixture-password".into(),
        )
        .unwrap();
        let queue = (0..formats.len())
            .map(|index| {
                Arc::new(Track {
                    id: index.to_string(),
                    suffix: "wav".into(),
                    // Deliberately wrong metadata: output must follow the actual decoder.
                    sampling_rate: Some(192_000),
                    channel_count: Some(6),
                    ..Default::default()
                })
            })
            .collect();
        let clock = Arc::new(Clock::default());
        clock.epoch.store(1, Ordering::Release);
        let request = DecodeRequest {
            listen_id: 1,
            plan: Plan::shared(queue, RepeatMode::Off),
            index: 0,
            position: 0.,
            prefs: Preferences {
                gain: GainMode::Off,
                ..Default::default()
            },
            server,
            epoch: 1,
        };
        let (tx, rx) = flume::bounded(96);
        let (errors, error_rx) = flume::unbounded();
        let runtime = tokio::runtime::Handle::current();
        let worker =
            std::thread::spawn(move || decode_queue(request, tx, clock, errors, runtime, None));
        let mut actual = vec![vec![]; formats.len()];
        let mut first = [true; 3];
        loop {
            let packet = tokio::time::timeout(Duration::from_secs(10), rx.recv_async())
                .await
                .unwrap()
                .unwrap();
            if packet.end {
                break;
            }
            assert_eq!(packet.format, formats[packet.index]);
            assert_eq!(
                packet.samples.len() % usize::from(packet.format.channels.get()),
                0
            );
            assert_eq!(packet.position, first[packet.index].then_some(0.));
            first[packet.index] = false;
            actual[packet.index].extend(packet.samples);
        }
        worker.join().unwrap();
        assert!(error_rx.try_recv().is_err());
        assert_eq!(actual, expected);
        http.abort();
    }

    #[test]
    fn format_handoff_keeps_the_first_packet_and_native_clock() {
        let clock = Arc::new(Clock::default());
        clock.playing.store(true, Ordering::Relaxed);
        clock.volume.store(1f64.to_bits(), Ordering::Relaxed);
        clock.epoch.store(1, Ordering::Release);
        let (tx, rx) = flume::bounded(8);
        let (changes, change_rx) = flume::unbounded();
        let mono = format(44_100, 1);
        let stereo = format(96_000, 2);
        for (index, format, samples) in [(0, mono, vec![0.1; 4410]), (1, stereo, vec![0.2; 19200])]
        {
            tx.send(Packet {
                listen: None,
                epoch: 1,
                index,
                position: Some(0.),
                format,
                samples,
                end: false,
                vocals: None,
            })
            .unwrap();
        }
        let mut output = BufferedAudio::new(clock.clone(), rx.clone(), changes.clone(), mono, None);
        assert_eq!(
            output.by_ref().take(4410).collect::<Vec<_>>(),
            vec![0.1; 4410]
        );
        assert!((clock.position() - 0.1).abs() < 0.000001);
        assert_eq!(output.next(), Some(0.));
        assert_eq!(clock.active.load(Ordering::Acquire), 0);
        let first = change_rx.try_recv().unwrap();
        assert_eq!(first.samples.len(), 19200);
        assert_eq!(output.next(), Some(0.));
        assert!(
            change_rx.try_recv().is_err(),
            "Request exactly one output change"
        );
        let mut output = BufferedAudio::new(clock.clone(), rx, changes, stereo, Some(first));
        assert_eq!(output.sample_rate(), stereo.rate);
        assert_eq!(output.channels(), stereo.channels);
        assert_eq!(
            output.by_ref().take(19200).collect::<Vec<_>>(),
            vec![0.2; 19200]
        );
        assert!((clock.position() - 0.1).abs() < 0.000001);
        assert_eq!(clock.active.load(Ordering::Acquire), 1);
        assert_eq!(clock.boundary.load(Ordering::Acquire), 2);
        for channels in [1, 2, 6] {
            let format = format(44_100, channels);
            assert_eq!(format.chunk_size() % usize::from(channels), 0);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unsupported_original_audio_does_not_retry_with_transcoding() {
        use axum::{Router, routing::get};
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let app = Router::new().route(
            "/rest/stream.view",
            get(move || {
                seen.fetch_add(1, Ordering::Relaxed);
                async { "This is not an audio file" }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let http = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let clock = Arc::new(Clock::default());
        clock.epoch.store(1, Ordering::Release);
        let request = DecodeRequest {
            listen_id: 1,
            plan: Plan::shared(
                vec![Arc::new(Track {
                    id: "unsupported".into(),
                    suffix: "flac".into(),
                    ..Default::default()
                })],
                RepeatMode::Off,
            ),
            index: 0,
            position: 0.,
            prefs: Preferences::default(),
            epoch: 1,
            server: Server::new(
                crate::platform::Account {
                    url: format!("http://{address}"),
                    username: "fixture-user".into(),
                },
                "fixture-password".into(),
            )
            .unwrap(),
        };
        let (tx, pcm) = flume::bounded(96);
        let (errors, error_rx) = flume::unbounded();
        let runtime = tokio::runtime::Handle::current();
        let worker =
            std::thread::spawn(move || decode_queue(request, tx, clock, errors, runtime, None));
        let (_, error) = tokio::time::timeout(Duration::from_secs(10), error_rx.recv_async())
            .await
            .unwrap()
            .unwrap();
        worker.join().unwrap();
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert!(error.contains("No transcoding was applied"));
        assert!(pcm.try_recv().is_err());
        http.abort();
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_stream_releases_its_decoder_when_playback_moves_on() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Sends headers and a few bytes, then goes silent like a dropped connection.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let http = tokio::spawn(async move {
            let mut open = Vec::new();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let _ = socket.read(&mut request).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/flac\r\nContent-Length: 10000000\r\n\r\nfLaC")
                    .await;
                open.push(socket);
            }
        });
        let clock = Arc::new(Clock::default());
        clock.epoch.store(1, Ordering::Release);
        let request = DecodeRequest {
            listen_id: 1,
            plan: Plan::shared(
                vec![Arc::new(Track {
                    id: "stalled".into(),
                    suffix: "flac".into(),
                    ..Default::default()
                })],
                RepeatMode::Off,
            ),
            index: 0,
            position: 0.,
            prefs: Preferences::default(),
            epoch: 1,
            server: Server::new(
                crate::platform::Account {
                    url: format!("http://{address}"),
                    username: "fixture-user".into(),
                },
                "fixture-password".into(),
            )
            .unwrap(),
        };
        let (tx, _pcm) = flume::bounded(96);
        let (errors, error_rx) = flume::unbounded();
        let runtime = tokio::runtime::Handle::current();
        let decoder_clock = clock.clone();
        let (done, finished) = flume::bounded(1);
        std::thread::spawn(move || {
            decode_queue(request, tx, decoder_clock, errors, runtime, None);
            let _ = done.send(());
        });
        // Wait until the decoder holds the download and is blocked reading it.
        while clock.downloads.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            finished.try_recv().is_err(),
            "the read is blocked on the stall"
        );
        clock.epoch.fetch_add(1, Ordering::AcqRel);
        clock.cancel_stale_downloads();
        tokio::time::timeout(Duration::from_secs(5), finished.recv_async())
            .await
            .expect("a superseded decoder exits instead of hanging")
            .unwrap();
        assert!(clock.downloads.lock().unwrap().is_empty());
        assert!(
            error_rx.try_recv().is_err(),
            "a superseded stream reports nothing"
        );
        http.abort();
    }
    fn tracks(count: usize) -> Vec<Arc<Track>> {
        (0..count)
            .map(|index| {
                Arc::new(Track {
                    id: index.to_string(),
                    ..Default::default()
                })
            })
            .collect()
    }

    #[test]
    fn plan_edits_apply_at_the_next_boundary_without_restarting() {
        let queue = tracks(3);
        let plan = Plan::shared(queue.clone(), RepeatMode::Off);
        let mut plan = plan.lock().unwrap();
        plan.commit(1, queue.get(1));
        assert_eq!(plan.next(1).map(|(i, _)| i), Some(2));
        // Still decoding the audible track: any edit is picked up later.
        assert!(plan.retarget(&queue, RepeatMode::One, Some(1), 0));
        assert_eq!(plan.next(1).map(|(i, _)| i), Some(1));
        let mut reordered = queue;
        reordered.swap(1, 2);
        assert!(plan.retarget(&reordered, RepeatMode::Off, Some(1), 1));
        assert_eq!(plan.next(1).map(|(_, t)| t.id.clone()), Some("1".into()));
    }

    #[test]
    fn insertion_points_follow_the_track_album_run_or_queue_end() {
        let album = |id: &str, album: &str| {
            Arc::new(Track {
                id: id.into(),
                album_id: album.into(),
                ..Default::default()
            })
        };
        let queue = vec![
            album("a1", "a"),
            album("a2", "a"),
            album("a3", "a"),
            album("b1", "b"),
            album("a4", "a"),
        ];
        assert_eq!(insertion_point(&queue, Some(1), Placement::Next), 2);
        assert_eq!(insertion_point(&queue, Some(1), Placement::AfterAlbum), 3);
        assert_eq!(insertion_point(&queue, Some(2), Placement::AfterAlbum), 3);
        assert_eq!(insertion_point(&queue, Some(4), Placement::AfterAlbum), 5);
        assert_eq!(insertion_point(&queue, Some(1), Placement::Last), 5);
        assert_eq!(insertion_point(&queue, None, Placement::Next), 0);
        assert_eq!(insertion_point(&queue, None, Placement::Last), 5);
        let loose = vec![album("x", ""), album("y", "")];
        assert_eq!(insertion_point(&loose, Some(0), Placement::AfterAlbum), 1);
    }

    #[test]
    fn unshuffle_without_a_valid_current_entry_keeps_no_current_entry() {
        let original = tracks(2);
        for index in [None, Some(2)] {
            let (queue, current) =
                ShuffleOrder::new(original.len()).restore(original.clone(), index);
            assert_eq!(queue.len(), 2);
            assert_eq!(current, None);
            let (queue, current) = ShuffleOrder::new(0).restore(Vec::new(), index);
            assert!(queue.is_empty());
            assert_eq!(current, None);
        }
    }

    #[test]
    fn unshuffle_restores_original_order_and_keeps_later_edits() {
        let original = tracks(5);
        let ids = |queue: &[Arc<Track>]| queue.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
        let mut shuffled = vec![
            original[2].clone(),
            original[4].clone(),
            original[0].clone(),
            original[3].clone(),
        ];
        let added = Arc::new(Track {
            id: "added".into(),
            ..Default::default()
        });
        shuffled.push(added);
        let updated = Arc::new(Track {
            id: "4".into(),
            title: "Updated".into(),
            ..Default::default()
        });
        shuffled[1] = updated.clone();
        // Track 1 was removed while shuffled; the added track was appended.
        let mut order = ShuffleOrder::new(original.len());
        order.reorder(&[2, 4, 0, 3]);
        order.insert(4, 1, true);
        let (queue, index) = order.restore(shuffled, Some(1));
        assert_eq!(ids(&queue), ["0", "2", "3", "4", "added"]);
        assert_eq!(index, Some(3));
        assert!(Arc::ptr_eq(&queue[3], &updated));
    }

    #[test]
    fn plan_follows_the_audible_track_when_the_queue_is_reordered() {
        let shuffled = tracks(4);
        let plan = Plan::shared(shuffled.clone(), RepeatMode::Off);
        let mut plan = plan.lock().unwrap();
        plan.commit(0, shuffled.first());
        let restored = vec![
            shuffled[2].clone(),
            shuffled[0].clone(),
            shuffled[3].clone(),
            shuffled[1].clone(),
        ];
        assert!(plan.retarget(&restored, RepeatMode::Off, Some(1), 1));
        assert_eq!(plan.decoding, Some((1, "0".into())));
        assert_eq!(plan.next(1).map(|(_, t)| t.id.clone()), Some("3".into()));
    }

    #[test]
    fn plan_requires_restart_only_when_decoder_already_chose_differently() {
        let queue = tracks(3);
        let plan = Plan::shared(queue.clone(), RepeatMode::Off);
        let mut plan = plan.lock().unwrap();
        plan.commit(1, queue.get(1));
        plan.commit(2, queue.get(2));
        // The decoder is ahead on track 2 while track 1 is audible.
        assert!(plan.retarget(&queue, RepeatMode::All, Some(1), 1));
        assert!(!plan.retarget(&queue, RepeatMode::One, Some(1), 1));
        // Once track 2 is audible, the same edit waits for its end.
        assert!(plan.retarget(&queue, RepeatMode::One, Some(2), 2));

        let plan = Plan::shared(queue.clone(), RepeatMode::Off);
        let mut plan = plan.lock().unwrap();
        plan.commit(2, queue.get(2));
        plan.commit(2, None);
        // The decoder stopped after the last track; repeat needs a new stream.
        assert!(!plan.retarget(&queue, RepeatMode::All, Some(2), 1));
        assert!(plan.retarget(&queue, RepeatMode::Off, Some(2), 1));
    }

    #[test]
    fn listened_time_counts_only_consumed_samples_including_partial_packets() {
        let clock = Arc::new(Clock::default());
        clock.playing.store(true, Ordering::Relaxed);
        clock.epoch.store(1, Ordering::Release);
        let (tx, rx) = flume::bounded(4);
        let listen = Arc::new(AudibleListen {
            id: 1,
            account: "fixture".into(),
            track: Arc::new(Track {
                id: "track".into(),
                duration: 100.,
                ..Default::default()
            }),
        });
        tx.send(Packet {
            listen: Some(listen),
            epoch: 1,
            index: 0,
            position: Some(0.),
            format: format(44_100, 1),
            samples: vec![0.1; 44_100],
            end: false,
            vocals: None,
        })
        .unwrap();
        let (changes, _) = flume::unbounded();
        let mut source = BufferedAudio::new(clock.clone(), rx, changes, format(44_100, 1), None);
        source.by_ref().take(22_050).for_each(drop);
        clock.playing.store(false, Ordering::Relaxed);
        for _ in 0..100 {
            assert_eq!(source.next(), Some(0.));
        }
        let heard = clock
            .listen_rx
            .try_iter()
            .map(|progress| progress.seconds)
            .sum::<f64>();
        assert!((heard - 0.5).abs() < 1e-9);
        clock.epoch.store(2, Ordering::Release);
        drop(source);
        assert!(
            clock.listen_rx.try_recv().is_err(),
            "Already reported samples must not count twice on recovery"
        );
    }
    #[test]
    fn replay_gain_modes_fallback_and_peak_protection() {
        let gain = ReplayGain {
            track_gain: Some(-6.),
            album_gain: Some(-3.),
            track_peak: Some(0.9),
            album_peak: Some(0.9),
        };
        assert!((replay_gain(Some(&gain), &GainMode::Track) - 0.5011872).abs() < 0.0001);
        assert!((replay_gain(Some(&gain), &GainMode::Album) - 0.7079458).abs() < 0.0001);
        assert_eq!(replay_gain(Some(&gain), &GainMode::Off), 1.);
        let fallback = ReplayGain {
            album_gain: None,
            ..gain
        };
        assert_eq!(
            replay_gain(Some(&fallback), &GainMode::Album),
            replay_gain(Some(&gain), &GainMode::Track)
        );
        let hot = ReplayGain {
            track_gain: Some(12.),
            track_peak: Some(2.),
            ..Default::default()
        };
        assert_eq!(replay_gain(Some(&hot), &GainMode::Track), 0.5);
        assert_eq!(replay_gain(None, &GainMode::Album), 1.);
    }

    #[test]
    fn replay_gain_stays_bounded_for_absurd_tags_without_peak() {
        let tags = |db| ReplayGain {
            track_gain: Some(db),
            ..Default::default()
        };
        let loud = replay_gain(Some(&tags(1000.)), &GainMode::Track);
        let quiet = replay_gain(Some(&tags(-1000.)), &GainMode::Track);
        assert!((loud - 1000.).abs() < 0.01, "+1000 dB gave {loud}");
        assert!((quiet - 0.001).abs() < 1e-6, "-1000 dB gave {quiet}");
        assert_eq!(0. * loud, 0., "silence must stay silent");
    }

    #[test]
    fn smart_gain_uses_album_gain_only_for_a_single_album_queue() {
        let track = |id: &str, album: &str| {
            Arc::new(Track {
                id: id.into(),
                album_id: album.into(),
                ..Default::default()
            })
        };
        let album = vec![track("1", "a"), track("2", "a")];
        let mixed = vec![track("1", "a"), track("3", "b")];
        let untagged = vec![track("4", ""), track("5", "")];
        assert_eq!(
            effective_gain_mode(&GainMode::Smart, &album),
            GainMode::Album
        );
        assert_eq!(
            effective_gain_mode(&GainMode::Smart, &mixed),
            GainMode::Track
        );
        assert_eq!(
            effective_gain_mode(&GainMode::Smart, &untagged),
            GainMode::Track
        );
        assert_eq!(effective_gain_mode(&GainMode::Smart, &[]), GainMode::Track);
        assert_eq!(
            effective_gain_mode(&GainMode::Album, &mixed),
            GainMode::Album
        );
        assert_eq!(effective_gain_mode(&GainMode::Off, &album), GainMode::Off);
    }
    #[test]
    fn buffered_output_has_no_inserted_samples_at_track_boundary() {
        let clock = Arc::new(Clock::default());
        clock.playing.store(true, Ordering::Relaxed);
        clock.volume.store(1f64.to_bits(), Ordering::Relaxed);
        clock.epoch.store(1, Ordering::Release);
        let (tx, rx) = flume::bounded(8);
        tx.send(Packet {
            listen: None,
            epoch: 1,
            index: 0,
            position: Some(0.),
            format: format(48_000, 2),
            samples: vec![0.1, 0.2, 0.3, 0.4],
            end: false,
            vocals: None,
        })
        .unwrap();
        tx.send(Packet {
            listen: None,
            epoch: 1,
            index: 1,
            position: Some(0.),
            format: format(48_000, 2),
            samples: vec![0.5, 0.6, 0.7, 0.8],
            end: false,
            vocals: None,
        })
        .unwrap();
        let mut source = test_source(clock.clone(), rx);
        assert_eq!(
            source.by_ref().take(8).collect::<Vec<_>>(),
            vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]
        );
        assert_eq!(clock.active.load(Ordering::Acquire), 1);
        assert_eq!(clock.boundary.load(Ordering::Acquire), 2);
        assert_eq!(source.next(), Some(0.));
        assert!(clock.buffering.load(Ordering::Relaxed));
        clock.playing.store(false, Ordering::Relaxed);
        let samples = clock.samples.load(Ordering::Relaxed);
        source.next();
        assert_eq!(clock.samples.load(Ordering::Relaxed), samples);
    }
    #[test]
    fn seeking_discards_stale_pcm() {
        let clock = Arc::new(Clock::default());
        clock.playing.store(true, Ordering::Relaxed);
        clock.volume.store(1f64.to_bits(), Ordering::Relaxed);
        clock.epoch.store(2, Ordering::Release);
        let (tx, rx) = flume::bounded(8);
        tx.send(Packet {
            listen: None,
            epoch: 1,
            index: 0,
            position: Some(0.),
            format: format(48_000, 2),
            samples: vec![0.1; 8],
            end: false,
            vocals: None,
        })
        .unwrap();
        tx.send(Packet {
            listen: None,
            epoch: 2,
            index: 1,
            position: Some(20.),
            format: format(48_000, 2),
            samples: vec![0.5; 4],
            end: false,
            vocals: None,
        })
        .unwrap();
        let mut source = test_source(clock.clone(), rx);
        source.pending = Some(Packet {
            listen: None,
            epoch: 1,
            index: 0,
            position: Some(0.),
            format: format(48_000, 2),
            samples: vec![0.1; 8],
            end: false,
            vocals: None,
        });
        assert_eq!(source.next(), Some(0.5));
        assert_eq!(
            f64::from_bits(clock.position_base.load(Ordering::Relaxed)),
            20.
        );
    }

    #[test]
    fn visualizer_measures_consumed_output_and_goes_quiet_when_paused() {
        let clock = Arc::new(Clock::default());
        clock.playing.store(true, Ordering::Relaxed);
        clock.volume.store(0.5f64.to_bits(), Ordering::Relaxed);
        clock.epoch.store(1, Ordering::Release);
        let (tx, rx) = flume::bounded(8);
        tx.send(Packet {
            listen: None,
            epoch: 1,
            index: 0,
            position: Some(0.),
            format: format(48_000, 2),
            samples: vec![0.8; 3072],
            end: false,
            vocals: None,
        })
        .unwrap();
        let mut source = test_source(clock.clone(), rx);
        let mut window = [1.; FFT_SIZE];
        clock.tap.latest(&mut window);
        assert_eq!(window, [0.; FFT_SIZE]);
        source.by_ref().take(1536).for_each(drop);
        clock.tap.latest(&mut window);
        assert_eq!(window[FFT_SIZE - 768 - 1], 0.);
        assert_eq!(window[FFT_SIZE - 768], 0.4);
        assert_eq!(window[FFT_SIZE - 1], 0.4);
        let (commands, _) = flume::unbounded();
        let handle = PlayerHandle {
            tx: commands,
            clock: clock.clone(),
        };
        assert_eq!(handle.spectrum_input(&mut window), Some(48_000));
        clock.playing.store(false, Ordering::Relaxed);
        assert_eq!(source.next(), Some(0.));
        assert_eq!(handle.spectrum_input(&mut window), None);
        clock.playing.store(true, Ordering::Relaxed);
        clock.epoch.store(2, Ordering::Release);
        tx.send(Packet {
            listen: None,
            epoch: 2,
            index: 0,
            position: Some(10.),
            format: format(48_000, 2),
            samples: vec![0.; 1536],
            end: false,
            vocals: None,
        })
        .unwrap();
        source.by_ref().take(1536).for_each(drop);
        assert_eq!(handle.spectrum_input(&mut window), Some(48_000));
        assert_eq!(window, [0.; FFT_SIZE]);
    }
}
