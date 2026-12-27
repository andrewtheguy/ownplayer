//! The app's audio player: one episode file, decoded on a thread of its own
//! ([`crate::audio`]) into the sound device, or into a file when the app is
//! told to, so that a test on a machine with no sound device can check what
//! would have been heard.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow};
use rodio::{ChannelCount, DeviceSinkBuilder, MixerDeviceSink, SampleRate, Source};
use tokio_util::sync::CancellationToken;

use crate::audio::EpisodeDecoder;
use crate::audio_player::{AudioPlayer, PlayerEvent, PlayerListener};
use crate::changes::Changes;
use crate::now_playing::{NowPlaying, NowPlayingState};
use crate::{start, unless_cancelled};

/// What the file output writes: interleaved `f32`, little-endian.
pub const FILE_RATE: u32 = 48_000;
pub const FILE_CHANNELS: u16 = 2;

/// How much decoded audio is kept ahead of the output.
const BUFFERED: Duration = Duration::from_secs(2);

/// How often a playing player looks for the end of the file, and tells the
/// window that the playhead has moved.
const WATCH_INTERVAL: Duration = Duration::from_millis(200);

/// Where the audio goes.
#[derive(Clone, Debug)]
pub enum OutputTarget {
    /// The default sound device.
    Device,
    /// A file, written at the pace a device would take it: what
    /// [`FILE_RATE`] and [`FILE_CHANNELS`] describe, silence while nothing
    /// plays.
    File(PathBuf),
}

enum Chunk {
    Samples {
        /// The episode frame of the first sample.
        first_frame: u64,
        samples: Vec<f32>,
    },
    End,
    Failed,
}

/// What the decoding thread and the output's thread pass each other.
struct Queue {
    chunks: VecDeque<Chunk>,
    queued_samples: usize,
    /// Counts seeks: what was decoded for an earlier one is not played.
    generation: u64,
    seek_to: Option<u64>,
    stop: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    generation: AtomicU64,
    /// The generation and the frame handed to the output last, packed by
    /// [`pack`]: read together, so that a position from before a seek is
    /// never taken for one after it.
    position: AtomicU64,
    ended: AtomicBool,
    failed: AtomicBool,
}

const FRAME_BITS: u32 = 48;

fn pack(generation: u64, frame: u64) -> u64 {
    (generation << FRAME_BITS) | (frame & ((1 << FRAME_BITS) - 1))
}

fn unpack(packed: u64) -> (u64, u64) {
    (packed >> FRAME_BITS, packed & ((1 << FRAME_BITS) - 1))
}

/// Decode ahead of the output until told to stop.
fn decode(mut decoder: EpisodeDecoder, shared: &Shared) {
    let high_water =
        (BUFFERED.as_secs_f64() * f64::from(decoder.rate())) as usize * decoder.channels();
    let mut generation = 0;
    let mut at_end = false;
    loop {
        {
            let mut queue = shared.queue.lock().expect("queue lock");
            loop {
                if queue.stop {
                    return;
                }
                if let Some(frame) = queue.seek_to.take() {
                    generation = queue.generation;
                    drop(queue);
                    let sought = decoder.seek(frame);
                    queue = shared.queue.lock().expect("queue lock");
                    at_end = sought.is_err();
                    if at_end && queue.generation == generation {
                        queue.chunks.push_back(Chunk::Failed);
                    }
                    continue;
                }
                if !at_end && queue.queued_samples < high_water {
                    break;
                }
                queue = shared.wake.wait(queue).expect("queue lock");
            }
        }
        let first_frame = decoder.position();
        let chunk = match decoder.next_chunk() {
            Ok(Some(samples)) => Chunk::Samples {
                first_frame,
                samples: samples.to_vec(),
            },
            Ok(None) => Chunk::End,
            Err(_) => Chunk::Failed,
        };
        at_end = !matches!(chunk, Chunk::Samples { .. });
        let mut queue = shared.queue.lock().expect("queue lock");
        // A seek made meanwhile has no use for it.
        if queue.generation == generation {
            if let Chunk::Samples { samples, .. } = &chunk {
                queue.queued_samples += samples.len();
            }
            queue.chunks.push_back(chunk);
        }
    }
}

/// What the output pulls its samples from. It never ends: with nothing to
/// play (not decoded yet, or past the end) it gives silence.
struct EpisodeSource {
    shared: Arc<Shared>,
    channels: ChannelCount,
    rate: SampleRate,
    total: Duration,
    samples: Vec<f32>,
    next: usize,
    generation: u64,
    frame: u64,
    /// Samples of silence still to give before the queue is looked at again.
    idle: usize,
}

impl EpisodeSource {
    /// Take the next chunk of `generation` from the queue. False when there
    /// is none to play.
    fn refill(&mut self, generation: u64) -> bool {
        let mut queue = self.shared.queue.lock().expect("queue lock");
        if queue.generation != generation {
            return false;
        }
        let Some(chunk) = queue.chunks.pop_front() else {
            return false;
        };
        match chunk {
            Chunk::Samples {
                first_frame,
                samples,
            } => {
                queue.queued_samples -= samples.len();
                drop(queue);
                self.shared.wake.notify_all();
                self.samples = samples;
                self.next = 0;
                self.generation = generation;
                self.frame = first_frame;
                true
            }
            Chunk::End => {
                self.shared.ended.store(true, Ordering::Relaxed);
                false
            }
            Chunk::Failed => {
                self.shared.failed.store(true, Ordering::Relaxed);
                false
            }
        }
    }
}

impl Iterator for EpisodeSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.idle > 0 {
            self.idle -= 1;
            return Some(0.0);
        }
        let channels = usize::from(self.channels.get());
        // Between frames only, so that the channels stay in their places.
        if self.next.is_multiple_of(channels) {
            let generation = self.shared.generation.load(Ordering::Relaxed);
            if (self.next >= self.samples.len() || self.generation != generation)
                && !self.refill(generation)
            {
                self.samples.clear();
                self.next = 0;
                self.idle = 64 * channels - 1;
                return Some(0.0);
            }
        }
        let sample = self.samples[self.next];
        self.next += 1;
        if self.next.is_multiple_of(channels) {
            self.frame += 1;
            self.shared
                .position
                .store(pack(self.generation, self.frame), Ordering::Relaxed);
        }
        Some(sample)
    }
}

impl Source for EpisodeSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        Some(self.total)
    }
}

enum Output {
    Device(#[allow(dead_code)] MixerDeviceSink),
    File(Arc<AtomicBool>),
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Output::File(stop) = self {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

struct Loaded {
    shared: Arc<Shared>,
    rate: u32,
    frames: u64,
    generation: u64,
    /// Where the last seek went, or where the file was loaded at.
    target_frame: u64,
}

impl Drop for Loaded {
    fn drop(&mut self) {
        self.shared.queue.lock().expect("queue lock").stop = true;
        self.shared.wake.notify_all();
    }
}

/// The output and what is loaded into it.
struct Engine {
    rodio: rodio::Player,
    _output: Output,
    loaded: Option<Loaded>,
}

impl Engine {
    fn open(target: &OutputTarget) -> anyhow::Result<Self> {
        let (output, rodio) = match target {
            OutputTarget::File(path) => {
                let file = File::create(path)
                    .with_context(|| format!("cannot write {}", path.display()))?;
                let (mixer, source) = rodio::mixer::mixer(
                    NonZero::new(FILE_CHANNELS).expect("not zero"),
                    NonZero::new(FILE_RATE).expect("not zero"),
                );
                let rodio = rodio::Player::connect_new(&mixer);
                let stop = Arc::new(AtomicBool::new(false));
                let stopped = Arc::clone(&stop);
                std::thread::Builder::new()
                    .name("audio-file".to_owned())
                    .spawn(move || write_in_real_time(source, file, &stopped))
                    .context("cannot start the audio file writer")?;
                (Output::File(stop), rodio)
            }
            OutputTarget::Device => {
                let mut sink = DeviceSinkBuilder::open_default_sink()
                    .map_err(|e| anyhow!("cannot open the sound device: {e}"))?;
                sink.log_on_drop(false);
                let rodio = rodio::Player::connect_new(sink.mixer());
                (Output::Device(sink), rodio)
            }
        };
        rodio.pause();
        Ok(Self {
            rodio,
            _output: output,
            loaded: None,
        })
    }

    /// Replace what is loaded with the file at `path`, paused at `position`.
    fn load(&mut self, path: &Path, position: Duration) -> anyhow::Result<()> {
        self.unload();
        let decoder = EpisodeDecoder::open(path)?;
        let rate = decoder.rate();
        let frames = decoder.frames();
        let channels = NonZero::new(decoder.channels() as u16).context("no channels")?;
        let frame = duration_to_frame(position, rate).min(frames);
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                chunks: VecDeque::new(),
                queued_samples: 0,
                generation: 0,
                seek_to: (frame > 0).then_some(frame),
                stop: false,
            }),
            wake: Condvar::new(),
            generation: AtomicU64::new(0),
            position: AtomicU64::new(pack(0, frame)),
            ended: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        });
        let source = EpisodeSource {
            shared: Arc::clone(&shared),
            channels,
            rate: NonZero::new(rate).context("no sample rate")?,
            total: frame_to_duration(frames, rate),
            samples: Vec::new(),
            next: 0,
            generation: 0,
            frame,
            idle: 0,
        };
        let decoding = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("audio-decode".to_owned())
            .spawn(move || decode(decoder, &decoding))
            .context("cannot start the audio decoder")?;
        self.rodio.append(source);
        self.loaded = Some(Loaded {
            shared,
            rate,
            frames,
            generation: 0,
            target_frame: frame,
        });
        Ok(())
    }

    fn unload(&mut self) {
        // `clear` leaves the output paused, with nothing queued.
        self.rodio.clear();
        self.loaded = None;
    }

    fn play(&self) {
        self.rodio.play();
    }

    fn pause(&self) {
        self.rodio.pause();
    }

    fn seek(&mut self, position: Duration) {
        let Some(loaded) = &mut self.loaded else {
            return;
        };
        let frame = duration_to_frame(position, loaded.rate).min(loaded.frames);
        loaded.generation += 1;
        loaded.target_frame = frame;
        {
            let mut queue = loaded.shared.queue.lock().expect("queue lock");
            queue.generation = loaded.generation;
            queue.chunks.clear();
            queue.queued_samples = 0;
            queue.seek_to = Some(frame);
        }
        loaded.shared.ended.store(false, Ordering::Relaxed);
        loaded
            .shared
            .generation
            .store(loaded.generation, Ordering::Relaxed);
        loaded.shared.wake.notify_all();
    }

    fn position(&self) -> Duration {
        let Some(loaded) = &self.loaded else {
            return Duration::ZERO;
        };
        let (generation, frame) = unpack(loaded.shared.position.load(Ordering::Relaxed));
        // Nothing of the last seek has reached the output yet: it is where
        // that seek went.
        let frame = if generation == loaded.generation {
            frame
        } else {
            loaded.target_frame
        };
        frame_to_duration(frame, loaded.rate)
    }

    fn duration(&self) -> Duration {
        match &self.loaded {
            Some(loaded) => frame_to_duration(loaded.frames, loaded.rate),
            None => Duration::ZERO,
        }
    }

    /// The output has played the file to its end.
    fn ended(&self) -> bool {
        self.loaded
            .as_ref()
            .is_some_and(|l| l.shared.ended.load(Ordering::Relaxed))
    }

    /// The file could not be decoded any further.
    fn failed(&self) -> bool {
        self.loaded
            .as_ref()
            .is_some_and(|l| l.shared.failed.load(Ordering::Relaxed))
    }
}

fn duration_to_frame(position: Duration, rate: u32) -> u64 {
    (position.as_secs_f64() * f64::from(rate)).round() as u64
}

fn frame_to_duration(frame: u64, rate: u32) -> Duration {
    Duration::from_secs_f64(frame as f64 / f64::from(rate))
}

/// Take from `source` what a sound device would, at the pace it would, and
/// write it to `file`: silence while nothing plays, as a device gets.
fn write_in_real_time(mut source: impl Iterator<Item = f32>, file: File, stop: &AtomicBool) {
    const TICK: Duration = Duration::from_millis(20);
    let per_tick = (FILE_RATE / 50) as usize * usize::from(FILE_CHANNELS);
    let mut file = BufWriter::new(file);
    let started = Instant::now();
    let mut ticks = 0u32;
    while !stop.load(Ordering::Relaxed) {
        for _ in 0..per_tick {
            let sample = source.next().unwrap_or(0.0);
            if file.write_all(&sample.to_le_bytes()).is_err() {
                return;
            }
        }
        // Every tick, so a reader sees what was played up to now.
        if file.flush().is_err() {
            return;
        }
        ticks += 1;
        std::thread::sleep((TICK * ticks).saturating_sub(started.elapsed()));
    }
}

/// [`AudioPlayer`] over the decoder and the sound device. It also keeps the
/// system's media controls ([`NowPlaying`]) telling what it plays; what they
/// ask for comes in through [`Self::remote_play`] and [`Self::remote_pause`].
///
/// Used on the core thread.
pub struct DevicePlayer {
    me: Weak<DevicePlayer>,
    target: OutputTarget,
    now_playing: Rc<dyn NowPlaying>,
    changes: Changes,
    /// Opened with the first file, and kept: `None` before that, and when the
    /// output could not be opened.
    engine: RefCell<Option<Engine>>,
    listener: RefCell<Option<PlayerListener>>,
    watching: RefCell<Option<CancellationToken>>,
    playing: Cell<bool>,
    finished: Cell<bool>,
    unsupported: Cell<bool>,
    loaded: Cell<bool>,
}

impl DevicePlayer {
    pub fn new(
        target: OutputTarget,
        now_playing: Rc<dyn NowPlaying>,
        changes: Changes,
    ) -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            target,
            now_playing,
            changes,
            engine: RefCell::new(None),
            listener: RefCell::new(None),
            watching: RefCell::new(None),
            playing: Cell::new(false),
            finished: Cell::new(false),
            unsupported: Cell::new(false),
            loaded: Cell::new(false),
        })
    }

    fn raise(&self, event: PlayerEvent) {
        let listener = self.listener.borrow().clone();
        if let Some(listener) = listener {
            listener(event);
        }
    }

    /// Set a flag, and tell the listener when that changed it.
    fn set(&self, flag: &Cell<bool>, value: bool, event: PlayerEvent) {
        if self.changes.set(flag, value) {
            self.raise(event);
        }
    }

    fn with_engine<T>(&self, read: impl FnOnce(&mut Engine) -> T) -> Option<T> {
        self.engine.borrow_mut().as_mut().map(read)
    }

    fn mark_unsupported(&self) {
        self.stop_watching();
        self.with_engine(|engine| engine.pause());
        self.set(&self.unsupported, true, PlayerEvent::UnsupportedChanged);
        self.set(&self.playing, false, PlayerEvent::PlayingChanged);
        self.tell_now_playing();
    }

    /// Open the file at `path` in the output, paused at `position`.
    fn load(&self, path: &Path, position: Duration) -> anyhow::Result<()> {
        let mut engine = self.engine.borrow_mut();
        let engine = match &mut *engine {
            Some(engine) => engine,
            None => engine.insert(Engine::open(&self.target)?),
        };
        engine.load(path, position)?;
        // Without a duration, progress and completion cannot be tracked.
        if engine.duration().is_zero() {
            engine.unload();
            anyhow::bail!("this audio has no duration");
        }
        Ok(())
    }

    fn start_watching(&self) {
        self.stop_watching();
        let cancel = CancellationToken::new();
        *self.watching.borrow_mut() = Some(cancel.clone());
        let weak = self.me.clone();
        start(async move {
            while unless_cancelled(&cancel, tokio::time::sleep(WATCH_INTERVAL))
                .await
                .is_some()
            {
                let Some(player) = weak.upgrade() else {
                    return;
                };
                player.watch();
            }
        });
    }

    fn stop_watching(&self) {
        if let Some(watching) = self.watching.take() {
            watching.cancel();
        }
    }

    /// While playing: has the file ended, or broken?
    fn watch(&self) {
        let (ended, failed) = self
            .with_engine(|engine| (engine.ended(), engine.failed()))
            .unwrap_or_default();
        if failed {
            self.mark_unsupported();
        } else if ended {
            self.stop_watching();
            self.with_engine(|engine| engine.pause());
            // The end before the pause: what listens for the pause must
            // already see that this was the end.
            self.set(&self.finished, true, PlayerEvent::FinishedChanged);
            self.set(&self.playing, false, PlayerEvent::PlayingChanged);
            self.tell_now_playing();
        } else {
            // The playhead has moved.
            self.changes.touch();
        }
    }

    fn tell_now_playing(&self) {
        let state = if !self.loaded.get() || self.unsupported.get() {
            NowPlayingState::Stopped
        } else if self.playing.get() {
            NowPlayingState::Playing
        } else {
            NowPlayingState::Paused
        };
        self.now_playing
            .set_state(state, Duration::from_secs_f64(self.elapsed_seconds()));
    }
}

impl AudioPlayer for DevicePlayer {
    fn remote_play(&self) {
        if self.loaded.get() && !self.playing.get() {
            self.raise(PlayerEvent::StartRequested);
        }
    }

    fn remote_pause(&self) {
        if !self.loaded.get() {
            return;
        }
        if self.playing.get() {
            self.toggle_playback();
        } else {
            self.raise(PlayerEvent::PauseWhilePaused);
        }
    }

    fn is_playing(&self) -> bool {
        self.playing.get()
    }

    fn elapsed_seconds(&self) -> f64 {
        if self.finished.get() {
            return self.duration_seconds();
        }
        self.with_engine(|engine| engine.position())
            .unwrap_or_default()
            .as_secs_f64()
    }

    fn duration_seconds(&self) -> f64 {
        self.with_engine(|engine| engine.duration())
            .unwrap_or_default()
            .as_secs_f64()
    }

    fn has_finished_playback(&self) -> bool {
        self.finished.get()
    }

    fn playback_unsupported(&self) -> bool {
        self.unsupported.get()
    }

    fn has_loaded_audio(&self) -> bool {
        self.loaded.get()
    }

    fn set_listener(&self, listener: Option<PlayerListener>) {
        *self.listener.borrow_mut() = listener;
    }

    fn prepare(&self, path: &Path, resume_at_seconds: f64, title: &str, artist: &str) {
        self.stop();
        self.changes.set(&self.loaded, true);
        let position = Duration::from_secs_f64(resume_at_seconds.max(0.0));
        if self.load(path, position).is_err() {
            self.mark_unsupported();
            return;
        }
        let duration = Duration::from_secs_f64(self.duration_seconds());
        self.now_playing.set_episode(title, artist, duration);
        self.tell_now_playing();
    }

    fn toggle_playback(&self) {
        if !self.loaded.get() || self.unsupported.get() {
            return;
        }
        if self.playing.get() {
            self.stop_watching();
            self.with_engine(|engine| engine.pause());
            self.set(&self.playing, false, PlayerEvent::PlayingChanged);
        } else {
            // Play at the end of the file is play from its beginning.
            if self.finished.get() {
                self.seek_to_seconds(0.0);
            }
            self.with_engine(|engine| engine.play());
            self.start_watching();
            self.set(&self.playing, true, PlayerEvent::PlayingChanged);
        }
        self.tell_now_playing();
    }

    fn stop(&self) {
        self.stop_watching();
        // Unloading is what lets go of the file.
        self.with_engine(Engine::unload);
        self.changes.set(&self.loaded, false);
        self.set(&self.playing, false, PlayerEvent::PlayingChanged);
        self.set(&self.finished, false, PlayerEvent::FinishedChanged);
        self.set(&self.unsupported, false, PlayerEvent::UnsupportedChanged);
        self.now_playing.clear();
    }

    fn seek_to_progress(&self, progress: f64) {
        if self.has_duration() {
            self.seek_to_seconds(progress.clamp(0.0, 1.0) * self.duration_seconds());
        }
    }

    fn seek_to_seconds(&self, seconds: f64) {
        if !self.has_duration() || self.unsupported.get() {
            return;
        }
        let duration = self.duration_seconds();
        let target = seconds.clamp(0.0, duration);
        self.with_engine(|engine| engine.seek(Duration::from_secs_f64(target)));
        if target < duration {
            self.set(&self.finished, false, PlayerEvent::FinishedChanged);
        }
        self.changes.touch();
        self.tell_now_playing();
    }

    fn skip(&self, seconds: f64) {
        self.seek_to_seconds(self.elapsed_seconds() + seconds);
    }

    fn set_resume_position(&self, seconds: f64) {
        self.seek_to_seconds(seconds.max(0.0));
    }

    fn set_remote_play_command_enabled(&self, enabled: bool) {
        self.now_playing.set_play_enabled(enabled);
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::audio::testdata::{aac, level, opus, pitch};
    use crate::now_playing::NoNowPlaying;
    use crate::testing::{run, wait_until};

    struct Fixture {
        dir: TempDir,
        player: Rc<DevicePlayer>,
        events: Rc<RefCell<Vec<PlayerEvent>>>,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let player = DevicePlayer::new(
                OutputTarget::File(dir.path().join("out.f32")),
                Rc::new(NoNowPlaying),
                Changes::new(),
            );
            let events = Rc::new(RefCell::new(Vec::new()));
            let heard = events.clone();
            player.set_listener(Some(Rc::new(move |event| heard.borrow_mut().push(event))));
            Self {
                dir,
                player,
                events,
            }
        }

        fn events(&self) -> Vec<PlayerEvent> {
            self.events.borrow().clone()
        }

        /// What went to the output so far: the first channel's samples.
        fn output(&self) -> Vec<f32> {
            let bytes = std::fs::read(self.dir.path().join("out.f32")).unwrap();
            let (samples, _) = bytes.as_chunks::<4>();
            samples
                .iter()
                .step_by(usize::from(FILE_CHANNELS))
                .map(|sample| f32::from_le_bytes(*sample))
                .collect()
        }
    }

    async fn pause(ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }

    #[test]
    fn a_prepared_file_waits_at_its_resume_position_and_plays_from_there() {
        run(async {
            let f = Fixture::new();

            f.player.prepare(&aac(), 1.2, "title", "artist");

            assert!(f.player.has_loaded_audio());
            assert!(!f.player.is_playing());
            assert!(!f.player.playback_unsupported());
            assert_eq!(f.player.duration_seconds(), 3.0);
            assert_eq!(f.player.elapsed_seconds(), 1.2);
            assert!((f.player.progress() - 0.4).abs() < 1e-9);

            f.player.toggle_playback();
            assert!(f.player.is_playing());
            pause(600).await;
            let played = f.player.elapsed_seconds() - 1.2;
            assert!((0.4..0.75).contains(&played), "played {played} s");

            f.player.toggle_playback();
            assert!(!f.player.is_playing());
            // The output takes a pause within a few milliseconds.
            pause(50).await;
            let stopped_at = f.player.elapsed_seconds();
            pause(200).await;
            assert_eq!(f.player.elapsed_seconds(), stopped_at);
            assert_eq!(
                f.events(),
                [PlayerEvent::PlayingChanged, PlayerEvent::PlayingChanged]
            );

            // What was heard: the second second's tone, for as long as it
            // played, and silence since.
            let output = f.output();
            let first = output.iter().position(|s| s.abs() > 0.05).unwrap();
            let last = output.iter().rposition(|s| s.abs() > 0.05).unwrap();
            let heard = (last - first) as f64 / f64::from(FILE_RATE);
            assert!(
                (heard - played).abs() < 0.1,
                "heard {heard} s of {played} s"
            );
            let pitch = pitch(&output[first..last], 1, FILE_RATE);
            assert!((pitch - 500.0).abs() < 10.0, "{pitch} Hz");
            let since = &output[output.len() - FILE_RATE as usize / 10..];
            assert!(level(since) < 0.001);
        });
    }

    #[test]
    fn playing_to_the_end_says_so_and_play_again_starts_over() {
        run(async {
            let f = Fixture::new();
            f.player.prepare(&opus(), 2.6, "title", "artist");

            f.player.toggle_playback();
            wait_until(|| f.player.has_finished_playback(), "the end").await;

            assert!(!f.player.is_playing());
            assert_eq!(f.player.elapsed_seconds(), 3.0);
            // The end before the pause.
            assert_eq!(
                f.events(),
                [
                    PlayerEvent::PlayingChanged,
                    PlayerEvent::FinishedChanged,
                    PlayerEvent::PlayingChanged
                ]
            );

            f.player.toggle_playback();
            assert!(f.player.is_playing());
            assert!(!f.player.has_finished_playback());
            pause(300).await;
            let elapsed = f.player.elapsed_seconds();
            assert!((0.1..0.6).contains(&elapsed), "at {elapsed} s");
        });
    }

    #[test]
    fn a_seek_shows_where_it_went_at_once() {
        run(async {
            let f = Fixture::new();
            f.player.prepare(&aac(), 0.0, "title", "artist");

            f.player.seek_to_seconds(2.5);
            assert_eq!(f.player.elapsed_seconds(), 2.5);

            f.player.toggle_playback();
            pause(300).await;
            let elapsed = f.player.elapsed_seconds();
            assert!((2.6..3.0).contains(&elapsed), "at {elapsed} s");

            f.player.skip(-2.0);
            let after_skip = f.player.elapsed_seconds();
            assert!(
                (after_skip - (elapsed - 2.0)).abs() < 0.05,
                "at {after_skip} s"
            );

            f.player.seek_to_progress(0.5);
            assert_eq!(f.player.elapsed_seconds(), 1.5);
            f.player.skip(-30.0);
            assert_eq!(f.player.elapsed_seconds(), 0.0);
            f.player.set_resume_position(2.0);
            assert_eq!(f.player.elapsed_seconds(), 2.0);
            assert!(f.player.is_playing());
        });
    }

    #[test]
    fn a_file_that_cannot_be_played_is_unsupported_until_it_is_unloaded() {
        run(async {
            let f = Fixture::new();
            let broken = f.dir.path().join("broken.m4a");
            std::fs::write(&broken, b"not audio at all").unwrap();

            f.player.prepare(&broken, 0.0, "title", "artist");

            assert!(f.player.has_loaded_audio());
            assert!(f.player.playback_unsupported());
            assert!(!f.player.has_duration());
            assert_eq!(f.events(), [PlayerEvent::UnsupportedChanged]);
            f.player.toggle_playback();
            assert!(!f.player.is_playing());

            f.player.stop();
            assert!(!f.player.has_loaded_audio());
            assert!(!f.player.playback_unsupported());

            // The next file plays.
            f.player.prepare(&opus(), 0.0, "title", "artist");
            assert!(!f.player.playback_unsupported());
            assert_eq!(f.player.duration_seconds(), 3.0);
        });
    }

    #[test]
    fn the_media_keys_pause_but_leave_the_start_to_the_listener() {
        run(async {
            let f = Fixture::new();

            // With nothing loaded they do nothing.
            f.player.remote_play();
            f.player.remote_pause();
            assert_eq!(f.events(), []);

            f.player.prepare(&aac(), 0.0, "title", "artist");
            f.player.remote_play();
            assert!(!f.player.is_playing());
            f.player.remote_pause();
            assert_eq!(
                f.events(),
                [PlayerEvent::StartRequested, PlayerEvent::PauseWhilePaused]
            );

            f.player.toggle_playback();
            f.player.remote_play();
            f.player.remote_pause();
            assert!(!f.player.is_playing());
            assert_eq!(
                f.events()[2..],
                [PlayerEvent::PlayingChanged, PlayerEvent::PlayingChanged]
            );
        });
    }
}
