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
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use ownplayer_desktop_base::audio_player::{AudioPlayer, PlayerEvent, PlayerListener};
use ownplayer_desktop_base::changes::Changes;
use ownplayer_desktop_base::now_playing::{NowPlaying, NowPlayingState};
use ownplayer_desktop_base::{start, unless_cancelled};
use rodio::mixer::Mixer;
use rodio::{ChannelCount, DeviceSinkBuilder, MixerDeviceSink, SampleRate, Source, cpal};
use tokio_util::sync::CancellationToken;

use crate::audio::{EpisodeDecoder, Unplayable};

/// What the file output writes: interleaved `f32`, little-endian.
pub const FILE_RATE: u32 = 48_000;
pub const FILE_CHANNELS: u16 = 2;

/// How much decoded audio is kept ahead of the output.
const BUFFERED: Duration = Duration::from_secs(2);

/// How often a playing player looks for the end of the file, and tells the
/// window that the playhead has moved.
const WATCH_INTERVAL: Duration = Duration::from_millis(200);

/// How long the output stays open with nothing playing. An open sound device
/// keeps the computer from going to sleep.
const OUTPUT_KEPT: Duration = Duration::from_secs(60);

/// How long a playing player tries to get a sound device back before it
/// pauses. A Bluetooth headphone takes a moment to become usable after the
/// system has switched to it.
const OUTPUT_AWAITED: Duration = Duration::from_secs(5);

/// How long one of those tries waits for the device to open. Opening one that
/// stalls may never return, and the player must go on without it.
const OUTPUT_OPENING: Duration = Duration::from_millis(500);

/// The time between two of those tries.
const OUTPUT_RETRY: Duration = Duration::from_millis(500);

/// How long an output has to last for its loss to be a new one, with
/// [`OUTPUT_AWAITED`] of its own. Less, and a device that opens and is lost
/// again each time would be tried for ever.
const OUTPUT_SETTLED: Duration = Duration::from_secs(1);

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
    /// The [`EpisodeSource`] that may take chunks. One of a closed output can
    /// still be asked for samples until its device is gone.
    source: u64,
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
                    if let Err(error) = &sought {
                        log::error!("Cannot decode from another position: {error:#}");
                    }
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
            Err(error) => {
                log::error!("Cannot decode any further: {error:#}");
                Chunk::Failed
            }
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
    /// Which one it is: see [`Queue::source`].
    id: u64,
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
        if queue.generation != generation || queue.source != self.id {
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

/// Whether the stream plays nothing more after this error, and has to be
/// opened again.
fn ends_stream(kind: cpal::ErrorKind) -> bool {
    match kind {
        cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::StreamInvalidated => true,
        // `DeviceChanged` is that the default device is another one now: the
        // system has moved the stream to it, which plays on.
        cpal::ErrorKind::DeviceChanged
        | cpal::ErrorKind::RealtimeDenied
        | cpal::ErrorKind::Xrun => false,
        // On Windows the stream's thread ends with any other error. Elsewhere
        // it can be about a single callback.
        _ => cfg!(windows),
    }
}

enum Sink {
    Device(#[allow(dead_code)] MixerDeviceSink),
    File(Arc<AtomicBool>),
}

impl Drop for Sink {
    fn drop(&mut self) {
        if let Sink::File(stop) = self {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

/// The open output. A sound device's runs, and keeps the computer awake, for
/// as long as this lives, playing or not.
struct Output {
    mixer: Mixer,
    /// Plays what is loaded, and only that: see [`Self::set_source`].
    player: Option<rodio::Player>,
    /// The sound device went away: nothing is played any more.
    lost: Arc<AtomicBool>,
    _sink: Sink,
}

impl Output {
    fn open(target: &OutputTarget) -> anyhow::Result<Self> {
        let lost = Arc::new(AtomicBool::new(false));
        let (sink, mixer) = match target {
            OutputTarget::File(path) => {
                let file = File::options()
                    .create(true)
                    .append(true)
                    .open(path)
                    .with_context(|| format!("cannot write {}", path.display()))?;
                let (mixer, source) = rodio::mixer::mixer(
                    NonZero::new(FILE_CHANNELS).expect("not zero"),
                    NonZero::new(FILE_RATE).expect("not zero"),
                );
                let stop = Arc::new(AtomicBool::new(false));
                let stopped = Arc::clone(&stop);
                std::thread::Builder::new()
                    .name("audio-file".to_owned())
                    .spawn(move || write_in_real_time(source, file, &stopped))
                    .context("cannot start the audio file writer")?;
                (Sink::File(stop), mixer)
            }
            OutputTarget::Device => {
                let losing = Arc::clone(&lost);
                let mut sink = DeviceSinkBuilder::from_default_device()
                    .and_then(|builder| {
                        builder
                            .with_error_callback(move |error: cpal::Error| {
                                log::warn!("The sound device: {error}");
                                if ends_stream(error.kind()) {
                                    losing.store(true, Ordering::Relaxed);
                                }
                            })
                            .open_sink_or_fallback()
                    })
                    .context("cannot open the sound device")?;
                sink.log_on_drop(false);
                let mixer = sink.mixer().clone();
                (Sink::Device(sink), mixer)
            }
        };
        Ok(Self {
            mixer,
            player: None,
            lost,
            _sink: sink,
        })
    }

    /// [`Self::open`] on a thread of its own, which may stall there. An output
    /// that nobody waits for any more is closed there.
    fn open_apart(target: &OutputTarget) -> anyhow::Result<Receiver<anyhow::Result<Self>>> {
        // cpal keeps a COM object of the first thread that uses it, which must
        // outlive all others (RustAudio/cpal#1302): that is this one.
        #[cfg(windows)]
        if matches!(target, OutputTarget::Device) {
            use rodio::cpal::traits::HostTrait;
            let _ = cpal::default_host().default_output_device();
        }
        let (opened, opening) = sync_channel(1);
        let target = target.clone();
        std::thread::Builder::new()
            .name("audio-open".to_owned())
            .spawn(move || drop(opened.send(Self::open(&target))))
            .context("cannot start opening the sound device")?;
        Ok(opening)
    }

    /// Replace what is played with `source`, paused.
    ///
    /// Each source has a player of its own. The mixer converts a player's sound
    /// to the device's rate and channels, and looks at what it converts from
    /// only at the end of a span, which an [`EpisodeSource`] does not have: a
    /// second one on the same player would play as if it were in the format of
    /// the first, at the wrong speed and pitch.
    fn set_source(&mut self, source: EpisodeSource) {
        let (player, queue) = rodio::Player::new();
        player.pause();
        // Before the mixer has it, which reads the format there and then.
        player.append(source);
        self.mixer.add(queue);
        // The one before it stops when it is dropped.
        self.player = Some(player);
    }

    /// Close it without waiting for the sound device, which can take long to
    /// let go, or never do so once it is lost.
    fn close(self) {
        // Where no thread can be started, it is dropped here.
        let _ = std::thread::Builder::new()
            .name("audio-close".to_owned())
            .spawn(move || drop(self));
    }
}

struct Loaded {
    shared: Arc<Shared>,
    channels: ChannelCount,
    rate: SampleRate,
    frames: u64,
    generation: u64,
    /// Where the last seek went, or where the file was loaded at.
    target_frame: u64,
}

impl Loaded {
    /// What an output plays of it, from where it is.
    fn source(&self) -> EpisodeSource {
        EpisodeSource {
            shared: Arc::clone(&self.shared),
            id: self.shared.queue.lock().expect("queue lock").source,
            channels: self.channels,
            rate: self.rate,
            total: frame_to_duration(self.frames, self.rate.get()),
            samples: Vec::new(),
            next: 0,
            generation: 0,
            frame: self.target_frame,
            idle: 0,
        }
    }
}

impl Drop for Loaded {
    fn drop(&mut self) {
        self.shared.queue.lock().expect("queue lock").stop = true;
        self.shared.wake.notify_all();
    }
}

/// The output and what is loaded into it.
struct Engine {
    target: OutputTarget,
    /// Opened to play, and closed again by [`Self::close_output`].
    output: Option<Output>,
    /// The output to come, while its device takes long to open.
    opening: Option<Receiver<anyhow::Result<Output>>>,
    loaded: Option<Loaded>,
}

impl Engine {
    fn new(target: OutputTarget) -> Self {
        Self {
            target,
            output: None,
            opening: None,
            loaded: None,
        }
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
                source: 0,
                stop: false,
            }),
            wake: Condvar::new(),
            generation: AtomicU64::new(0),
            position: AtomicU64::new(pack(0, frame)),
            ended: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        });
        let decoding = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("audio-decode".to_owned())
            .spawn(move || decode(decoder, &decoding))
            .context("cannot start the audio decoder")?;
        let loaded = Loaded {
            shared,
            channels,
            rate: NonZero::new(rate).context("no sample rate")?,
            frames,
            generation: 0,
            target_frame: frame,
        };
        if let Some(output) = &mut self.output {
            output.set_source(loaded.source());
        }
        self.loaded = Some(loaded);
        Ok(())
    }

    fn unload(&mut self) {
        self.stop_opening();
        if self.output_lost() {
            self.close_output();
        }
        if let Some(output) = &mut self.output {
            output.player = None;
        }
        self.loaded = None;
    }

    /// Fails when there is no sound device to play on.
    fn play(&mut self) -> anyhow::Result<()> {
        if self.output_lost() {
            self.close_output();
        }
        if self.output.is_none() {
            let mut output = self.open_output()?;
            if let Some(loaded) = &self.loaded {
                output.set_source(loaded.source());
            }
            self.output = Some(output);
        }
        if let Some(player) = self.player() {
            player.play();
        }
        Ok(())
    }

    /// Fails when it takes too long. The next call goes on waiting for it.
    fn open_output(&mut self) -> anyhow::Result<Output> {
        let opening = match self.opening.take() {
            Some(opening) => opening,
            None => Output::open_apart(&self.target)?,
        };
        match opening.recv_timeout(OUTPUT_OPENING) {
            Ok(opened) => opened,
            Err(RecvTimeoutError::Timeout) => {
                self.opening = Some(opening);
                bail!("the sound device is still opening")
            }
            Err(RecvTimeoutError::Disconnected) => bail!("cannot open the sound device"),
        }
    }

    /// Do without the output that is still opening.
    fn stop_opening(&mut self) {
        if let Some(opening) = self.opening.take()
            && let Ok(Ok(output)) = opening.try_recv()
        {
            output.close();
        }
    }

    fn pause(&mut self) {
        self.stop_opening();
        if let Some(player) = self.player() {
            player.pause();
        }
    }

    fn player(&self) -> Option<&rodio::Player> {
        self.output.as_ref()?.player.as_ref()
    }

    fn output_lost(&self) -> bool {
        self.output
            .as_ref()
            .is_some_and(|output| output.lost.load(Ordering::Relaxed))
    }

    /// Whether what plays is heard: false when there is no output, or its
    /// sound device is gone.
    fn has_output(&self) -> bool {
        self.output.is_some() && !self.output_lost()
    }

    /// Let go of the sound device. What is loaded stays, at its position.
    fn close_output(&mut self) {
        if let Some(output) = self.output.take() {
            if let Some(loaded) = &self.loaded {
                loaded.shared.queue.lock().expect("queue lock").source += 1;
            }
            output.close();
            // What the output had taken and not played is decoded again.
            self.seek(self.position());
        }
    }

    fn seek(&mut self, position: Duration) {
        let Some(loaded) = &mut self.loaded else {
            return;
        };
        let frame = duration_to_frame(position, loaded.rate.get()).min(loaded.frames);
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
        frame_to_duration(frame, loaded.rate.get())
    }

    fn duration(&self) -> Duration {
        match &self.loaded {
            Some(loaded) => frame_to_duration(loaded.frames, loaded.rate.get()),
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

/// A sound device that a playing player is without, or had to open again.
#[derive(Clone, Copy)]
struct OutputLoss {
    since: Instant,
    tried: Instant,
}

/// [`AudioPlayer`] over the decoder and the sound device. It also keeps the
/// system's media controls ([`NowPlaying`]) telling what it plays; what they
/// ask for comes in through [`Self::remote_play`] and [`Self::remote_pause`].
///
/// Used on the core thread.
pub struct DevicePlayer {
    me: Weak<DevicePlayer>,
    now_playing: Rc<dyn NowPlaying>,
    changes: Changes,
    engine: RefCell<Engine>,
    output_kept: Cell<Duration>,
    output_awaited: Cell<Duration>,
    output_loss: Cell<Option<OutputLoss>>,
    /// Closes the output, unless something plays before that.
    closing: RefCell<Option<CancellationToken>>,
    listener: RefCell<Option<PlayerListener>>,
    watching: RefCell<Option<CancellationToken>>,
    playing: Cell<bool>,
    finished: Cell<bool>,
    unsupported: Cell<bool>,
    unsupported_reason: RefCell<Option<String>>,
    loaded: Cell<bool>,
}

impl DevicePlayer {
    pub fn new(
        target: OutputTarget,
        now_playing: Rc<dyn NowPlaying>,
        changes: Changes,
    ) -> Rc<Self> {
        if let OutputTarget::File(path) = &target {
            // Each run is a recording of its own. A path that cannot be
            // written is reported when the output is opened.
            let _ = File::create(path);
        }
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            now_playing,
            changes,
            engine: RefCell::new(Engine::new(target)),
            output_kept: Cell::new(OUTPUT_KEPT),
            output_awaited: Cell::new(OUTPUT_AWAITED),
            output_loss: Cell::new(None),
            closing: RefCell::new(None),
            listener: RefCell::new(None),
            watching: RefCell::new(None),
            playing: Cell::new(false),
            finished: Cell::new(false),
            unsupported: Cell::new(false),
            unsupported_reason: RefCell::new(None),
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

    fn with_engine<T>(&self, read: impl FnOnce(&mut Engine) -> T) -> T {
        read(&mut self.engine.borrow_mut())
    }

    /// Nothing plays now: close the output in a while.
    fn close_output_later(&self) {
        self.keep_output();
        let cancel = CancellationToken::new();
        *self.closing.borrow_mut() = Some(cancel.clone());
        let weak = self.me.clone();
        let kept = self.output_kept.get();
        start(async move {
            if unless_cancelled(&cancel, tokio::time::sleep(kept))
                .await
                .is_some()
                && let Some(player) = weak.upgrade()
            {
                player.with_engine(Engine::close_output);
            }
        });
    }

    fn keep_output(&self) {
        if let Some(closing) = self.closing.take() {
            closing.cancel();
        }
    }

    fn mark_unsupported(&self) {
        self.stop_watching();
        self.with_engine(|engine| engine.pause());
        self.close_output_later();
        self.set(&self.unsupported, true, PlayerEvent::UnsupportedChanged);
        self.set(&self.playing, false, PlayerEvent::PlayingChanged);
        self.tell_now_playing();
    }

    /// Open the file at `path` in the output, paused at `position`.
    fn load(&self, path: &Path, position: Duration) -> anyhow::Result<()> {
        let mut engine = self.engine.borrow_mut();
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
        self.output_loss.set(None);
        if let Some(watching) = self.watching.take() {
            watching.cancel();
        }
    }

    fn pause(&self) {
        self.stop_watching();
        self.with_engine(|engine| engine.pause());
        self.close_output_later();
        self.set(&self.playing, false, PlayerEvent::PlayingChanged);
        self.tell_now_playing();
    }

    /// While playing: has the file ended, or broken, or the sound device gone?
    fn watch(&self) {
        let (ended, failed, heard) =
            self.with_engine(|engine| (engine.ended(), engine.failed(), engine.has_output()));
        if failed {
            self.mark_unsupported();
        } else if ended {
            self.stop_watching();
            self.with_engine(|engine| engine.pause());
            self.close_output_later();
            // The end before the pause: what listens for the pause must
            // already see that this was the end.
            self.set(&self.finished, true, PlayerEvent::FinishedChanged);
            self.set(&self.playing, false, PlayerEvent::PlayingChanged);
            self.tell_now_playing();
        } else if heard {
            if let Some(loss) = self.output_loss.get()
                && loss.tried.elapsed() >= OUTPUT_SETTLED
            {
                self.output_loss.set(None);
            }
            // The playhead has moved.
            self.changes.touch();
        } else {
            self.reopen_output();
        }
    }

    /// Play on, on the default sound device there is now: the stream to the one
    /// before it has ended. Pauses when none can be opened for a while, and
    /// says so. The file is as good as before: Play tries again.
    fn reopen_output(&self) {
        let now = Instant::now();
        let loss = self.output_loss.get();
        let since = loss.map_or(now, |loss| loss.since);
        if now - since >= self.output_awaited.get() {
            log::error!("Paused: no sound device could be opened");
            self.pause();
            self.raise(PlayerEvent::OutputUnavailable);
            return;
        }
        if loss.is_some_and(|loss| now - loss.tried < OUTPUT_RETRY) {
            return;
        }
        match self.with_engine(Engine::play) {
            Ok(()) if self.playing.get() => {
                log::info!("Playing on the default sound device there is now");
            }
            Ok(()) => {}
            Err(error) => log::warn!("Cannot play yet: {error:#}"),
        }
        // Opening can take long: the next try is counted from here.
        self.output_loss.set(Some(OutputLoss {
            since,
            tried: Instant::now(),
        }));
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
        self.with_engine(|engine| engine.position()).as_secs_f64()
    }

    fn duration_seconds(&self) -> f64 {
        self.with_engine(|engine| engine.duration()).as_secs_f64()
    }

    fn has_finished_playback(&self) -> bool {
        self.finished.get()
    }

    fn playback_unsupported(&self) -> bool {
        self.unsupported.get()
    }

    fn unsupported_reason(&self) -> Option<String> {
        self.unsupported_reason.borrow().clone()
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
        if let Err(error) = self.load(path, position) {
            log::error!("Cannot load the audio: {error:#}");
            *self.unsupported_reason.borrow_mut() =
                error.downcast_ref::<Unplayable>().map(ToString::to_string);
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
            self.pause();
            return;
        }
        // Play at the end of the file is play from its beginning.
        if self.finished.get() {
            self.seek_to_seconds(0.0);
        }
        self.keep_output();
        self.start_watching();
        // Tries again from there when it cannot be opened now.
        self.reopen_output();
        self.set(&self.playing, true, PlayerEvent::PlayingChanged);
        self.tell_now_playing();
    }

    fn stop(&self) {
        self.stop_watching();
        // Unloading is what lets go of the file.
        self.with_engine(Engine::unload);
        self.close_output_later();
        self.changes.set(&self.loaded, false);
        self.set(&self.playing, false, PlayerEvent::PlayingChanged);
        self.set(&self.finished, false, PlayerEvent::FinishedChanged);
        self.unsupported_reason.take();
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
    use ownplayer_desktop_base::now_playing::NoNowPlaying;
    use ownplayer_desktop_base::testing::{run, wait_until};
    use tempfile::TempDir;

    use super::*;
    use crate::audio::testdata::{aac, bare_mp3, he_aac, he_aac_unstated, level, opus, pitch};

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
    fn an_mp3_too_large_to_measure_is_unsupported_and_says_why() {
        run(async {
            let f = Fixture::new();
            let path = f.dir.path().join("large.mp3");
            std::fs::write(&path, bare_mp3()).unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            file.set_len(200 << 20).unwrap();

            f.player.prepare(&path, 0.0, "title", "artist");

            assert!(f.player.playback_unsupported());
            let reason = f.player.unsupported_reason().unwrap();
            assert!(reason.contains("over 100 MB"), "{reason}");

            f.player.stop();
            assert_eq!(f.player.unsupported_reason(), None);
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
    fn the_output_is_closed_a_while_after_a_pause_and_opened_again_to_play_on() {
        run(async {
            let f = Fixture::new();
            let open = || f.player.with_engine(|engine| engine.output.is_some());
            f.player.output_kept.set(Duration::from_millis(100));
            f.player.prepare(&aac(), 1.2, "title", "artist");
            assert!(!open());

            f.player.toggle_playback();
            pause(300).await;
            // Not while it plays.
            assert!(open());
            f.player.toggle_playback();
            assert!(open());
            pause(50).await;
            let paused_at = f.player.elapsed_seconds();
            wait_until(|| !open(), "the output to close").await;
            assert_eq!(f.player.elapsed_seconds(), paused_at);

            let recorded = f.output().len();
            f.player.toggle_playback();
            pause(500).await;
            let played = f.player.elapsed_seconds() - paused_at;
            assert!((0.3..0.65).contains(&played), "played {played} s");
            assert!(level(&f.output()[recorded..]) > 0.05);
        });
    }

    #[test]
    fn a_file_plays_at_its_own_pitch_after_one_of_another_format() {
        run(async {
            let f = Fixture::new();
            // 32 kHz stereo and 48 kHz mono, both ways round, on one output, and
            // 44.1 kHz stereo that is stored as 22.05 kHz mono.
            for path in [aac(), opus(), aac(), he_aac(), he_aac_unstated()] {
                f.player.prepare(&path, 0.0, "title", "artist");
                // The file before it is heard for a moment after it is stopped.
                let silent = |output: Vec<f32>| {
                    let mut last = output.iter().rev().take(FILE_RATE as usize / 10);
                    last.all(|sample| *sample == 0.0)
                };
                wait_until(|| silent(f.output()), "the end of the file before").await;
                let recorded = f.output().len();
                f.player.toggle_playback();
                let half_a_second = || {
                    let output = f.output().split_off(recorded);
                    let first = output.iter().position(|s| s.abs() > 0.05)?;
                    let heard = output.get(first..first + FILE_RATE as usize / 2)?;
                    Some(heard.to_vec())
                };
                wait_until(|| half_a_second().is_some(), "half a second of sound").await;
                let heard = half_a_second().unwrap();
                f.player.stop();

                let pitch = pitch(&heard, 1, FILE_RATE);
                assert!((pitch - 300.0).abs() < 10.0, "{path:?}: {pitch} Hz");
            }
        });
    }

    /// The sound device of the player's output goes away.
    fn lose_output(player: &DevicePlayer) {
        player.with_engine(|engine| {
            let output = engine.output.as_ref().unwrap();
            output.lost.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn playback_goes_on_when_the_sound_device_is_lost() {
        run(async {
            for path in [aac(), opus()] {
                let f = Fixture::new();
                f.player.prepare(&path, 0.0, "title", "artist");
                f.player.toggle_playback();
                pause(300).await;

                lose_output(&f.player);
                let lost_at = f.player.elapsed_seconds();
                let since = Instant::now();
                let heard = || f.player.with_engine(|engine| engine.has_output());
                wait_until(heard, "another output").await;
                let recorded = f.output().len();
                pause(700).await;

                // From where it was, and nothing of it skipped.
                let played = f.player.elapsed_seconds() - lost_at;
                let passed = since.elapsed().as_secs_f64();
                assert!(
                    (passed - 0.3..passed + 0.1).contains(&played),
                    "played {played} s in {passed} s"
                );
                assert!(level(&f.output()[recorded..]) > 0.05);
                assert_eq!(f.events(), [PlayerEvent::PlayingChanged]);

                // Another file does not wait for the lost output.
                lose_output(&f.player);
                f.player.stop();
                assert!(f.player.with_engine(|engine| engine.output.is_none()));
            }
        });
    }

    #[test]
    fn each_loss_of_a_sound_device_has_its_own_time_to_get_another() {
        run(async {
            let f = Fixture::new();
            f.player.output_awaited.set(Duration::from_millis(1200));
            f.player.prepare(&aac(), 0.0, "title", "artist");
            f.player.toggle_playback();
            pause(100).await;

            lose_output(&f.player);
            let heard = || f.player.with_engine(|engine| engine.has_output());
            wait_until(heard, "another output").await;
            // Longer than it takes to settle, and than what it had to get one.
            pause(1400).await;
            lose_output(&f.player);
            pause(400).await;

            assert!(f.player.is_playing());
            assert!(f.player.with_engine(|engine| engine.has_output()));
        });
    }

    #[test]
    fn a_sound_device_lost_while_paused_is_replaced_by_play() {
        run(async {
            let f = Fixture::new();
            f.player.prepare(&aac(), 0.0, "title", "artist");
            f.player.toggle_playback();
            pause(200).await;
            f.player.toggle_playback();
            pause(50).await;
            lose_output(&f.player);
            let paused_at = f.player.elapsed_seconds();
            pause(300).await;
            assert!(!f.player.is_playing());

            f.player.toggle_playback();
            pause(400).await;
            assert!(f.player.is_playing());
            assert!(f.player.elapsed_seconds() > paused_at + 0.2);
        });
    }

    #[test]
    fn without_a_sound_device_play_pauses_again_and_can_be_retried() {
        run(async {
            let f = Fixture::new();
            let dir = f.dir.path().join("missing");
            let player = DevicePlayer::new(
                OutputTarget::File(dir.join("out.f32")),
                Rc::new(NoNowPlaying),
                Changes::new(),
            );
            let heard = f.events.clone();
            player.set_listener(Some(Rc::new(move |event| heard.borrow_mut().push(event))));
            player.output_awaited.set(Duration::from_millis(700));
            player.prepare(&aac(), 1.0, "title", "artist");

            player.toggle_playback();
            wait_until(|| !player.is_playing(), "the pause").await;

            // Nothing is wrong with the file.
            assert!(!player.playback_unsupported());
            assert_eq!(player.elapsed_seconds(), 1.0);
            assert_eq!(
                f.events(),
                [
                    PlayerEvent::PlayingChanged,
                    PlayerEvent::PlayingChanged,
                    PlayerEvent::OutputUnavailable
                ]
            );

            // The device comes while Play waits for it.
            player.toggle_playback();
            pause(100).await;
            std::fs::create_dir(&dir).unwrap();
            wait_until(|| player.elapsed_seconds() > 1.1, "the sound").await;
            assert!(player.is_playing());
        });
    }

    /// Opening a pipe to write stalls until somebody reads from it.
    #[cfg(unix)]
    #[test]
    fn a_sound_device_that_stalls_when_opened_is_given_up_and_not_used_later() {
        run(async {
            let f = Fixture::new();
            let pipe = f.dir.path().join("pipe");
            let made = std::process::Command::new("mkfifo").arg(&pipe).status();
            assert!(made.unwrap().success());
            f.player.with_engine(|engine| {
                engine.target = OutputTarget::File(pipe.clone());
            });
            f.player.output_awaited.set(Duration::from_millis(700));
            f.player.prepare(&aac(), 1.0, "title", "artist");

            let since = Instant::now();
            f.player.toggle_playback();
            assert!(since.elapsed() < Duration::from_millis(900));
            wait_until(|| !f.player.is_playing(), "the pause").await;
            assert_eq!(f.events().last(), Some(&PlayerEvent::OutputUnavailable));
            assert_eq!(f.player.elapsed_seconds(), 1.0);

            // It opens after all, and is closed again: the pipe has an end.
            let read = tokio::task::spawn_blocking(move || std::fs::read(pipe));
            let read = tokio::time::timeout(Duration::from_secs(5), read).await;
            read.expect("the output to close").unwrap().unwrap();
            assert!(f.player.with_engine(|engine| engine.output.is_none()));
            assert!(!f.player.is_playing());
        });
    }

    #[test]
    fn a_sound_device_lost_each_time_it_is_opened_is_given_up() {
        run(async {
            let f = Fixture::new();
            f.player.output_awaited.set(Duration::from_millis(1200));
            f.player.prepare(&aac(), 0.0, "title", "artist");
            f.player.toggle_playback();

            let still_playing = || {
                if f.player.with_engine(|engine| engine.has_output()) {
                    lose_output(&f.player);
                }
                f.player.is_playing()
            };
            wait_until(|| !still_playing(), "the pause").await;

            assert_eq!(f.events().last(), Some(&PlayerEvent::OutputUnavailable));
            assert!(!f.player.playback_unsupported());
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
