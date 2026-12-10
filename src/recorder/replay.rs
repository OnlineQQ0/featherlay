use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{Result, HSTRING};
use windows::Storage::Streams::{IRandomAccessStream, InMemoryRandomAccessStream};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Direct3D11::{ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;

use super::audio::{frames_to_time, PcmRing, CHANNELS, SAMPLE_RATE};
use super::encode::{
    add_aac_stream, new_attributes, pcm_sample, EncodedWriter, Target, VideoPipeline,
};
use super::{MediaThread, SendBox, SECOND};

/// Every segment starts with a keyframe, so a replay can begin at any segment boundary.
/// Shorter segments trim the replay closer to the requested length; longer ones mean fewer
/// encoder restarts.
const SEGMENT_LENGTH: i64 = 5 * SECOND;
const AUDIO_CHUNK_FRAMES: usize = SAMPLE_RATE as usize / 10;

struct Segment {
    stream: IRandomAccessStream,
    start: i64,
    end: i64,
    finalized: Arc<AtomicBool>,
}

struct LiveSegment {
    writer: EncodedWriter,
    stream: IRandomAccessStream,
    start: i64,
    last_frame: i64,
}

/// Instant replay kept entirely in RAM: H.264 segments in memory streams plus raw PCM.
/// Nothing is written to disk until the user saves.
pub struct ReplayBuffer {
    length: i64,
    frame_duration: i64,
    segments: VecDeque<Segment>,
    live: Option<LiveSegment>,
    pcm: PcmRing,
}

pub struct ReplayJob {
    segments: Vec<SendBox<(IRandomAccessStream, i64, Arc<AtomicBool>)>>,
    pcm_start: i64,
    pcm: Vec<i16>,
}

impl ReplayBuffer {
    pub fn new(seconds: u32, fps: u32) -> Self {
        let length = seconds as i64 * SECOND;
        Self {
            length,
            frame_duration: SECOND / fps as i64,
            segments: VecDeque::new(),
            live: None,
            pcm: PcmRing::new(length + 2 * SEGMENT_LENGTH),
        }
    }

    pub fn write_frame(
        &mut self,
        video: &VideoPipeline,
        context: &ID3D11DeviceContext,
        frame: &ID3D11Texture2D,
        now: i64,
    ) -> Result<()> {
        if self
            .live
            .as_ref()
            .is_some_and(|live| now - live.start >= SEGMENT_LENGTH)
        {
            self.close_live_segment();
        }
        let live = match &mut self.live {
            Some(live) => live,
            None => self.live.insert(open_segment(video, now)?),
        };
        video.write_frame(&live.writer, context, frame, now - live.start)?;
        live.last_frame = now;

        let cutoff = now - self.length - SEGMENT_LENGTH;
        while self
            .segments
            .front()
            .is_some_and(|segment| segment.end < cutoff)
        {
            self.segments.pop_front();
        }
        Ok(())
    }

    pub fn push_audio(&mut self, time: i64, samples: &[i16]) {
        self.pcm.push(time, samples);
    }

    /// Closes the current segment and collects everything that overlaps the last `length`.
    pub fn snapshot(&mut self, now: i64) -> Option<ReplayJob> {
        self.close_live_segment();
        let cutoff = now - self.length;
        let segments: Vec<_> = self
            .segments
            .iter()
            .filter(|segment| segment.end > cutoff)
            .map(|segment| {
                SendBox((
                    segment.stream.clone(),
                    segment.start,
                    segment.finalized.clone(),
                ))
            })
            .collect();
        let first_start = segments.first()?.0 .1;
        let (pcm_start, pcm) = self.pcm.copy_from(first_start);
        Some(ReplayJob {
            segments,
            pcm_start,
            pcm,
        })
    }

    fn close_live_segment(&mut self) {
        let Some(live) = self.live.take() else { return };
        let finalized = Arc::new(AtomicBool::new(false));
        let done = finalized.clone();
        let writer = SendBox(live.writer.writer);
        // Finalizing drains the hardware encoder; doing it here would drop frames.
        std::thread::spawn(move || {
            let writer = writer;
            if let Ok(_media) = MediaThread::enter() {
                unsafe {
                    let _ = writer.0.Finalize();
                }
            }
            done.store(true, Ordering::Release);
        });
        self.segments.push_back(Segment {
            stream: live.stream,
            start: live.start,
            end: live.last_frame + self.frame_duration,
            finalized,
        });
    }
}

fn open_segment(video: &VideoPipeline, now: i64) -> Result<LiveSegment> {
    unsafe {
        // A plain IStream on HGLOBAL is exposed to MF as read-only, which the MP4 sink rejects.
        let stream: IRandomAccessStream = InMemoryRandomAccessStream::new()?.into();
        let byte_stream = MFCreateMFByteStreamOnStreamEx(&stream)?;
        let writer = video.create_writer(Target::Memory(&byte_stream), false)?;
        Ok(LiveSegment {
            writer,
            stream,
            start: now,
            last_frame: now,
        })
    }
}

/// Remuxes the buffered H.264 segments into one MP4 without re-encoding video,
/// and encodes the buffered PCM to AAC alongside it.
pub fn write_replay(job: ReplayJob, path: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !job
        .segments
        .iter()
        .all(|segment| segment.0 .2.load(Ordering::Acquire))
    {
        if Instant::now() > deadline {
            return Err(windows::core::Error::new(
                E_FAIL,
                "Энкодер не успел закрыть сегмент",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let origin = job.segments[0].0 .1;
    let readers = job
        .segments
        .iter()
        .map(|segment| open_reader(&segment.0 .0).map(|reader| (reader, segment.0 .1)))
        .collect::<Result<Vec<_>>>()?;

    unsafe {
        let video_type = readers[0]
            .0
            .GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)?;
        let attributes = new_attributes(1)?;
        attributes.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        let writer =
            MFCreateSinkWriterFromURL(&HSTRING::from(path), None::<&IMFByteStream>, &attributes)?;
        let video_stream = writer.AddStream(&video_type)?;
        writer.SetInputMediaType(video_stream, &video_type, None::<&IMFAttributes>)?;
        let audio_stream = if job.pcm.is_empty() {
            None
        } else {
            Some(add_aac_stream(&writer)?)
        };
        writer.BeginWriting()?;

        let mut audio = AudioCursor {
            stream: audio_stream,
            samples: &job.pcm,
            offset: job.pcm_start - origin,
            written_frames: 0,
        };
        for (reader, segment_start) in &readers {
            loop {
                let mut flags = 0;
                let mut timestamp = 0;
                let mut sample = None;
                reader.ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )?;
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break;
                }
                let Some(sample) = sample else { continue };
                let time = segment_start - origin + timestamp;
                sample.SetSampleTime(time)?;
                writer.WriteSample(video_stream, &sample)?;
                // Keep audio roughly interleaved with video so the muxer does not buffer a whole minute.
                audio.write_until(&writer, time + SECOND / 2)?;
            }
        }
        audio.write_until(&writer, i64::MAX)?;
        writer.Finalize()
    }
}

struct AudioCursor<'a> {
    stream: Option<u32>,
    samples: &'a [i16],
    offset: i64,
    written_frames: usize,
}

impl AudioCursor<'_> {
    fn write_until(&mut self, writer: &IMFSinkWriter, until: i64) -> Result<()> {
        let Some(stream) = self.stream else {
            return Ok(());
        };
        let total_frames = self.samples.len() / CHANNELS as usize;
        while self.written_frames < total_frames {
            let time = self.offset + frames_to_time(self.written_frames);
            if time > until {
                break;
            }
            let frames = AUDIO_CHUNK_FRAMES.min(total_frames - self.written_frames);
            let start = self.written_frames * CHANNELS as usize;
            let chunk = &self.samples[start..start + frames * CHANNELS as usize];
            unsafe { writer.WriteSample(stream, &pcm_sample(chunk, time)?)? };
            self.written_frames += frames;
        }
        Ok(())
    }
}

fn open_reader(stream: &IRandomAccessStream) -> Result<IMFSourceReader> {
    unsafe {
        // An independent read position over the same memory, so the capture thread is unaffected.
        let clone = stream.CloneStream()?;
        let byte_stream = MFCreateMFByteStreamOnStreamEx(&clone)?;
        MFCreateSourceReaderFromByteStream(&byte_stream, None::<&IMFAttributes>)
    }
}
