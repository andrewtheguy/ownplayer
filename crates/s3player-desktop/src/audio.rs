//! Decoding a track's file: `.m4a` (AAC-LC and HE-AAC), `.ogg` (Opus) and
//! `.mp3`, with seeking.
//!
//! symphonia reads all three and decodes AAC-LC and MP3; Opus packets go to
//! libopus, and those of HE-AAC to the system's decoder ([`he_aac`]). Samples
//! come out interleaved `f32` at the file's own rate, and a position is a count
//! of frames from the start of what is heard: encoder delay and padding are
//! never part of it.

mod he_aac;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, anyhow, bail};
use symphonia::core::codecs::audio::well_known::{CODEC_ID_MP3, CODEC_ID_OPUS};
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::{TimeBase, Timestamp};

/// Opus always decodes at this rate, whatever the encoder was given.
const OPUS_RATE: u32 = 48_000;
/// The longest Opus packet: 120 ms.
const OPUS_MAX_FRAMES: usize = 5760;
/// What an Opus decoder needs to hear before its output is right again after
/// a jump (RFC 7845, section 4.6): 80 ms.
const OPUS_PREROLL_FRAMES: u64 = 3840;
/// An AAC frame is built on the one before it, so the first one decoded after
/// a jump is wrong: two frames are decoded and thrown away.
const AAC_PREROLL_FRAMES: u64 = 2048;
/// How far before the target decoding restarts after a seek in HE-AAC, whose
/// packets do not all say how the treble and the stereo are made: Apple's
/// encoder says it about every two seconds, and until then both are wrong.
const HE_AAC_PREROLL_FRAMES: u64 = 48 * he_aac::FRAMES as u64;
/// An MP3 frame can hold its sound in the 511 bytes before it, which is up to
/// ten frames at the lowest bit rates, and is built on the one before it.
const MP3_PREROLL_FRAMES: u64 = 11 * 1152;

/// The largest MP3 whose frames are counted when the file does not state its
/// length: about a quarter of a second of reading, on the app's thread.
const MAX_MEASURED_BYTES: u64 = 100 << 20;

/// Why a sound file is not played, where there is more to say than that. The
/// messages are for the user.
#[derive(Debug, thiserror::Error)]
pub enum Unplayable {
    #[error(
        "This MP3 doesn't state its length and is over 100 MB, too large to measure. Saving it \
         again with an audio editor usually adds the length."
    )]
    TooLargeToMeasure,
    /// The "N" editions of Windows come without Media Foundation.
    #[cfg(windows)]
    #[error(
        "This recording is in HE-AAC, which this edition of Windows plays only with the Media \
         Feature Pack. Add it in Settings, under Optional features."
    )]
    MissingMediaFeatures,
}

/// An MP3 file that does not say how large it is. From the size the reader
/// guesses the length of a file whose encoder wrote none, by its first frames:
/// wrong at a varying bit rate, and then it seeks no further than its guess.
struct UnsizedFile(File);

impl Read for UnsizedFile {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Seek for UnsizedFile {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.0.seek(to)
    }
}

impl MediaSource for UnsizedFile {
    fn is_seekable(&self) -> bool {
        self.0.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

enum Codec {
    Symphonia(Box<dyn AudioDecoder>),
    HeAac(he_aac::Decoder),
    Opus(opus::Decoder),
}

pub struct EpisodeDecoder {
    format: Box<dyn FormatReader>,
    track_id: u32,
    time_base: TimeBase,
    codec: Codec,
    rate: u32,
    channels: usize,
    frames: u64,
    /// The frames the encoder put before the sound (AAC priming, Opus
    /// pre-skip, MP3 delay): what is decoded first and never heard. Positions
    /// here do not count them.
    delay: u64,
    /// The frames a decoder gives before those of the packet it was started
    /// with.
    lead: u64,
    /// The reader's timestamp of the first frame decoded.
    start: i64,
    /// The reader's timestamp behind the last packet, where that is known. The
    /// MP4 reader cannot go back once it was asked for a packet after that.
    end: Option<i64>,
    at_end: bool,
    preroll: u64,
    /// Interleaved samples of the last packet decoded.
    chunk: Vec<f32>,
    /// Frames to throw away from what is decoded next, to land exactly on a
    /// position after a seek.
    discard: u64,
    /// The position of the next frame [`Self::next_chunk`] gives.
    position: u64,
}

impl EpisodeDecoder {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let bytes = file.metadata()?.len();
        let extension = path.extension().and_then(|e| e.to_str());
        let source: Box<dyn MediaSource> = if extension == Some("mp3") {
            Box::new(UnsizedFile(file))
        } else {
            Box::new(file)
        };
        let stream = MediaSourceStream::new(source, Default::default());
        let mut hint = Hint::new();
        if let Some(extension) = extension {
            hint.with_extension(extension);
        }
        let mut format = symphonia::default::get_probe()
            .probe(
                &hint,
                stream,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| anyhow!("not a file this app can read: {e}"))?;

        let track = format
            .default_track(TrackType::Audio)
            .context("the file has no audio track")?;
        let track_id = track.id;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .context("the audio track does not say how it is coded")?;
        let mut channels = params
            .channels
            .as_ref()
            .map(|c| c.count())
            .context("unknown channel count")?;
        if !(1..=2).contains(&channels) {
            bail!("{channels} channels: only mono and stereo are played");
        }

        let time_base = track.time_base.context("the track has no time base")?;
        // The reader's count of what it gives, the delay with it.
        let mut total = match (track.num_frames, track.duration) {
            (Some(frames), _) => Some(frames),
            (None, Some(duration)) => {
                let time = time_base
                    .calc_duration(duration)
                    .context("the track is too long")?;
                let rate = params.sample_rate.context("unknown sample rate")?;
                Some((time.as_secs_f64() * f64::from(rate)).round() as u64)
            }
            (None, None) => None,
        };
        let mut start = 0;
        let mut end = None;
        let mut lead = 0;
        let mut missing = 0;
        let (codec, rate, preroll, delay) = if params.codec == CODEC_ID_OPUS {
            // The reader gives the pre-skip of `OpusHead` and trims nothing.
            let delay = u64::from(track.delay.unwrap_or(0));
            (
                Codec::Opus(new_opus(channels)?),
                OPUS_RATE,
                OPUS_PREROLL_FRAMES,
                delay,
            )
        } else if params.codec == CODEC_ID_MP3 {
            // The encoder's delay and padding are cut here, as for the others.
            let options = AudioDecoderOptions::default().gapless(false);
            let decoder = symphonia::default::get_codecs()
                .make_audio_decoder(params, &options)
                .map_err(|e| anyhow!("no decoder for this audio: {e}"))?;
            let rate = params.sample_rate.context("unknown sample rate")?;
            // The reader counts from the sound, after the delay.
            let delay = u64::from(track.delay.unwrap_or(0));
            start = -(delay as i64);
            total = Some(match total {
                Some(frames) => frames + delay,
                None if bytes > MAX_MEASURED_BYTES => bail!(Unplayable::TooLargeToMeasure),
                None => count_frames(format.as_mut(), start)?,
            });
            (Codec::Symphonia(decoder), rate, MP3_PREROLL_FRAMES, delay)
        } else {
            let params = params.clone();
            let length = track
                .duration
                .context("the file does not say how long it is")?;
            end = i64::try_from(length.get()).ok();
            let specific_config = params.extra_data.as_deref().unwrap_or_default();
            let he_aac = match he_aac::stated(specific_config) {
                he_aac::Stated::HeAac(config) => Some(config),
                he_aac::Stated::Perhaps(config) => {
                    let packets = first_packets(format.as_mut(), track_id, end)?;
                    he_aac::is_in(&packets).then_some(config)
                }
                he_aac::Stated::Other => None,
            };
            let (codec, rate, preroll) = if let Some(config) = he_aac {
                channels = he_aac::CHANNELS;
                lead = he_aac::Decoder::LEAD;
                missing = he_aac::DELAY;
                let decoder = new_he_aac(config)?;
                (Codec::HeAac(decoder), config.rate(), HE_AAC_PREROLL_FRAMES)
            } else {
                let decoder = symphonia::default::get_codecs()
                    .make_audio_decoder(&params, &AudioDecoderOptions::default())
                    .map_err(|e| anyhow!("no decoder for this audio: {e}"))?;
                // What the sound is coded at. The file also has a rate for
                // whoever looks no further, and that can be another one.
                let rate = decoder.codec_params().sample_rate;
                let rate = rate.context("unknown sample rate")?;
                (Codec::Symphonia(decoder), rate, AAC_PREROLL_FRAMES)
            };
            // By its time, which counts in units of its own.
            let time = time_base
                .calc_duration(length)
                .context("the track is too long")?;
            let decoded = (time.as_secs_f64() * f64::from(rate)).round() as u64;
            total = Some(decoded.saturating_sub(missing));
            // The reader does not read MP4 edit lists, where the priming is.
            let ticks = mp4_edit_start(path).unwrap_or(0);
            let delay = ticks * u64::from(rate) * u64::from(time_base.numer.get())
                / u64::from(time_base.denom.get());
            (codec, rate, preroll, delay)
        };

        // A file whose length is unknown cannot be scrubbed or resumed.
        let total = total.context("the file does not say how long it is")?;
        let frames = total
            .checked_sub(delay)
            .context("the file is shorter than its own lead-in")?;

        Ok(Self {
            format,
            track_id,
            time_base,
            codec,
            rate,
            channels,
            frames,
            delay,
            lead,
            start,
            end,
            at_end: false,
            preroll,
            chunk: Vec::new(),
            discard: delay + lead,
            position: 0,
        })
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The length of what is heard, in frames.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// The position of the next frame [`Self::next_chunk`] gives.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Continue from `frame`, exactly.
    pub fn seek(&mut self, frame: u64) -> anyhow::Result<()> {
        let frame = frame.min(self.frames);
        // Where `frame` is in the reader's count, and a little before it for
        // the decoder to settle on.
        let wanted = frame + self.delay;
        let ts = self.frame_to_ts(wanted.saturating_sub(self.preroll));
        let seeked = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Timestamp {
                    ts,
                    track_id: self.track_id,
                },
            )
            .map_err(|e| anyhow!("cannot seek: {e}"))?;
        match &mut self.codec {
            Codec::Symphonia(decoder) => decoder.reset(),
            Codec::HeAac(decoder) => decoder.reset(),
            Codec::Opus(decoder) => *decoder = new_opus(self.channels)?,
        }
        // The reader lands on the start of a packet, at or before what was
        // asked for.
        let landed = self.ts_to_frame(seeked.actual_ts);
        self.discard = wanted.saturating_sub(landed) + self.lead;
        self.at_end = false;
        self.position = frame;
        self.chunk.clear();
        Ok(())
    }

    /// The next samples, interleaved, or `None` at the end of the file.
    pub fn next_chunk(&mut self) -> anyhow::Result<Option<&[f32]>> {
        loop {
            if self.position >= self.frames || self.at_end {
                return Ok(None);
            }
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => return Ok(None),
                Err(SymphoniaError::IoError(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(anyhow!("cannot read the file: {e}")),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            self.at_end = is_last(&packet, self.end);

            self.chunk.clear();
            match &mut self.codec {
                Codec::Symphonia(decoder) => match decoder.decode(&packet) {
                    Ok(decoded) => decoded.copy_to_vec_interleaved(&mut self.chunk),
                    // One damaged packet is a gap, not the end.
                    Err(SymphoniaError::DecodeError(_)) => continue,
                    Err(e) => return Err(anyhow!("cannot decode the audio: {e}")),
                },
                Codec::HeAac(decoder) => {
                    let decoded = decoder.decode(&packet.data, &mut self.chunk);
                    if self.at_end {
                        decoder.finish(&mut self.chunk)?;
                    } else if decoded.is_err() {
                        continue;
                    }
                }
                Codec::Opus(decoder) => {
                    self.chunk.resize(OPUS_MAX_FRAMES * self.channels, 0.0);
                    let decoded = match decoder.decode_float(&packet.data, &mut self.chunk, false) {
                        Ok(frames) => frames,
                        Err(_) => continue,
                    };
                    self.chunk.truncate(decoded * self.channels);
                }
            }

            let mut frames = (self.chunk.len() / self.channels) as u64;
            let dropped = self.discard.min(frames);
            self.chunk.drain(..dropped as usize * self.channels);
            self.discard -= dropped;
            frames -= dropped;
            // Never past the stated length: what follows is the encoder's
            // padding.
            let left = self.frames - self.position;
            if frames > left {
                self.chunk.truncate(left as usize * self.channels);
                frames = left;
            }
            if frames == 0 {
                continue;
            }
            self.position += frames;
            return Ok(Some(&self.chunk));
        }
    }

    fn frame_to_ts(&self, frame: u64) -> Timestamp {
        let seconds = frame as f64 / f64::from(self.rate);
        let ticks =
            seconds * f64::from(self.time_base.denom.get()) / f64::from(self.time_base.numer.get());
        Timestamp::new(ticks.round() as i64 + self.start)
    }

    fn ts_to_frame(&self, ts: Timestamp) -> u64 {
        let seconds = (ts.get() - self.start).max(0) as f64 * f64::from(self.time_base.numer.get())
            / f64::from(self.time_base.denom.get());
        (seconds * f64::from(self.rate)).round() as u64
    }
}

/// The frames of an MP3 file that does not state them, from the header of every
/// packet: its time base is one frame. Reads the whole file, and goes back to
/// its start, which is at the timestamp `start`.
fn count_frames(format: &mut dyn FormatReader, start: i64) -> anyhow::Result<u64> {
    let mut frames = 0;
    let mut track_id = 0;
    while let Some(packet) = format
        .next_packet()
        .map_err(|e| anyhow!("cannot read the file: {e}"))?
    {
        frames += packet.dur.get();
        track_id = packet.track_id;
    }
    let ts = Timestamp::new(start);
    format
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts, track_id })
        .map_err(|e| anyhow!("cannot go back to the start of the file: {e}"))?;
    Ok(frames)
}

/// Whether nothing follows `packet` in a track that ends at `end`.
fn is_last(packet: &Packet, end: Option<i64>) -> bool {
    let after = packet.pts.get().saturating_add_unsigned(packet.dur.get());
    end.is_some_and(|end| after >= end)
}

/// The first packets of the track, from the start of the file, which is where
/// the reader is and is left. None is asked for after the one that reaches
/// `end`: see [`EpisodeDecoder::end`].
fn first_packets(
    format: &mut dyn FormatReader,
    track_id: u32,
    end: Option<i64>,
) -> anyhow::Result<Vec<Box<[u8]>>> {
    let mut packets = Vec::new();
    while packets.len() < he_aac::PACKETS_EXAMINED {
        match format.next_packet() {
            Ok(Some(packet)) if packet.track_id == track_id => {
                let last = is_last(&packet, end);
                packets.push(packet.data);
                if last {
                    break;
                }
            }
            Ok(Some(_)) => {}
            // Whatever is wrong with the file is for who plays it to find.
            Ok(None) | Err(_) => break,
        }
    }
    let ts = Timestamp::new(0);
    format
        .seek(SeekMode::Accurate, SeekTo::Timestamp { ts, track_id })
        .map_err(|e| anyhow!("cannot go back to the start of the file: {e}"))?;
    Ok(packets)
}

fn new_he_aac(config: he_aac::Config) -> anyhow::Result<he_aac::Decoder> {
    let decoder = he_aac::Decoder::new(config);
    #[cfg(windows)]
    if let Err(error) = &decoder
        && error.is::<he_aac::MissingMediaFeatures>()
    {
        bail!(Unplayable::MissingMediaFeatures);
    }
    decoder.context("cannot start the HE-AAC decoder")
}

fn new_opus(channels: usize) -> anyhow::Result<opus::Decoder> {
    let layout = if channels == 1 {
        opus::Channels::Mono
    } else {
        opus::Channels::Stereo
    };
    opus::Decoder::new(OPUS_RATE, layout).map_err(|e| anyhow!("cannot start the Opus decoder: {e}"))
}

/// Where the sound starts in an MP4 file's audio track, in the track's own
/// time scale: the `media_time` of its edit list, which is how an encoder's
/// priming frames are marked. `None` for a file with no edit list.
fn mp4_edit_start(path: &Path) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let moov = loop {
        let (kind, size, header) = read_box_header(&mut file)?;
        let body = size.checked_sub(header)?;
        if &kind == b"moov" {
            // The index of a day of audio is a few megabytes.
            if body > 256 << 20 {
                return None;
            }
            let mut moov = vec![0; body as usize];
            file.read_exact(&mut moov).ok()?;
            break moov;
        }
        file.seek(SeekFrom::Current(body as i64)).ok()?;
    };
    child_boxes(&moov)
        .filter(|(kind, _)| kind == b"trak")
        .find(|(_, trak)| {
            find_box(trak, b"mdia")
                .and_then(|mdia| find_box(mdia, b"hdlr"))
                .is_some_and(|hdlr| hdlr.get(8..12) == Some(b"soun".as_slice()))
        })
        .and_then(|(_, trak)| find_box(find_box(trak, b"edts")?, b"elst"))
        .and_then(edit_list_start)
}

/// The first edit of an `elst` box that plays something: an empty edit, one
/// that only waits, has a `media_time` of -1.
fn edit_list_start(elst: &[u8]) -> Option<u64> {
    let version = *elst.first()?;
    let count = u32::from_be_bytes(elst.get(4..8)?.try_into().ok()?) as usize;
    let entries = elst.get(8..)?;
    let size = if version == 1 { 20 } else { 12 };
    entries.chunks_exact(size).take(count).find_map(|entry| {
        let media_time = if version == 1 {
            i64::from_be_bytes(entry[8..16].try_into().ok()?)
        } else {
            i64::from(i32::from_be_bytes(entry[4..8].try_into().ok()?))
        };
        u64::try_from(media_time).ok()
    })
}

/// A box's type, its whole size and the size of its header.
fn read_box_header(file: &mut File) -> Option<([u8; 4], u64, u64)> {
    let mut header = [0; 8];
    file.read_exact(&mut header).ok()?;
    let kind = [header[4], header[5], header[6], header[7]];
    match u32::from_be_bytes([header[0], header[1], header[2], header[3]]) {
        // To the end of the file: nothing this looks for comes after it.
        0 => None,
        1 => {
            let mut large = [0; 8];
            file.read_exact(&mut large).ok()?;
            Some((kind, u64::from_be_bytes(large), 16))
        }
        size => Some((kind, u64::from(size), 8)),
    }
}

/// The boxes directly inside `data`, each with its type and body.
fn child_boxes(mut data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        let size = u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize;
        let kind: [u8; 4] = data.get(4..8)?.try_into().ok()?;
        let body = data.get(8..size)?;
        data = &data[size..];
        Some((kind, body))
    })
}

fn find_box<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    child_boxes(data)
        .find(|(k, _)| k == kind)
        .map(|(_, body)| body)
}

/// The recordings the tests play: three seconds of a tone that steps up each
/// second (300 Hz, 500 Hz, 700 Hz), as AAC, as Opus and as MP3.
#[cfg(test)]
pub(crate) mod testdata {
    use std::path::PathBuf;

    pub const SECONDS: u64 = 3;

    pub fn aac() -> PathBuf {
        file("steps.m4a")
    }

    pub fn opus() -> PathBuf {
        file("steps.ogg")
    }

    pub fn mp3() -> PathBuf {
        file("steps.mp3")
    }

    /// HE-AAC v2 that says so, the right channel at a quarter of the left. By
    /// Apple's encoder, which leaves some silence behind the third second.
    pub fn he_aac() -> PathBuf {
        file("steps-he.m4a")
    }

    /// The same sound, as recorders of radio streams store it: the file says it
    /// is AAC-LC, and its start is not marked.
    pub fn he_aac_unstated() -> PathBuf {
        file("steps-he-implicit.m4a")
    }

    /// AAC-LC at 22050 Hz, which could be HE-AAC, of fewer packets than are
    /// looked at to tell.
    pub fn short_aac() -> PathBuf {
        file("short-low-rate.m4a")
    }

    /// The MP3 without its encoder's header.
    pub fn bare_mp3() -> Vec<u8> {
        let file = std::fs::read(mp3()).unwrap();
        // Everything from the first frame that holds sound: the tag and the
        // frame with the header are what is before it.
        let header = file.windows(4).position(|w| w == b"Info").unwrap();
        let sync = &[0xff, 0xfb];
        let first = header + file[header..].windows(2).position(|w| w == sync).unwrap();
        file[first..].to_vec()
    }

    fn file(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name)
    }

    /// The pitch of the first channel of `samples`, from how often it crosses
    /// zero upwards.
    pub fn pitch(samples: &[f32], channels: usize, rate: u32) -> f64 {
        let first: Vec<f32> = samples.iter().step_by(channels).copied().collect();
        let crossings = first
            .windows(2)
            .filter(|pair| pair[0] < 0.0 && pair[1] >= 0.0)
            .count();
        crossings as f64 * f64::from(rate) / first.len() as f64
    }

    /// How loud `samples` are: their root mean square.
    pub fn level(samples: &[f32]) -> f64 {
        let squares: f64 = samples.iter().map(|s| f64::from(*s).powi(2)).sum();
        (squares / samples.len().max(1) as f64).sqrt()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::testdata::{
        SECONDS, aac, bare_mp3, he_aac, he_aac_unstated, level, mp3, opus, pitch, short_aac,
    };
    use super::*;

    /// Decode `frames` frames from where the decoder is.
    fn decode(decoder: &mut EpisodeDecoder, frames: u64) -> Vec<f32> {
        let wanted = (frames as usize).saturating_mul(decoder.channels());
        let mut samples = Vec::new();
        while samples.len() < wanted {
            match decoder.next_chunk().unwrap() {
                Some(chunk) => samples.extend_from_slice(chunk),
                None => break,
            }
        }
        samples.truncate(wanted);
        samples
    }

    fn decode_all(path: &Path) -> (EpisodeDecoder, Vec<f32>) {
        let mut decoder = EpisodeDecoder::open(path).unwrap();
        let samples = decode(&mut decoder, u64::MAX);
        (decoder, samples)
    }

    #[test]
    fn a_file_decodes_to_exactly_what_was_encoded() {
        for path in [aac(), opus(), mp3()] {
            let (decoder, samples) = decode_all(&path);
            let (rate, channels) = (decoder.rate(), decoder.channels());

            // Neither the encoder's lead-in nor its padding is heard.
            assert_eq!(decoder.frames(), SECONDS * u64::from(rate), "{path:?}");
            assert_eq!(samples.len(), decoder.frames() as usize * channels);

            // Each second has its own tone, from its first tenth to its last.
            let second = rate as usize * channels;
            for (index, expected) in [300.0, 500.0, 700.0].into_iter().enumerate() {
                let heard =
                    &samples[index * second + second / 10..(index + 1) * second - second / 10];
                let pitch = pitch(heard, channels, rate);
                assert!((pitch - expected).abs() < 5.0, "{path:?}: {pitch} Hz");
                assert!(level(heard) > 0.2, "{path:?}: too quiet");
            }
        }
    }

    #[test]
    fn he_aac_has_its_whole_sound_whether_the_file_says_it_is_or_not() {
        // Packets of 2048 frames, the start as Apple's encoder has it.
        let lead_in = 2 * 2112;
        for (path, unmarked) in [(he_aac(), 0), (he_aac_unstated(), lead_in)] {
            let (decoder, samples) = decode_all(&path);
            assert_eq!((decoder.rate(), decoder.channels()), (44_100, 2));
            let frames = 68 * 2048 - he_aac::DELAY as usize - lead_in + unmarked;
            assert_eq!(decoder.frames(), frames as u64, "{path:?}");
            assert_eq!(samples.len(), frames * 2, "{path:?}");
            let samples = &samples[unmarked * 2..];

            let second = 44_100 * 2;
            for (index, expected) in [300.0, 500.0, 700.0].into_iter().enumerate() {
                let heard =
                    &samples[index * second + second / 50..(index + 1) * second - second / 50];
                let pitch = pitch(heard, 2, 44_100);
                assert!((pitch - expected).abs() < 5.0, "{path:?}: {pitch} Hz");
                let side =
                    |from| -> Vec<f32> { heard.iter().skip(from).step_by(2).copied().collect() };
                let (left, right) = (level(&side(0)), level(&side(1)));
                assert!(left > 0.2, "{path:?}: too quiet, {left}");
                let balance = left / right;
                assert!((3.0..5.5).contains(&balance), "{path:?}: {balance}");
            }
        }
    }

    #[test]
    fn a_short_file_that_could_be_he_aac_plays_whole() {
        let (decoder, samples) = decode_all(&short_aac());
        assert_eq!((decoder.rate(), decoder.channels()), (22_050, 1));
        assert_eq!(samples.len() as u64, decoder.frames());
        assert!(level(&samples) > 0.1);
    }

    #[test]
    fn a_seek_lands_on_the_frame_asked_for() {
        for path in [aac(), he_aac(), he_aac_unstated(), opus(), mp3()] {
            let (mut decoder, straight) = decode_all(&path);
            let (rate, channels) = (u64::from(decoder.rate()), decoder.channels());

            // Backwards and forwards, into each second and onto frame zero.
            for millis in [1500, 2250, 400, 0, 2800] {
                let frame = millis * rate / 1000;
                decoder.seek(frame).unwrap();
                assert_eq!(decoder.position(), frame);

                // What playing up to there gives, and not a frame earlier or
                // later. A decoder that starts in the middle takes a moment to
                // sound the same (Opus more than AAC), so the two are lined
                // up over all of it and compared closely over its later half.
                let heard = decode(&mut decoder, rate / 5);
                assert_eq!(
                    heard.len(),
                    (rate / 5).min(decoder.frames() - frame) as usize * channels,
                    "{path:?} at {millis} ms"
                );
                let off_by = |lag: i64, skip: usize| {
                    let from = (frame as i64 + lag) * channels as i64;
                    let difference: Vec<f32> = heard
                        .iter()
                        .enumerate()
                        .skip(skip)
                        .filter_map(|(i, sample)| {
                            let other = straight.get(usize::try_from(from + i as i64).ok()?)?;
                            Some(sample - other)
                        })
                        .collect();
                    level(&difference)
                };
                let best = (-6..=6)
                    .min_by(|a, b| off_by(*a, 0).total_cmp(&off_by(*b, 0)))
                    .unwrap();
                assert_eq!(best, 0, "{path:?} at {millis} ms");
                let later = off_by(0, heard.len() / 2);
                assert!(
                    later < 0.05 * level(&heard).max(0.05),
                    "{path:?} at {millis} ms: off by {later}"
                );
            }
        }
    }

    #[test]
    fn a_seek_near_the_end_plays_what_is_left_and_no_more() {
        for path in [aac(), he_aac(), he_aac_unstated(), opus(), mp3()] {
            let mut decoder = EpisodeDecoder::open(&path).unwrap();
            let channels = decoder.channels();
            let left = 48;

            decoder.seek(decoder.frames() - left).unwrap();
            assert_eq!(
                decode(&mut decoder, u64::MAX).len(),
                left as usize * channels
            );

            decoder.seek(decoder.frames()).unwrap();
            assert!(decoder.next_chunk().unwrap().is_none());
        }
    }

    #[test]
    fn a_file_plays_again_after_its_end() {
        // Packets close to the end are damaged, so that the file ends before
        // its stated length is reached.
        let mut file = std::fs::read(he_aac()).unwrap();
        let sound = file.windows(4).position(|w| w == b"mdat").unwrap() + 4;
        let end = file[sound..]
            .windows(4)
            .position(|w| w == b"moov")
            .map_or(file.len(), |at| sound + at - 4);
        file[end - 700..end - 200].fill(0xff);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("damaged.m4a");
        std::fs::write(&path, file).unwrap();

        let mut decoder = EpisodeDecoder::open(&path).unwrap();
        let whole = decoder.frames() as usize * decoder.channels();
        assert!(decode(&mut decoder, u64::MAX).len() < whole);
        assert!(decoder.next_chunk().unwrap().is_none());
        decoder.seek(0).unwrap();
        assert!(level(&decode(&mut decoder, 44_100)) > 0.1);
    }

    #[test]
    fn an_mp3_without_its_encoders_header_is_measured_by_its_frames() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bare.mp3");
        std::fs::write(&path, bare_mp3()).unwrap();

        let (mut decoder, samples) = decode_all(&path);
        assert_eq!(decoder.frames() % 1152, 0);
        // What the encoder put around the sound is heard, but no more.
        let extra = decoder.frames() - SECONDS * u64::from(decoder.rate());
        assert!(extra < 4 * 1152, "{extra} frames too long");
        assert_eq!(samples.len(), decoder.frames() as usize);

        decoder.seek(decoder.frames() - 100).unwrap();
        assert_eq!(decode(&mut decoder, u64::MAX).len(), 100);
    }

    #[test]
    fn an_mp3_of_varying_bit_rate_without_a_header_has_its_real_length() {
        // A second of silence at 256 kbit/s, then the tones at a fifth of
        // that: judged by its start, the file is over long before it is.
        let mut silent_frame = vec![0xff, 0xfb, 0xd4, 0xc4];
        silent_frame.resize(768, 0);
        let silent_frames = 42;
        let mut file = silent_frame.repeat(silent_frames);
        let tones = bare_mp3();
        file.extend(&tones);
        let dir = tempfile::tempdir().unwrap();
        let (path, tones_path) = (dir.path().join("vbr.mp3"), dir.path().join("tones.mp3"));
        std::fs::write(&path, file).unwrap();
        std::fs::write(&tones_path, tones).unwrap();

        let (mut decoder, samples) = decode_all(&path);
        let silence = silent_frames as u64 * 1152;
        let tones = EpisodeDecoder::open(&tones_path).unwrap().frames();
        assert_eq!(decoder.frames(), silence + tones);
        assert_eq!(samples.len(), decoder.frames() as usize);

        // Into the last tone.
        let rate = decoder.rate();
        decoder.seek(silence + u64::from(rate) * 23 / 10).unwrap();
        let heard = decode(&mut decoder, u64::from(rate) / 2);
        assert!((pitch(&heard, 1, rate) - 700.0).abs() < 5.0);
    }

    #[test]
    fn an_mp3_too_large_to_measure_opens_only_with_its_length_stated() {
        let dir = tempfile::tempdir().unwrap();
        let open = |name: &str, contents: &[u8], bytes: u64| {
            let path = dir.path().join(name);
            std::fs::write(&path, contents).unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            file.set_len(bytes).unwrap();
            EpisodeDecoder::open(&path).map(|decoder| decoder.frames())
        };

        let error = open("bare.mp3", &bare_mp3(), MAX_MEASURED_BYTES + 1).unwrap_err();
        assert!(
            matches!(error.downcast_ref(), Some(Unplayable::TooLargeToMeasure)),
            "{error}"
        );
        let stated = std::fs::read(mp3()).unwrap();
        let frames = open("stated.mp3", &stated, MAX_MEASURED_BYTES + 1).unwrap();
        assert_eq!(frames, SECONDS * 48_000);
    }

    #[test]
    fn an_mp3_with_a_large_cover_opens() {
        let file = std::fs::read(mp3()).unwrap();
        // An ID3v2.4 tag of one 4 MB picture, its sizes 7 bits to a byte.
        let size = |n: usize| [n >> 21, n >> 14, n >> 7, n].map(|b| (b & 0x7f) as u8);
        let mut picture = b"\0image/jpeg\0\x03\0".to_vec();
        picture.resize(4 << 20, 0xff);
        let mut tagged = b"ID3\x04\0\0".to_vec();
        tagged.extend(size(picture.len() + 10));
        tagged.extend(b"APIC");
        tagged.extend(size(picture.len()));
        tagged.extend([0, 0]);
        tagged.extend(picture);
        tagged.extend(file);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cover.mp3");
        std::fs::write(&path, tagged).unwrap();

        let (decoder, samples) = decode_all(&path);
        assert_eq!(decoder.frames(), SECONDS * u64::from(decoder.rate()));
        assert_eq!(samples.len(), decoder.frames() as usize);
    }

    #[test]
    fn what_is_not_audio_does_not_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.m4a");
        std::fs::write(&path, b"not audio at all").unwrap();

        assert!(EpisodeDecoder::open(&path).is_err());
        assert!(EpisodeDecoder::open(&dir.path().join("missing.ogg")).is_err());
    }
}
