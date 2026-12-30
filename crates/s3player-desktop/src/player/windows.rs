//! Feed the Windows AudioGraph. Leaving PrimaryRenderDevice unset lets
//! Windows route playback when the user's default output changes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rodio::mixer::MixerSource;
use windows::Foundation::TypedEventHandler;
use windows::Media::Audio::{
    AudioFrameInputNode, AudioGraph, AudioGraphSettings,
    AudioGraphUnrecoverableErrorOccurredEventArgs, FrameInputNodeQuantumStartedEventArgs,
};
use windows::Media::MediaProperties::{AudioEncodingProperties, MediaEncodingSubtypes};
use windows::Media::Render::AudioRenderCategory;
use windows::Media::{AudioBufferAccessMode, AudioFrame};
use windows::Win32::Foundation::E_UNEXPECTED;
use windows::Win32::System::WinRT::{
    IMemoryBufferByteAccess, RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
};
use windows::core::{Interface, Result};

use super::{FILE_CHANNELS, FILE_RATE};

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: paired with RoInitialize on the same player thread.
        unsafe { RoUninitialize() };
    }
}

pub(super) struct Device {
    graph: AudioGraph,
    _apartment: Apartment,
}

impl Device {
    pub(super) fn open(source: MixerSource, lost: Arc<AtomicBool>) -> Result<Self> {
        // SAFETY: the player runs on its own non-UI thread.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        let apartment = Apartment;
        let settings = AudioGraphSettings::Create(AudioRenderCategory::Media)?;
        let result = AudioGraph::CreateAsync(&settings)?.join()?;
        result.ExtendedError()?.ok()?;
        let device = Self {
            graph: result.Graph()?,
            _apartment: apartment,
        };
        let graph = &device.graph;
        let output = graph.CreateDeviceOutputNodeAsync()?.join()?;
        output.ExtendedError()?.ok()?;
        let format = AudioEncodingProperties::CreatePcm(FILE_RATE, FILE_CHANNELS.into(), 32)?;
        format.SetSubtype(&MediaEncodingSubtypes::Float()?)?;
        let input = graph.CreateFrameInputNodeWithFormat(&format)?;
        input.AddOutgoingConnection(&output.DeviceOutputNode()?)?;

        let failed = lost.clone();
        graph.UnrecoverableErrorOccurred(&TypedEventHandler::<
            AudioGraph,
            AudioGraphUnrecoverableErrorOccurredEventArgs,
        >::new(move |_, args| {
            log::warn!("AudioGraph stopped: {:?}", args.ok()?.Error());
            failed.store(true, Ordering::Relaxed);
            Ok(())
        }))?;
        let source = Mutex::new(source);
        input.QuantumStarted(&TypedEventHandler::<
            AudioFrameInputNode,
            FrameInputNodeQuantumStartedEventArgs,
        >::new(move |node, args| {
            if !lost.load(Ordering::Relaxed)
                && let Err(error) = supply(node.ok()?, args.ok()?.RequiredSamples()?, &source)
            {
                log::warn!("Cannot feed AudioGraph: {error}");
                lost.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))?;
        graph.Start()?;
        Ok(device)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.graph.Close();
    }
}

fn supply(node: &AudioFrameInputNode, frames: i32, source: &Mutex<MixerSource>) -> Result<()> {
    if frames <= 0 {
        return Ok(());
    }
    let count = frames as usize * usize::from(FILE_CHANNELS);
    let bytes = u32::try_from(count * size_of::<f32>())
        .map_err(|_| windows::core::Error::from_hresult(E_UNEXPECTED))?;
    let frame = AudioFrame::Create(bytes)?;
    {
        let buffer = frame.LockBuffer(AudioBufferAccessMode::Write)?;
        let reference = buffer.CreateReference()?;
        let access: IMemoryBufferByteAccess = reference.cast()?;
        let mut data = std::ptr::null_mut();
        let mut capacity = 0;
        // SAFETY: the locked frame owns this writable buffer until the
        // reference drops. Release the lock before handing it to the graph.
        unsafe { access.GetBuffer(&mut data, &mut capacity)? };
        if capacity < bytes || data.is_null() {
            return Err(windows::core::Error::from_hresult(E_UNEXPECTED));
        }
        // SAFETY: the reference is still alive and capacity checked above.
        let samples = unsafe { std::slice::from_raw_parts_mut(data, bytes as usize) };
        let mut source = source.lock().expect("mixer lock");
        for sample in samples.as_chunks_mut::<4>().0 {
            sample.copy_from_slice(&source.next().unwrap_or_default().to_ne_bytes());
        }
        buffer.SetLength(bytes)?;
    }
    node.AddFrame(&frame)
}
