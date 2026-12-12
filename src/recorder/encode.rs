use std::path::Path;

use windows::core::{w, Interface, Result, HSTRING};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;

use super::audio::{CHANNELS, SAMPLE_RATE};
use super::{Context, SECOND};

const H264_PROFILE_HIGH: u32 = 100;
const AAC_BYTES_PER_SECOND: u32 = 24_000;

/// Everything tied to one capture resolution: the D3D device shared with the encoder
/// and a pool of GPU textures that are handed to the encoder without touching the CPU.
pub struct VideoPipeline {
    manager: IMFDXGIDeviceManager,
    allocator: IMFVideoSampleAllocatorEx,
    input_type: IMFMediaType,
    pub width: u32,
    pub height: u32,
    fps: u32,
    bitrate: u32,
}

pub enum Target<'a> {
    File(&'a Path),
    Memory(&'a IMFByteStream),
}

pub struct EncodedWriter {
    pub writer: IMFSinkWriter,
    pub video: u32,
    pub audio: Option<u32>,
}

impl VideoPipeline {
    pub fn new(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_mbps: u32,
    ) -> Result<Self> {
        unsafe {
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            manager
                .ResetDevice(device, token)
                .context("DXGI device manager")?;

            // ARGB32 pool textures are B8G8R8A8 like the duplicated desktop. RGB32 would give
            // B8G8R8X8, and CopyResource between the two silently copies nothing.
            let input_type = video_type(&MFVideoFormat_ARGB32, width, height, fps)?;

            let mut raw = std::ptr::null_mut();
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
            // SAFETY: on success the function returned an owned IMFVideoSampleAllocatorEx pointer.
            let allocator = IMFVideoSampleAllocatorEx::from_raw(raw);
            allocator.SetDirectXManager(&manager)?;
            let attributes = new_attributes(1)?;
            attributes.SetUINT32(
                &MF_SA_D3D11_BINDFLAGS,
                (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            )?;
            allocator
                .InitializeSampleAllocatorEx(4, 12, &attributes, &input_type)
                .context("пул GPU-текстур")?;

            let bitrate = if bitrate_mbps > 0 {
                bitrate_mbps * 1_000_000
            } else {
                // ~15 Mbit/s for 1080p60, scaled by pixel rate.
                ((width as f64 * height as f64 * fps as f64 * 0.12) as u32)
                    .clamp(4_000_000, 80_000_000)
            };

            Ok(Self {
                manager,
                allocator,
                input_type,
                width,
                height,
                fps,
                bitrate,
            })
        }
    }

    pub fn create_writer(&self, target: Target, with_audio: bool) -> Result<EncodedWriter> {
        unsafe {
            let attributes = new_attributes(4)?;
            attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            attributes.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &self.manager)?;
            attributes.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
            // No B-frames and shallow encoder queues: less memory and faster segment finalization.
            attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;

            let writer = match target {
                Target::File(path) => MFCreateSinkWriterFromURL(
                    &HSTRING::from(path),
                    None::<&IMFByteStream>,
                    &attributes,
                )?,
                Target::Memory(stream) => {
                    MFCreateSinkWriterFromURL(w!(".mp4"), stream, &attributes)?
                }
            };

            let output_type = video_type(&MFVideoFormat_H264, self.width, self.height, self.fps)?;
            output_type.SetUINT32(&MF_MT_AVG_BITRATE, self.bitrate)?;
            output_type.SetUINT32(&MF_MT_MPEG2_PROFILE, H264_PROFILE_HIGH)?;
            let video = writer.AddStream(&output_type).context("поток H.264")?;
            writer
                .SetInputMediaType(video, &self.input_type, None::<&IMFAttributes>)
                .context("вход энкодера ARGB32")?;

            let audio = if with_audio {
                Some(add_aac_stream(&writer)?)
            } else {
                None
            };

            writer.BeginWriting().context("запуск энкодера")?;
            Ok(EncodedWriter {
                writer,
                video,
                audio,
            })
        }
    }

    /// Copies the frame into a pooled encoder texture and queues it. When the encoder falls behind
    /// the pool runs dry and the frame is skipped instead of stalling capture.
    pub fn write_frame(
        &self,
        writer: &EncodedWriter,
        context: &ID3D11DeviceContext,
        frame: &ID3D11Texture2D,
        time: i64,
    ) -> Result<()> {
        unsafe {
            let sample = match self.allocator.AllocateSample() {
                Ok(sample) => sample,
                Err(error) if error.code() == MF_E_SAMPLEALLOCATOR_EMPTY => return Ok(()),
                Err(error) => return Err(error),
            };
            let buffer = sample.GetBufferByIndex(0)?;
            let mut raw = std::ptr::null_mut();
            buffer
                .cast::<IMFDXGIBuffer>()?
                .GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            // SAFETY: GetResource returned an AddRef'd ID3D11Texture2D for the requested IID.
            let texture = ID3D11Texture2D::from_raw(raw);
            context.CopyResource(&texture, frame);

            let length = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
            buffer.SetCurrentLength(length)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(SECOND / self.fps as i64)?;
            writer
                .writer
                .WriteSample(writer.video, &sample)
                .context("кадр в энкодер")
        }
    }
}

pub fn add_aac_stream(writer: &IMFSinkWriter) -> Result<u32> {
    unsafe {
        let output_type = audio_type(&MFAudioFormat_AAC)?;
        output_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BYTES_PER_SECOND)?;
        let stream = writer.AddStream(&output_type)?;
        let input_type = audio_type(&MFAudioFormat_PCM)?;
        input_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, CHANNELS * 2)?;
        input_type.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            SAMPLE_RATE * CHANNELS * 2,
        )?;
        writer.SetInputMediaType(stream, &input_type, None::<&IMFAttributes>)?;
        Ok(stream)
    }
}

/// Interleaved 16-bit stereo PCM as a Media Foundation sample.
pub fn pcm_sample(samples: &[i16], time: i64) -> Result<IMFSample> {
    let bytes = std::mem::size_of_val(samples) as u32;
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes)?;
        let mut data = std::ptr::null_mut();
        buffer.Lock(&mut data, None, None)?;
        // SAFETY: the buffer was allocated with exactly `bytes` bytes and is locked for writing.
        std::ptr::copy_nonoverlapping(samples.as_ptr() as *const u8, data, bytes as usize);
        buffer.Unlock()?;
        buffer.SetCurrentLength(bytes)?;

        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(super::audio::frames_to_time(
            samples.len() / CHANNELS as usize,
        ))?;
        Ok(sample)
    }
}

fn video_type(
    subtype: &windows::core::GUID,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<IMFMediaType> {
    unsafe {
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
        media_type.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
        media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        Ok(media_type)
    }
}

fn audio_type(subtype: &windows::core::GUID) -> Result<IMFMediaType> {
    unsafe {
        let media_type = MFCreateMediaType()?;
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        media_type.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        media_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)?;
        media_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)?;
        Ok(media_type)
    }
}

pub fn new_attributes(capacity: u32) -> Result<IMFAttributes> {
    let mut attributes = None;
    unsafe { MFCreateAttributes(&mut attributes, capacity)? };
    attributes.ok_or_else(|| E_FAIL.into())
}
