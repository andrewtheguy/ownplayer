//! HE-AAC by the AudioToolbox of macOS.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use anyhow::bail;
use objc2_audio_toolbox::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterNew, AudioConverterRef,
    AudioConverterReset, AudioConverterSetProperty, kAudioConverterDecompressionMagicCookie,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioStreamPacketDescription,
    kAudioFormatLinearPCM, kAudioFormatMPEG4AAC_HE, kAudioFormatMPEG4AAC_HE_V2,
    kLinearPCMFormatFlagIsFloat, kLinearPCMFormatFlagIsPacked,
};

use super::{CHANNELS, Config, FRAMES};

/// What [`give_packet`] answers when its packet is taken: there is no more of
/// it now, which is not the end.
const NO_PACKET: i32 = i32::from_be_bytes(*b"none");

pub struct Decoder {
    converter: AudioConverterRef,
}

// SAFETY: the converter is this decoder's alone, and it does not mind which
// thread uses it.
unsafe impl Send for Decoder {}

/// The packet the converter is to take, once.
struct Input<'a> {
    packet: Option<&'a [u8]>,
    description: AudioStreamPacketDescription,
}

impl Decoder {
    /// The frames of [`super::DELAY`] that it gives: it cuts them itself, at the
    /// start and after a reset.
    pub const LEAD: u64 = 0;

    pub fn new(config: Config) -> anyhow::Result<Self> {
        // As the configuration says it.
        let format = if config.core_channels == 1 {
            kAudioFormatMPEG4AAC_HE_V2
        } else {
            kAudioFormatMPEG4AAC_HE
        };
        let coded = AudioStreamBasicDescription {
            mSampleRate: f64::from(config.rate()),
            mFormatID: format,
            mFormatFlags: 0,
            mBytesPerPacket: 0,
            mFramesPerPacket: FRAMES as u32,
            mBytesPerFrame: 0,
            mChannelsPerFrame: CHANNELS as u32,
            mBitsPerChannel: 0,
            mReserved: 0,
        };
        let frame = (CHANNELS * size_of::<f32>()) as u32;
        let decoded = AudioStreamBasicDescription {
            mSampleRate: f64::from(config.rate()),
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kLinearPCMFormatFlagIsFloat | kLinearPCMFormatFlagIsPacked,
            mBytesPerPacket: frame,
            mFramesPerPacket: 1,
            mBytesPerFrame: frame,
            mChannelsPerFrame: CHANNELS as u32,
            mBitsPerChannel: u32::BITS,
            mReserved: 0,
        };
        let mut converter: AudioConverterRef = ptr::null_mut();
        // SAFETY: all three point to values that outlive the call.
        let status = unsafe {
            AudioConverterNew(
                NonNull::from(&coded),
                NonNull::from(&decoded),
                NonNull::from(&mut converter),
            )
        };
        if status != 0 {
            bail!("AudioToolbox has no HE-AAC decoder: {status}");
        }
        let decoder = Self { converter };
        let cookie = elementary_stream_descriptor(&config.to_specific_config());
        // SAFETY: the converter is valid, and the property is read from the
        // cookie, of the size given, during the call.
        let status = unsafe {
            AudioConverterSetProperty(
                decoder.converter,
                kAudioConverterDecompressionMagicCookie,
                cookie.len() as u32,
                NonNull::from(cookie.as_slice()).cast(),
            )
        };
        if status != 0 {
            bail!("AudioToolbox does not take the file's configuration: {status}");
        }
        Ok(decoder)
    }

    /// Forget what was decoded before a jump.
    pub fn reset(&mut self) {
        // SAFETY: the converter is valid. It fails only for one that is not.
        unsafe { AudioConverterReset(self.converter) };
    }

    /// Add what `packet` sounds like to `samples`. An error is of this packet
    /// alone.
    pub fn decode(&mut self, packet: &[u8], samples: &mut Vec<f32>) -> anyhow::Result<()> {
        let mut input = Input {
            packet: Some(packet),
            description: AudioStreamPacketDescription {
                mStartOffset: 0,
                mVariableFramesInPacket: 0,
                mDataByteSize: packet.len() as u32,
            },
        };
        loop {
            let start = samples.len();
            samples.resize(start + FRAMES * CHANNELS, 0.0);
            let output = &mut samples[start..];
            let mut frames = FRAMES as u32;
            let mut buffers = AudioBufferList {
                mNumberBuffers: 1,
                mBuffers: [AudioBuffer {
                    mNumberChannels: CHANNELS as u32,
                    mDataByteSize: size_of_val(output) as u32,
                    mData: output.as_mut_ptr().cast(),
                }],
            };
            // SAFETY: the converter calls `give_packet` during this call only,
            // with the `input` it is given here, and writes no more than the
            // buffer's size.
            let status = unsafe {
                AudioConverterFillComplexBuffer(
                    self.converter,
                    Some(give_packet),
                    ptr::from_mut(&mut input).cast(),
                    NonNull::from(&mut frames),
                    NonNull::from(&mut buffers),
                    ptr::null_mut(),
                )
            };
            samples.truncate(start + frames as usize * CHANNELS);
            match status {
                0 if frames > 0 => {}
                0 | NO_PACKET => return Ok(()),
                _ => bail!("a damaged packet: {status}"),
            }
        }
    }

    /// Add what is left after the last packet to `samples`: nothing, each packet
    /// gives all of its own.
    pub fn finish(&mut self, _samples: &mut Vec<f32>) -> anyhow::Result<()> {
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: the converter is valid, and not used after this.
        unsafe { AudioConverterDispose(self.converter) };
    }
}

/// Gives the converter the packet of the [`Input`] at `user_data`.
unsafe extern "C-unwind" fn give_packet(
    _converter: AudioConverterRef,
    packets: NonNull<u32>,
    buffers: NonNull<AudioBufferList>,
    descriptions: *mut *mut AudioStreamPacketDescription,
    user_data: *mut c_void,
) -> i32 {
    // SAFETY: `Decoder::decode` passes an `Input` that outlives the call, and
    // the rest are the converter's, valid during this one.
    unsafe {
        let input = &mut *user_data.cast::<Input>();
        let Some(packet) = input.packet.take() else {
            packets.write(0);
            return NO_PACKET;
        };
        packets.write(1);
        let buffer = &mut (*buffers.as_ptr()).mBuffers[0];
        buffer.mDataByteSize = packet.len() as u32;
        // It only reads from there.
        buffer.mData = packet.as_ptr().cast_mut().cast();
        if !descriptions.is_null() {
            descriptions.write(&mut input.description);
        }
    }
    0
}

/// The configuration as an MP4 file's `esds` box has it, which is how the
/// converter wants it (ISO/IEC 14496-1, section 7.2.6).
fn elementary_stream_descriptor(specific_config: &[u8]) -> Vec<u8> {
    let descriptor = |tag: u8, body: &[u8]| {
        let mut bytes = vec![tag, body.len() as u8];
        bytes.extend(body);
        bytes
    };
    // MPEG-4 audio, an audio stream, and no word on buffer and bit rates.
    let mut decoder_config = vec![0x40, 0x15];
    decoder_config.extend([0; 11]);
    decoder_config.extend(descriptor(5, specific_config));
    // No number, no flags.
    let mut stream = vec![0; 3];
    stream.extend(descriptor(4, &decoder_config));
    stream.extend(descriptor(6, &[2]));
    descriptor(3, &stream)
}
