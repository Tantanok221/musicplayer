//! Real paused player actor, without audio discovery, decoders or media controls.
use super::{Clock, HeadlessOutput, PlaybackPlatform, PlayerCommand, PlayerEvent, run};
use crate::model::PlaybackSnapshot;
use anyhow::{Context, Result, bail, ensure};
use flume::{Receiver, Sender};
use std::{
    sync::{Arc, atomic::Ordering},
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub struct PausedPlayer {
    commands: Sender<PlayerCommand>,
    events: Receiver<PlayerEvent>,
    finished: Receiver<Result<(), String>>,
    thread: Option<JoinHandle<()>>,
}

impl PausedPlayer {
    pub fn start(timeout: Duration) -> Result<Self> {
        Self::spawn(HeadlessOutput::default(), Arc::default(), timeout)
    }

    fn spawn(output: HeadlessOutput, clock: Arc<Clock>, timeout: Duration) -> Result<Self> {
        Self::spawn_platform(PlaybackPlatform::Headless(output), clock, timeout)
    }

    fn spawn_platform(
        platform: PlaybackPlatform,
        clock: Arc<Clock>,
        timeout: Duration,
    ) -> Result<Self> {
        let (commands, received) = flume::unbounded();
        let (events, received_events) = flume::unbounded();
        let (finished, received_finish) = flume::bounded(1);
        let thread = std::thread::Builder::new()
            .name("sonora-test-paused-player".into())
            .spawn(move || {
                let result = (|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    let result = run(received, events, runtime.handle().clone(), clock, platform);
                    drop(runtime);
                    result
                })();
                let _ = finished.send(result.map_err(|error: anyhow::Error| format!("{error:#}")));
            })?;
        let player = Self {
            commands,
            events: received_events,
            finished: received_finish,
            thread: Some(thread),
        };
        // Readiness is a completed real command, not a sleep or a synthetic event.
        player.command(PlayerCommand::ClearError, timeout)?;
        Ok(player)
    }

    /// No server or decoder can be started through this test endpoint.
    /// Transport commands exercise queue selection without opening audio.
    pub fn command(&self, command: PlayerCommand, timeout: Duration) -> Result<PlaybackSnapshot> {
        ensure!(
            matches!(
                command,
                PlayerCommand::Restore(..)
                    | PlayerCommand::RestoreAccount { .. }
                    | PlayerCommand::SaveQueue(..)
                    | PlayerCommand::Remove(..)
                    | PlayerCommand::JumpTo(..)
                    | PlayerCommand::Previous
                    | PlayerCommand::Replace(..)
                    | PlayerCommand::Next
                    | PlayerCommand::Insert(..)
                    | PlayerCommand::Move(..)
                    | PlayerCommand::EditQueue(..)
                    | PlayerCommand::UndoQueue
                    | PlayerCommand::UpdateTrack(..)
                    | PlayerCommand::Preferences(..)
                    | PlayerCommand::ClearError
            ),
            "paused player only accepts queue commands"
        );
        self.commands.send(command)?;
        let deadline = Instant::now() + timeout;
        loop {
            match self
                .events
                .recv_deadline(deadline)
                .context("paused player snapshot")?
            {
                PlayerEvent::Snapshot(snapshot) => return Ok(snapshot),
                PlayerEvent::Persist(..) => {}
                _ => bail!("unexpected event from paused player"),
            }
        }
    }

    pub fn shutdown(&mut self, timeout: Duration) -> Result<()> {
        if self.thread.is_none() {
            return Ok(());
        }
        self.commands.send(PlayerCommand::Shutdown)?;
        let result = self
            .finished
            .recv_timeout(timeout)
            .context("paused player completion")?;
        self.thread
            .take()
            .expect("player thread")
            .join()
            .map_err(|_| anyhow::anyhow!("paused player thread panicked"))?;
        result.map_err(anyhow::Error::msg)
    }
}

/// Real actor on a scripted output device, for device-loss scenarios. No server,
/// decoder or audio device is opened: `start_audio` marks the clock audible the
/// way a running stream does, and `switch_output` changes the default device.
pub struct OutputPlayer {
    player: PausedPlayer,
    clock: Arc<Clock>,
    output: HeadlessOutput,
}

impl OutputPlayer {
    pub fn start(device: &str, timeout: Duration) -> Result<Self> {
        let output = HeadlessOutput::new(Some(device.into()).into());
        let clock = Arc::new(Clock::default());
        let player = PausedPlayer::spawn(output.clone(), clock.clone(), timeout)?;
        Ok(Self {
            player,
            clock,
            output,
        })
    }

    pub fn clear_error(&self, timeout: Duration) -> Result<PlaybackSnapshot> {
        self.player.command(PlayerCommand::ClearError, timeout)
    }

    pub fn start_audio(&self) {
        self.clock.playing.store(true, Ordering::Relaxed);
    }

    pub fn switch_output(&self, device: Option<&str>) {
        *self.output.lock().unwrap() = device.map(Into::into);
    }

    /// The next snapshot that reports a playback error.
    pub fn next_error(&self, timeout: Duration) -> Result<PlaybackSnapshot> {
        let deadline = Instant::now() + timeout;
        loop {
            match self
                .player
                .events
                .recv_deadline(deadline)
                .context("player error snapshot")?
            {
                PlayerEvent::Snapshot(snapshot) if snapshot.error.is_some() => {
                    return Ok(snapshot);
                }
                PlayerEvent::Snapshot(_) | PlayerEvent::Persist(..) => {}
                _ => bail!("unexpected event from output player"),
            }
        }
    }

    /// No error snapshot arrives within `period`.
    pub fn stays_clear(&self, period: Duration) -> Result<()> {
        match self.next_error(period) {
            Ok(snapshot) => bail!("unexpected playback error {:?}", snapshot.error),
            Err(_) => Ok(()),
        }
    }
}

impl Drop for PausedPlayer {
    fn drop(&mut self) {
        let _ = self.shutdown(Duration::from_secs(5));
    }
}

/// Production actor and listen tracker with scripted decoder progress, without
/// network or audio devices. Requests retain the actor's real listen identity.
pub struct ListeningPlayer {
    player: PausedPlayer,
    clock: Arc<Clock>,
    output: HeadlessOutput,
    requests: Receiver<super::DecodeRequest>,
    request: Option<super::DecodeRequest>,
    previous_request: Option<super::DecodeRequest>,
}

impl ListeningPlayer {
    pub fn start(timeout: Duration) -> Result<Self> {
        let (send, requests) = flume::unbounded();
        let clock = Arc::new(Clock::default());
        let output = HeadlessOutput::new(Some("speakers".into()).into());
        let player = PausedPlayer::spawn_platform(
            PlaybackPlatform::Scripted(send, output.clone()),
            clock.clone(),
            timeout,
        )?;
        player
            .commands
            .send(PlayerCommand::Server(crate::server::Server::new(
                crate::platform::Account {
                    url: "http://127.0.0.1:1".into(),
                    username: "fixture".into(),
                },
                "fixture".into(),
            )?))?;
        Ok(Self {
            player,
            clock,
            output,
            requests,
            request: None,
            previous_request: None,
        })
    }

    pub fn restart(&mut self, command: PlayerCommand, timeout: Duration) -> Result<u64> {
        self.player.commands.send(command)?;
        let request = self.requests.recv_timeout(timeout)?;
        let id = request.listen_id;
        self.previous_request = self.request.replace(request);
        Ok(id)
    }

    /// Changes the default output device the actor's device check sees.
    pub fn switch_output(&self, device: Option<&str>) {
        *self.output.lock().unwrap() = device.map(Into::into);
    }

    /// No new decoder starts within `period`: the running stream is kept.
    pub fn stays_running(&self, period: Duration) -> Result<()> {
        match self.requests.recv_timeout(period) {
            Ok(request) => bail!("the stream restarted at {}s", request.position),
            Err(_) => Ok(()),
        }
    }

    pub fn progress(
        &self,
        seconds: f64,
        timeout: Duration,
    ) -> Result<Vec<crate::listening::ListenReport>> {
        let request = self.request.as_ref().context("decoder request")?;
        self.report_progress(request, seconds, timeout)
    }

    pub fn previous_progress(
        &self,
        seconds: f64,
        timeout: Duration,
    ) -> Result<Vec<crate::listening::ListenReport>> {
        let request = self
            .previous_request
            .as_ref()
            .context("previous decoder request")?;
        self.report_progress(request, seconds, timeout)
    }

    fn report_progress(
        &self,
        request: &super::DecodeRequest,
        seconds: f64,
        timeout: Duration,
    ) -> Result<Vec<crate::listening::ListenReport>> {
        let track = request.plan.lock().unwrap().queue[request.index].clone();
        self.clock.listen_tx.send(crate::listening::AudioProgress {
            listen: Arc::new(crate::listening::AudibleListen {
                id: request.listen_id,
                account: request.server.account.namespace(),
                track,
            }),
            seconds,
            started_ms: 1700000000000 + request.epoch as i64,
            epoch: request.epoch,
        })?;
        let (send, saved) = flume::bounded(1);
        self.player.commands.send(PlayerCommand::SaveQueue(send))?;
        saved.recv_timeout(timeout)?;
        let mut reports = Vec::new();
        while let Ok(event) = self.player.events.try_recv() {
            if let PlayerEvent::Scrobble(report) = event {
                reports.push(report);
            }
        }
        Ok(reports)
    }

    pub fn finish(&self, timeout: Duration) -> Result<PlaybackSnapshot> {
        self.clock.finished.store(true, Ordering::Release);
        self.player.commands.send(PlayerCommand::ClearError)?;
        let deadline = Instant::now() + timeout;
        loop {
            if let PlayerEvent::Snapshot(snapshot) = self.player.events.recv_deadline(deadline)?
                && !snapshot.playing
                && snapshot.position == 0.
            {
                return Ok(snapshot);
            }
        }
    }

    pub fn command(&self, command: PlayerCommand) -> Result<()> {
        self.player.commands.send(command)?;
        Ok(())
    }

    pub fn snapshot(&self, timeout: Duration) -> Result<PlaybackSnapshot> {
        let (send, saved) = flume::bounded(1);
        self.player.commands.send(PlayerCommand::SaveQueue(send))?;
        saved.recv_timeout(timeout)?;
        while self.player.events.try_recv().is_ok() {}
        self.player.command(PlayerCommand::ClearError, timeout)
    }
}

/// Production actor with the headless platform, for worker persistence scenarios.
/// The caller must keep playback paused and join after the shutdown handshake.
pub(crate) fn start_worker_player()
-> Result<(super::PlayerHandle, Receiver<PlayerEvent>, JoinHandle<()>)> {
    let (handle, commands) = super::PlayerHandle::controlled();
    let clock = handle.clock.clone();
    let (events, received) = flume::unbounded();
    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        run(
            commands,
            events,
            runtime.handle().clone(),
            clock,
            PlaybackPlatform::Headless(HeadlessOutput::default()),
        )
        .unwrap();
    });
    Ok((handle, received, thread))
}

/// Decoded audio track input for karaoke pipeline tests in `tests/player_queue.rs`.
#[derive(Clone)]
pub struct KaraokeTrackInput {
    pub rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

/// Output captured from `BufferedAudio` for one track.
#[derive(Clone, Debug)]
pub struct RenderedTrack {
    pub rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
    pub first_packet_had_vocals: bool,
}

/// Full result of rendering a queue through the karaoke pipeline and output stage.
#[derive(Clone, Debug)]
pub struct RenderedAudio {
    pub tracks: Vec<RenderedTrack>,
    pub events: Vec<crate::karaoke::KaraokeStatus>,
}

/// Test harness exercising the real `KaraokeWorker`, `VocalSlot`, `Packet` channel,
/// `Clock`, and `BufferedAudio` output mixer with a caller-supplied `SeparatorFactory`.
pub struct KaraokeHarness {
    clock: Arc<super::Clock>,
    worker: crate::karaoke::KaraokeWorker,
    next_track_seq: u64,
}

impl KaraokeHarness {
    pub fn new(factory: crate::karaoke::SeparatorFactory) -> Self {
        let clock = Arc::new(super::Clock::default());
        clock.volume.store(1.0f64.to_bits(), Ordering::Relaxed);
        clock.playing.store(true, Ordering::Relaxed);
        clock.epoch.store(1, Ordering::Release);
        let status_tx = clock.karaoke_status_tx.clone();
        let worker = crate::karaoke::KaraokeWorker::spawn(
            factory,
            clock.epoch.clone(),
            Arc::new(move |status| {
                let _ = status_tx.send(status);
            }),
        );
        Self {
            clock,
            worker,
            next_track_seq: 1,
        }
    }

    pub fn set_karaoke(&self, enabled: bool) {
        self.clock.karaoke_enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.worker.reset();
        }
    }

    pub fn set_vocal_gain(&self, gain: f32) {
        self.clock
            .vocal_gain
            .store(gain.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn bump_epoch(&self) -> u64 {
        self.clock.epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Renders `tracks` sequentially through the karaoke pipeline and `BufferedAudio`.
    /// When `pace` is `Some(per_packet)`, paces consumption to simulate real-time output.
    pub fn render_tracks(
        &mut self,
        tracks: Vec<KaraokeTrackInput>,
        pace: Option<Duration>,
    ) -> RenderedAudio {
        let epoch = self.clock.epoch.load(Ordering::Acquire);
        let karaoke_on = self.clock.karaoke_enabled.load(Ordering::Acquire);
        // Drain any leftover status events before this run.
        while self.clock.karaoke_status_rx.try_recv().is_ok() {}

        let (tx, rx) = flume::unbounded();
        let (changes, _) = flume::unbounded();
        let mut first_slots: Vec<Option<Arc<crate::karaoke::VocalSlot>>> =
            Vec::with_capacity(tracks.len());
        let mut track_meta = Vec::with_capacity(tracks.len());

        for (idx, track) in tracks.into_iter().enumerate() {
            let track_seq = self.next_track_seq;
            self.next_track_seq += 1;
            let format = super::AudioFormat {
                rate: track.rate.try_into().unwrap(),
                channels: track.channels.try_into().unwrap(),
            };
            let chunk = format.chunk_size();
            let total_samples = track.samples.len();
            track_meta.push((track.rate, track.channels, format, chunk, total_samples));

            let mut offset = 0;
            let mut first = true;
            let mut track_first_slot = None;
            while offset < track.samples.len() {
                let end = (offset + chunk).min(track.samples.len());
                let slice = track.samples[offset..end].to_vec();
                let slot = if karaoke_on {
                    let s = crate::karaoke::VocalSlot::new();
                    self.worker.submit_packet(
                        epoch,
                        track_seq,
                        track.rate,
                        track.channels,
                        slice.clone(),
                        s.clone(),
                    );
                    Some(s)
                } else {
                    None
                };
                if first {
                    track_first_slot = slot.clone();
                }
                let _ = tx.send(super::Packet {
                    listen: None,
                    epoch,
                    index: idx,
                    position: first.then_some(0.0),
                    format,
                    samples: slice,
                    vocals: slot,
                    end: false,
                });
                offset = end;
                first = false;
            }
            first_slots.push(track_first_slot);
            if karaoke_on {
                self.worker.end_track(epoch, track_seq);
            }
        }

        let Some(&(_, _, first_format, _, _)) = track_meta.first() else {
            return RenderedAudio {
                tracks: Vec::new(),
                events: Vec::new(),
            };
        };

        let _ = tx.send(super::Packet {
            listen: None,
            epoch,
            index: 0,
            position: None,
            format: first_format,
            samples: vec![],
            vocals: None,
            end: true,
        });

        if pace.is_none() {
            self.worker.wait_idle();
        } else if karaoke_on && let Some(Some(first_slot)) = first_slots.first() {
            // Wait briefly for the first window to be ready (initial Preparing pre-buffer).
            let deadline = Instant::now() + Duration::from_millis(500);
            while !first_slot.is_ready() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        let mut source =
            super::BufferedAudio::new(self.clock.clone(), rx, changes, first_format, None);
        let mut rendered = Vec::with_capacity(track_meta.len());

        for ((rate, channels, _format, chunk, total_samples), first_slot) in
            track_meta.into_iter().zip(first_slots)
        {
            let first_packet_had_vocals = first_slot.as_ref().is_some_and(|s| s.is_ready());
            let mut out = Vec::with_capacity(total_samples);
            let mut since_pace = 0usize;
            while out.len() < total_samples {
                if let Some(s) = source.next()
                    && !self.clock.buffering.load(Ordering::Relaxed)
                {
                    out.push(s);
                    since_pace += 1;
                    if let Some(delay) = pace
                        && since_pace >= chunk
                    {
                        since_pace = 0;
                        std::thread::sleep(delay);
                    }
                } else {
                    std::thread::yield_now();
                }
            }
            rendered.push(RenderedTrack {
                rate,
                channels,
                samples: out,
                first_packet_had_vocals,
            });
        }

        self.worker.wait_idle();
        let mut events = Vec::new();
        while let Ok(ev) = self.clock.karaoke_status_rx.try_recv() {
            events.push(ev);
        }

        RenderedAudio {
            tracks: rendered,
            events,
        }
    }

    /// Starts rendering `track_a`, then mid-stream bumps the epoch and switches to `track_b`
    /// (simulating seek or skip). Returns the samples captured after the epoch bump.
    pub fn interrupt_and_render(
        &mut self,
        track_a: KaraokeTrackInput,
        track_b: KaraokeTrackInput,
        _interrupt_after_samples: usize,
    ) -> RenderedTrack {
        let epoch_a = self.clock.epoch.load(Ordering::Acquire);
        let karaoke_on = self.clock.karaoke_enabled.load(Ordering::Acquire);
        let (tx, rx) = flume::unbounded();
        let (changes, _) = flume::unbounded();

        let format_a = super::AudioFormat {
            rate: track_a.rate.try_into().unwrap(),
            channels: track_a.channels.try_into().unwrap(),
        };
        let chunk_a = format_a.chunk_size();
        let seq_a = self.next_track_seq;
        self.next_track_seq += 1;
        let mut offset = 0;
        while offset < track_a.samples.len() {
            let end = (offset + chunk_a).min(track_a.samples.len());
            let slice = track_a.samples[offset..end].to_vec();
            let slot = if karaoke_on {
                let s = crate::karaoke::VocalSlot::new();
                self.worker.submit_packet(
                    epoch_a,
                    seq_a,
                    track_a.rate,
                    track_a.channels,
                    slice.clone(),
                    s.clone(),
                );
                Some(s)
            } else {
                None
            };
            let _ = tx.send(super::Packet {
                listen: None,
                epoch: epoch_a,
                index: 0,
                position: (offset == 0).then_some(0.0),
                format: format_a,
                samples: slice,
                vocals: slot,
                end: false,
            });
            offset = end;
        }
        if karaoke_on {
            self.worker.end_track(epoch_a, seq_a);
        }

        // Let the separator thread pick up window 0 of track_a so it is genuinely in-flight.
        std::thread::sleep(Duration::from_millis(10));

        // Bump epoch (simulating seek/skip) and queue track_b on the same channel & worker.
        let epoch_b = self.bump_epoch();
        let format_b = super::AudioFormat {
            rate: track_b.rate.try_into().unwrap(),
            channels: track_b.channels.try_into().unwrap(),
        };
        let chunk_b = format_b.chunk_size();
        let seq_b = self.next_track_seq;
        self.next_track_seq += 1;
        let total_b = track_b.samples.len();
        let mut offset = 0;
        let mut first_slot_b = None;
        while offset < track_b.samples.len() {
            let end = (offset + chunk_b).min(track_b.samples.len());
            let slice = track_b.samples[offset..end].to_vec();
            let slot = if karaoke_on {
                let s = crate::karaoke::VocalSlot::new();
                self.worker.submit_packet(
                    epoch_b,
                    seq_b,
                    track_b.rate,
                    track_b.channels,
                    slice.clone(),
                    s.clone(),
                );
                Some(s)
            } else {
                None
            };
            if offset == 0 {
                first_slot_b = slot.clone();
            }
            let _ = tx.send(super::Packet {
                listen: None,
                epoch: epoch_b,
                index: 0,
                position: (offset == 0).then_some(0.0),
                format: format_b,
                samples: slice,
                vocals: slot,
                end: false,
            });
            offset = end;
        }
        if karaoke_on {
            self.worker.end_track(epoch_b, seq_b);
        }
        let _ = tx.send(super::Packet {
            listen: None,
            epoch: epoch_b,
            index: 0,
            position: None,
            format: format_b,
            samples: vec![],
            vocals: None,
            end: true,
        });

        self.worker.wait_idle();
        let first_packet_had_vocals = first_slot_b.as_ref().is_some_and(|s| s.is_ready());
        let mut source = super::BufferedAudio::new(self.clock.clone(), rx, changes, format_b, None);
        let mut out = Vec::with_capacity(total_b);
        while out.len() < total_b {
            if let Some(s) = source.next()
                && !self.clock.buffering.load(Ordering::Relaxed)
            {
                out.push(s);
            } else {
                std::thread::yield_now();
            }
        }
        RenderedTrack {
            rate: track_b.rate,
            channels: track_b.channels,
            samples: out,
            first_packet_had_vocals,
        }
    }
}

pub struct DecodeQueueKaraokeResult {
    pub samples: Vec<f32>,
    pub mid_track_events: Vec<crate::karaoke::KaraokeStatus>,
    pub all_events: Vec<crate::karaoke::KaraokeStatus>,
}

/// Encodes interleaved stereo f32 PCM samples (in `[-1.0, 1.0]`) as a 16-bit PCM WAV byte buffer.
fn encode_wav_i16(rate: u32, channels: u16, samples: &[f32]) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    let byte_rate = rate * u32::from(channels) * 2;
    out.extend_from_slice(&byte_rate.to_le_bytes());
    let block_align = channels * 2;
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        let q = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&q.to_le_bytes());
    }
    out
}

/// Exercises the REAL production `decode_queue` + `flume::bounded(96)` channel + `BufferedAudio`
/// against a local HTTP WAV stream, with a separator whose window is longer than 96 packets.
pub fn run_decode_queue_karaoke(
    rate: u32,
    channels: u16,
    samples: &[f32],
    factory: crate::karaoke::SeparatorFactory,
) -> Result<DecodeQueueKaraokeResult> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let wav = Arc::new(encode_wav_i16(rate, channels, samples));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let addr = runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let body = wav.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Ok::<_, anyhow::Error>(addr)
    })?;

    let account = crate::platform::Account {
        url: format!("http://{addr}"),
        username: "test".into(),
    };
    let server = crate::server::Server::new(account, "secret".into())?;

    let duration_secs = samples.len() as f64 / (rate as f64 * f64::from(channels));
    let track = Arc::new(crate::model::Track {
        id: "t-karaoke-1".into(),
        title: "Karaoke Test".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        track: Some(1),
        duration: duration_secs,
        suffix: "wav".into(),
        size: Some(wav.len() as u64),
        sampling_rate: Some(rate),
        bit_depth: Some(16),
        channel_count: Some(u32::from(channels)),
        ..Default::default()
    });

    let clock = Arc::new(Clock::default());
    clock.playing.store(true, Ordering::Release);
    clock.karaoke_enabled.store(true, Ordering::Release);
    clock.vocal_gain.store(0.0f32.to_bits(), Ordering::Release);
    clock.volume.store(1.0f64.to_bits(), Ordering::Release);
    let epoch = clock.epoch.load(Ordering::Acquire);

    let status_tx = clock.karaoke_status_tx.clone();
    let worker = crate::karaoke::KaraokeWorker::spawn(
        factory,
        clock.epoch.clone(),
        Arc::new(move |status| {
            let _ = status_tx.send(status);
        }),
    );

    let (pcm_tx, pcm_rx) = flume::bounded(96);
    let (err_tx, _err_rx) = flume::unbounded();
    let (changes_tx, _changes_rx) = flume::unbounded();

    let plan = super::Plan::shared(vec![track], crate::model::RepeatMode::Off);
    let prefs = crate::model::Preferences {
        karaoke: true,
        karaoke_vocal_gain: 0.0,
        ..Default::default()
    };

    let request = super::DecodeRequest {
        listen_id: 1,
        plan,
        index: 0,
        position: 0.0,
        prefs,
        server,
        epoch,
    };

    let rt_handle = runtime.handle().clone();
    let decode_clock = clock.clone();
    let decode_worker = worker.clone();
    let decoder_thread = std::thread::spawn(move || {
        super::decode_queue(
            request,
            pcm_tx,
            decode_clock,
            err_tx,
            rt_handle,
            Some(decode_worker),
        );
    });

    let format = super::AudioFormat {
        rate: rate.try_into().unwrap(),
        channels: channels.try_into().unwrap(),
    };
    let mut source = super::BufferedAudio::new(clock.clone(), pcm_rx, changes_tx, format, None);
    let chunk = format.chunk_size();
    let total_samples = samples.len();
    // Mid-track checkpoint: 70% through the track (well before the final 2 seconds!).
    let mid_checkpoint = (total_samples * 7) / 10;
    let mut out = Vec::with_capacity(total_samples);
    let mut mid_track_events = Vec::new();
    let mut all_events = Vec::new();
    let mut captured_mid = false;
    let mut since_pace = 0usize;
    let deadline = Instant::now() + Duration::from_secs(15);

    while out.len() < total_samples {
        ensure!(
            Instant::now() < deadline,
            "timed out waiting for decode_queue audio ({}/{})",
            out.len(),
            total_samples
        );
        if let Some(s) = source.next()
            && !clock.buffering.load(Ordering::Relaxed)
        {
            out.push(s);
            since_pace += 1;
            while let Ok(ev) = clock.karaoke_status_rx.try_recv() {
                all_events.push(ev);
            }
            if !captured_mid && out.len() >= mid_checkpoint {
                mid_track_events = all_events.clone();
                captured_mid = true;
            }
            if since_pace >= chunk {
                since_pace = 0;
                std::thread::sleep(Duration::from_millis(2));
            }
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    let _ = decoder_thread.join();
    worker.wait_idle();
    while let Ok(ev) = clock.karaoke_status_rx.try_recv() {
        all_events.push(ev);
    }

    Ok(DecodeQueueKaraokeResult {
        samples: out,
        mid_track_events,
        all_events,
    })
}
