//! HE-AAC by the Media Foundation of Windows.
//!
//! The "N" editions of Windows come without it, and a program linked to a
//! library that is not there does not start. So `mfplat.dll` is loaded by name.

use std::ffi::c_void;
use std::mem::{ManuallyDrop, transmute};
use std::sync::OnceLock;

use anyhow::{Context, bail};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSAACDecMFT, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_VERSION, MFAudioFormat_AAC,
    MFAudioFormat_Float, MFMediaType_Audio, MFSTARTUP_LITE, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_OUTPUT_DATA_BUFFER,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{HRESULT, Interface, PCSTR, s, w};

use super::{CHANNELS, Config, FRAMES};

/// This Windows has no Media Foundation.
#[derive(Debug, thiserror::Error)]
#[error("Media Foundation is not installed")]
pub struct MissingMediaFeatures;

pub struct Decoder {
    platform: Platform,
    transform: IMFTransform,
    rate: u32,
    /// The channels it gives: one for sound that is mono, on some versions.
    channels: usize,
    output: IMFSample,
}

// SAFETY: the transform is used by one thread at a time, and any of the
// multithreaded apartment may use it, which every thread of the app that has
// not chosen another is in (see `Platform::start`).
unsafe impl Send for Decoder {}

impl Decoder {
    /// The frames of [`super::DELAY`] that it gives: all.
    pub const LEAD: u64 = super::DELAY;

    pub fn new(config: Config) -> anyhow::Result<Self> {
        let platform = Platform::get()?;
        // SAFETY: these are calls to COM objects made here, with what each asks
        // for.
        unsafe {
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSAACDecMFT, None, CLSCTX_INPROC_SERVER)
                    .map_err(|_| MissingMediaFeatures)?;
            transform
                .SetInputType(0, &coded_type(platform, config)?, 0)
                .context("Media Foundation does not take the file's configuration")?;
            let channels = set_output_type(&transform, config.rate())?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            let size = transform.GetOutputStreamInfo(0)?.cbSize;
            let whole = (FRAMES * CHANNELS * size_of::<f32>()) as u32;
            let output = platform.sample()?;
            output.AddBuffer(&platform.buffer(size.max(whole))?)?;
            Ok(Self {
                platform,
                transform,
                rate: config.rate(),
                channels,
                output,
            })
        }
    }

    /// Forget what was decoded before a jump.
    pub fn reset(&mut self) {
        // SAFETY: a message with nothing to it.
        let flushed = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        if let Err(error) = flushed {
            log::warn!("Media Foundation: {error}");
        }
    }

    /// Add what `packet` sounds like to `samples`: in fact what the one before it
    /// does, which it gives only then. An error is of this packet alone.
    pub fn decode(&mut self, packet: &[u8], samples: &mut Vec<f32>) -> anyhow::Result<()> {
        let size = u32::try_from(packet.len()).context("a packet too large")?;
        // SAFETY: the buffer is locked for as long as it is written to, and is
        // of the packet's size.
        let input = unsafe {
            let buffer = self.platform.buffer(size)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(packet.as_ptr(), data, packet.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(size)?;
            let input = self.platform.sample()?;
            input.AddBuffer(&buffer)?;
            input
        };
        // SAFETY: the sample is a whole one.
        match unsafe { self.transform.ProcessInput(0, &input, 0) } {
            // It is given nothing before all it had is taken, but for an error.
            Err(error) if error.code() == MF_E_NOTACCEPTING => self.reset(),
            result => result?,
        }
        while self.take_output(samples)? {}
        Ok(())
    }

    /// Add what is left after the last packet to `samples`.
    pub fn finish(&mut self, samples: &mut Vec<f32>) -> anyhow::Result<()> {
        // SAFETY: a message with nothing to it.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?
        };
        while self.take_output(samples)? {}
        Ok(())
    }

    /// Add the next sound the transform has to `samples`. False when it wants
    /// another packet first.
    fn take_output(&mut self, samples: &mut Vec<f32>) -> anyhow::Result<bool> {
        // SAFETY: the sample is this decoder's own and used by nothing else, and
        // what the call leaves in `output` is let go of here.
        unsafe {
            self.output.GetBufferByIndex(0)?.SetCurrentLength(0)?;
            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(Some(self.output.clone())),
                ..Default::default()
            }];
            let result = self.transform.ProcessOutput(0, &mut output, &mut 0);
            let [output] = output;
            drop(ManuallyDrop::into_inner(output.pSample));
            drop(ManuallyDrop::into_inner(output.pEvents));
            match result {
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                // It has found out what the packets hold.
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.channels = set_output_type(&self.transform, self.rate)?;
                    return Ok(true);
                }
                result => result?,
            }
            let buffer = self.output.GetBufferByIndex(0)?;
            let (mut data, mut size) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut data, None, Some(&mut size))?;
            let count = size as usize / size_of::<f32>();
            let decoded = std::slice::from_raw_parts(data.cast::<f32>(), count);
            if self.channels == 1 {
                samples.extend(decoded.iter().flat_map(|sample| [*sample; CHANNELS]));
            } else {
                samples.extend(decoded);
            }
            buffer.Unlock()?;
        }
        Ok(true)
    }
}

/// What the transform is told of the packets.
fn coded_type(platform: Platform, config: Config) -> anyhow::Result<IMFMediaType> {
    // The rest of a HEAACWAVEINFO, behind its WAVEFORMATEX: raw packets, a
    // profile not stated, and an AudioSpecificConfig.
    let mut user_data = vec![0; 12];
    user_data[2] = 0xfe;
    user_data.extend(config.to_specific_config());
    let coded = platform.media_type()?;
    // SAFETY: calls to a COM object made here.
    unsafe {
        coded.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        coded.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        coded.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, config.core_rate)?;
        coded.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, config.core_channels)?;
        coded.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        coded.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        coded.SetBlob(&MF_MT_USER_DATA, &user_data)?;
    }
    Ok(coded)
}

/// Have the transform give floats at `rate`, in stereo if it can. Returns the
/// channels it will give.
fn set_output_type(transform: &IMFTransform, rate: u32) -> anyhow::Result<usize> {
    let mut best: Option<(u32, IMFMediaType)> = None;
    // SAFETY: calls to COM objects, with values that outlive them.
    unsafe {
        for index in 0.. {
            let Ok(offered) = transform.GetOutputAvailableType(0, index) else {
                break;
            };
            let channels = offered.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?;
            if offered.GetGUID(&MF_MT_SUBTYPE)? == MFAudioFormat_Float
                && offered.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)? == rate
                && (1..=CHANNELS as u32).contains(&channels)
                && best.as_ref().is_none_or(|(most, _)| channels > *most)
            {
                best = Some((channels, offered));
            }
        }
        let Some((channels, chosen)) = best else {
            bail!("Media Foundation gives no sound of the kind wanted");
        };
        transform.SetOutputType(0, &chosen, 0)?;
        Ok(channels as usize)
    }
}

/// A function of a library, before it is known which.
type Function = unsafe extern "system" fn() -> isize;
type Create = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type CreateBuffer = unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;
type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;

/// The functions of `mfplat.dll`.
#[derive(Clone, Copy)]
struct Platform {
    create_media_type: Create,
    create_sample: Create,
    create_memory_buffer: CreateBuffer,
}

impl Platform {
    /// Media Foundation, started once and never shut down.
    fn get() -> Result<Self, MissingMediaFeatures> {
        static PLATFORM: OnceLock<Option<Platform>> = OnceLock::new();
        PLATFORM
            .get_or_init(|| match Self::start() {
                Ok(platform) => Some(platform),
                Err(error) => {
                    log::warn!("Media Foundation: {error}");
                    None
                }
            })
            .ok_or(MissingMediaFeatures)
    }

    fn start() -> windows::core::Result<Self> {
        // SAFETY: the library stays loaded, and its functions have the types
        // given here.
        unsafe {
            // The decoder is made on one thread and used on another: there is a
            // multithreaded apartment from here on, and both are in it.
            CoIncrementMTAUsage()?;
            let library = LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
            let find = |name: PCSTR| {
                GetProcAddress(library, name).ok_or_else(windows::core::Error::from_thread)
            };
            let startup = transmute::<Function, Startup>(find(s!("MFStartup"))?);
            let platform = Self {
                create_media_type: transmute::<Function, Create>(find(s!("MFCreateMediaType"))?),
                create_sample: transmute::<Function, Create>(find(s!("MFCreateSample"))?),
                create_memory_buffer: transmute::<Function, CreateBuffer>(find(s!(
                    "MFCreateMemoryBuffer"
                ))?),
            };
            startup(MF_VERSION, MFSTARTUP_LITE).ok()?;
            Ok(platform)
        }
    }

    fn media_type(self) -> windows::core::Result<IMFMediaType> {
        // SAFETY: it gives an object of this type.
        unsafe { create(|object| (self.create_media_type)(object)) }
    }

    fn sample(self) -> windows::core::Result<IMFSample> {
        // SAFETY: it gives an object of this type.
        unsafe { create(|object| (self.create_sample)(object)) }
    }

    fn buffer(self, size: u32) -> windows::core::Result<IMFMediaBuffer> {
        // SAFETY: it gives an object of this type.
        unsafe { create(|object| (self.create_memory_buffer)(size, object)) }
    }
}

/// # Safety
///
/// `make` gives a COM object of type `T`, or an error.
unsafe fn create<T: Interface>(
    make: impl FnOnce(*mut *mut c_void) -> HRESULT,
) -> windows::core::Result<T> {
    let mut object = std::ptr::null_mut();
    make(&mut object).ok()?;
    // SAFETY: it is one, by the function's contract, and it is ours.
    Ok(unsafe { T::from_raw(object) })
}
