//! HE-AAC: AAC-LC at half the rate, with what the rest of the sound is rebuilt
//! from (SBR) beside it, and in v2 (PS) one channel that two are made of.
//!
//! symphonia decodes the AAC-LC in it and nothing else, so these packets go to
//! the decoder the system has: FFmpeg's on Linux, AudioToolbox on macOS and
//! Media Foundation on Windows. Each gives [`CHANNELS`] channels of interleaved
//! `f32` at [`Config::rate`].

#[cfg(target_os = "macos")]
#[path = "he_aac/audio_toolbox.rs"]
mod system;
#[cfg(all(unix, not(target_os = "macos")))]
#[path = "he_aac/ffmpeg.rs"]
mod system;
#[cfg(windows)]
#[path = "he_aac/media_foundation.rs"]
mod system;

pub use system::Decoder;
#[cfg(windows)]
pub use system::MissingMediaFeatures;

/// What every decoder gives: v2 is stereo made of one channel, and what is
/// mono is given twice.
pub const CHANNELS: usize = 2;
/// The frames of a packet of AAC-LC.
const CORE_FRAMES: usize = 1024;
/// The frames of a packet, as a decoder gives them.
pub const FRAMES: usize = 2 * CORE_FRAMES;

/// SBR is this much behind the AAC-LC it is made from, which the start that an
/// encoder marks in a file does not count. At the start and after a jump, this
/// many frames come before those of the packet a decoder is given, unless it
/// cuts them itself (see `Decoder::LEAD`), and as many are missing at the end.
pub const DELAY: u64 = 962;

/// How many packets are looked at to tell a file that does not say it is
/// HE-AAC, and how many of them must be.
pub const PACKETS_EXAMINED: usize = 16;
const PACKETS_NEEDED: usize = 12;

/// The rates of MPEG-4 audio, by their index in a file.
const RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];
/// The fastest AAC-LC that SBR is looked for in: it doubles the rate.
const MAX_CORE_RATE: u32 = 24_000;

const OBJECT_LC: u32 = 2;
const OBJECT_SBR: u32 = 5;
const OBJECT_PS: u32 = 29;

/// The AAC-LC inside an HE-AAC file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    core_rate: u32,
    core_channels: u32,
}

/// What a file's `AudioSpecificConfig` says of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stated {
    /// It is HE-AAC.
    HeAac(Config),
    /// AAC-LC, which may still be HE-AAC: a decoder that knows no more plays
    /// that part, and one that does finds the rest in the packets
    /// ([`is_in`]).
    Perhaps(Config),
    /// Not HE-AAC.
    Other,
}

impl Config {
    /// The rate of the sound.
    pub fn rate(self) -> u32 {
        2 * self.core_rate
    }

    /// The `AudioSpecificConfig` that says it is HE-AAC, whatever the file's
    /// own says. One channel is said to be v2, which it nearly always is and
    /// AudioToolbox has to be told: where the packets have no PS in them, the
    /// channel is given twice.
    fn to_specific_config(self) -> [u8; 4] {
        let index = |rate| RATES.iter().position(|r| *r == rate).expect("a known rate") as u32;
        let object = if self.core_channels == 1 {
            OBJECT_PS
        } else {
            OBJECT_SBR
        };
        let fields = [
            (object, 5),
            (index(self.core_rate), 4),
            (self.core_channels, 4),
            (index(self.rate()), 4),
            (OBJECT_LC, 5),
            // Frames of 1024, no core coder, no extension.
            (0, 3),
        ];
        let mut bits = 0u32;
        let mut used = 0;
        for (value, width) in fields {
            bits = (bits << width) | value;
            used += width;
        }
        (bits << (u32::BITS - used)).to_be_bytes()
    }
}

/// Read a file's `AudioSpecificConfig` (ISO/IEC 14496-3, section 1.6).
pub fn stated(specific_config: &[u8]) -> Stated {
    read_specific_config(specific_config).unwrap_or(Stated::Other)
}

fn read_specific_config(data: &[u8]) -> Option<Stated> {
    let mut bits = Bits { data, at: 0 };
    let rate = |bits: &mut Bits| Some(*RATES.get(bits.take(4)? as usize)?);
    let mut object = bits.take(5)?;
    let core_rate = rate(&mut bits)?;
    let core_channels = bits.take(4)?;
    let config = Config {
        core_rate,
        core_channels,
    };
    let extended = object == OBJECT_SBR || object == OBJECT_PS;
    if extended {
        // The rate of the sound: the same one again is SBR that adds nothing
        // above the core, which no encoder is known to make.
        if rate(&mut bits)? != config.rate() {
            return None;
        }
        object = bits.take(5)?;
    }
    let short_frames = bits.take(1)? == 1;
    if object != OBJECT_LC || short_frames || !(1..=2).contains(&core_channels) {
        return None;
    }
    Some(if extended {
        Stated::HeAac(config)
    } else if core_rate <= MAX_CORE_RATE && RATES.contains(&config.rate()) {
        Stated::Perhaps(config)
    } else {
        Stated::Other
    })
}

/// Whether these packets, the first of a file, are HE-AAC.
pub fn is_in(packets: &[impl AsRef<[u8]>]) -> bool {
    let found = packets
        .iter()
        .filter(|packet| ends_in_sbr(packet.as_ref()))
        .count();
    found * PACKETS_EXAMINED >= packets.len().max(1) * PACKETS_NEEDED
}

/// Whether the packet seems to end in SBR data. That is in a fill element
/// behind the sound, and where the sound ends is known only by decoding it. So
/// a fill element is looked for at every bit that leads exactly to the packet's
/// end. By chance one is there in about one packet of ten, so one packet tells
/// nothing and many do.
fn ends_in_sbr(packet: &[u8]) -> bool {
    (0..packet.len() * 8).any(|at| {
        let mut bits = Bits { data: packet, at };
        fill_element(&mut bits) == Some(true) && leads_to_end(bits)
    })
}

const ELEMENT_FILL: u32 = 6;
const ELEMENT_END: u32 = 7;

/// Skip a fill element: whether it holds SBR data, or `None` where there is no
/// fill element.
fn fill_element(bits: &mut Bits) -> Option<bool> {
    if bits.take(3)? != ELEMENT_FILL {
        return None;
    }
    let mut bytes = bits.take(4)? as usize;
    if bytes == 15 {
        bytes += bits.take(8)? as usize;
        bytes = bytes.checked_sub(1)?;
    }
    let start = bits.at;
    // EXT_SBR_DATA, and the same with a checksum.
    let sbr = bytes > 0 && matches!(bits.take(4)?, 0xd | 0xe);
    bits.at = start + 8 * bytes;
    Some(sbr)
}

/// Whether there is nothing but fill elements up to the end of the packet.
fn leads_to_end(mut bits: Bits) -> bool {
    loop {
        let mut end = bits;
        if end.take(3) == Some(ELEMENT_END) {
            let left = bits.data.len() * 8 - end.at;
            // Zeros up to a whole byte.
            return left < 8 && end.take(left as u32) == Some(0);
        }
        if fill_element(&mut bits).is_none() {
            return false;
        }
    }
}

/// Reads numbers of any width, the first bit first.
#[derive(Clone, Copy)]
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn take(&mut self, width: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..width {
            let byte = self.data.get(self.at / 8)?;
            value = (value << 1) | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RADIO: Config = Config {
        core_rate: 22_050,
        core_channels: 1,
    };

    #[test]
    fn a_file_that_says_it_is_he_aac_is_read_as_such() {
        // v1 and v2, at 22050 Hz with one channel.
        assert_eq!(stated(&[0x2b, 0x8a, 0x08, 0x00]), Stated::HeAac(RADIO));
        assert_eq!(stated(&[0xeb, 0x8a, 0x08, 0x00]), Stated::HeAac(RADIO));

        assert_eq!(RADIO.to_specific_config(), [0xeb, 0x8a, 0x08, 0x00]);
        let stereo = Config {
            core_rate: 24_000,
            core_channels: 2,
        };
        assert_eq!(stated(&stereo.to_specific_config()), Stated::HeAac(stereo));
    }

    #[test]
    fn aac_lc_at_a_low_rate_may_be_he_aac_and_at_a_high_one_is_not() {
        // 22050 Hz mono: alone, and with Apple's extension behind it.
        assert_eq!(stated(&[0x13, 0x88]), Stated::Perhaps(RADIO));
        let extended = [0x13, 0x88, 0x56, 0xe5, 0xa5, 0x48, 0x80];
        assert_eq!(stated(&extended), Stated::Perhaps(RADIO));
        // 7350 Hz, twice which is no rate of MPEG-4 audio.
        assert_eq!(stated(&[0x16, 0x08]), Stated::Other);
        // 44100 Hz stereo, and nothing at all.
        assert_eq!(stated(&[0x12, 0x10]), Stated::Other);
        assert_eq!(stated(&[]), Stated::Other);
    }

    #[test]
    fn sbr_is_found_behind_the_sound_of_a_packet() {
        // 101 of some sound, then a fill element of two bytes with SBR data,
        // the end, and zeros: 101 110 0010 1101 xxxxxxxxxxxx 111 00000.
        let bits = "1011100010110101010101010111100000";
        let packet: Vec<u8> = bits.as_bytes()[..bits.len() / 8 * 8]
            .chunks(8)
            .map(|byte| byte.iter().fold(0, |value, bit| value << 1 | (bit - b'0')))
            .collect();
        assert!(ends_in_sbr(&packet));
        // With sound where the SBR data was.
        assert!(!ends_in_sbr(&[0b1010_0110; 4]));

        assert!(is_in(&vec![packet.clone(); PACKETS_EXAMINED]));
        let mut mixed = vec![vec![0b1010_0110; 4]; PACKETS_EXAMINED];
        mixed[3] = packet;
        assert!(!is_in(&mixed));
        assert!(!is_in(&[] as &[Vec<u8>]));
    }
}
