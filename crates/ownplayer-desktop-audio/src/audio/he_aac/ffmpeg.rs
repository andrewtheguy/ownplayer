//! HE-AAC by FFmpeg's libavcodec, the one of the distribution.

use std::ptr;

use anyhow::{Context, bail};
use ffmpeg_sys_next as ff;

use super::{CHANNELS, Config};

pub struct Decoder {
    context: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
    rate: u32,
}

// SAFETY: what they point to is this decoder's alone, and libavcodec does not
// mind which thread uses it.
unsafe impl Send for Decoder {}

impl Decoder {
    /// The frames of [`super::DELAY`] that it gives: all.
    pub const LEAD: u64 = super::DELAY;

    pub fn new(config: Config) -> anyhow::Result<Self> {
        let specific_config = config.to_specific_config();
        // SAFETY: each pointer is checked before it is used, and `decoder` frees
        // what it has of them when this returns early.
        unsafe {
            // It writes what it thinks of a file to stderr.
            ff::av_log_set_level(ff::AV_LOG_QUIET);
            let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_AAC);
            if codec.is_null() {
                bail!("this FFmpeg has no AAC decoder");
            }
            let decoder = Self {
                context: ff::avcodec_alloc_context3(codec),
                packet: ff::av_packet_alloc(),
                frame: ff::av_frame_alloc(),
                rate: config.rate(),
            };
            if decoder.context.is_null() || decoder.packet.is_null() || decoder.frame.is_null() {
                bail!("out of memory");
            }
            let size = specific_config.len();
            let extradata =
                ff::av_mallocz(size + ff::AV_INPUT_BUFFER_PADDING_SIZE as usize).cast::<u8>();
            if extradata.is_null() {
                bail!("out of memory");
            }
            ptr::copy_nonoverlapping(specific_config.as_ptr(), extradata, size);
            // The context's from here on, which frees it.
            (*decoder.context).extradata = extradata;
            (*decoder.context).extradata_size = size as i32;
            if ff::avcodec_open2(decoder.context, codec, ptr::null_mut()) < 0 {
                bail!("FFmpeg cannot start its AAC decoder");
            }
            Ok(decoder)
        }
    }

    /// Forget what was decoded before a jump.
    pub fn reset(&mut self) {
        // SAFETY: the context is open.
        unsafe { ff::avcodec_flush_buffers(self.context) };
    }

    /// Add what `packet` sounds like to `samples`. An error is of this packet
    /// alone.
    pub fn decode(&mut self, packet: &[u8], samples: &mut Vec<f32>) -> anyhow::Result<()> {
        // SAFETY: all three pointers are valid for as long as `self`.
        unsafe {
            let size = i32::try_from(packet.len()).context("a packet too large")?;
            if ff::av_new_packet(self.packet, size) < 0 {
                bail!("out of memory");
            }
            ptr::copy_nonoverlapping(packet.as_ptr(), (*self.packet).data, packet.len());
            let sent = ff::avcodec_send_packet(self.context, self.packet);
            ff::av_packet_unref(self.packet);
            if sent < 0 {
                bail!("a damaged packet");
            }
            while ff::avcodec_receive_frame(self.context, self.frame) >= 0 {
                let read = self.read_frame(samples);
                ff::av_frame_unref(self.frame);
                read?;
            }
        }
        Ok(())
    }

    /// # Safety
    ///
    /// The frame is one that the decoder has just filled.
    unsafe fn read_frame(&self, samples: &mut Vec<f32>) -> anyhow::Result<()> {
        // SAFETY: a frame of planar floats has a plane of `nb_samples` for each
        // of its channels, and both are checked here.
        unsafe {
            let frame = &*self.frame;
            let channels = frame.ch_layout.nb_channels;
            if frame.format != ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP as i32
                || u32::try_from(frame.sample_rate) != Ok(self.rate)
                || !(1..=CHANNELS as i32).contains(&channels)
            {
                bail!("FFmpeg gave sound of another kind");
            }
            let count = usize::try_from(frame.nb_samples)?;
            let plane = |channel: usize| {
                std::slice::from_raw_parts(frame.data[channel].cast::<f32>(), count)
            };
            let left = plane(0);
            let right = if channels == 1 { left } else { plane(1) };
            samples.extend(left.iter().zip(right).flat_map(|(l, r)| [*l, *r]));
        }
        Ok(())
    }

    /// Add what is left after the last packet to `samples`: nothing, each packet
    /// gives all of its own.
    pub fn finish(&mut self, _samples: &mut Vec<f32>) -> anyhow::Result<()> {
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: each takes a pointer to null as well, and leaves one.
        unsafe {
            ff::av_frame_free(&mut self.frame);
            ff::av_packet_free(&mut self.packet);
            ff::avcodec_free_context(&mut self.context);
        }
    }
}
