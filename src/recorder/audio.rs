use std::collections::VecDeque;

use windows::core::Result;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

use super::SECOND;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;

const AUTOCONVERT_PCM: u32 = 0x8000_0000;
const SRC_DEFAULT_QUALITY: u32 = 0x0800_0000;
const BUFFER_DURATION: i64 = SECOND / 5;
const DRIFT_TOLERANCE: i64 = SECOND / 50;
const SILENCE_AFTER: i64 = SECOND * 3 / 10;
const SILENCE_LAG: i64 = SECOND / 10;

pub fn frames_to_time(frames: usize) -> i64 {
    (frames as i128 * SECOND as i128 / SAMPLE_RATE as i128) as i64
}

pub fn time_to_frames(time: i64) -> usize {
    (time.max(0) as i128 * SAMPLE_RATE as i128 / SECOND as i128) as usize
}

/// System audio through WASAPI loopback, resampled by Windows to 48 kHz stereo i16.
/// Loopback delivers nothing while nothing is playing, so the timeline is padded with silence
/// to keep audio aligned with video.
pub struct Loopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    written_frames: usize,
}

impl Loopback {
    pub fn start() -> Result<Self> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: CHANNELS as u16,
                nSamplesPerSec: SAMPLE_RATE,
                nAvgBytesPerSec: SAMPLE_RATE * CHANNELS * 2,
                nBlockAlign: (CHANNELS * 2) as u16,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUTOCONVERT_PCM | SRC_DEFAULT_QUALITY,
                BUFFER_DURATION,
                0,
                &format,
                None,
            )?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self {
                client,
                capture,
                written_frames: 0,
            })
        }
    }

    fn written_end(&self) -> i64 {
        frames_to_time(self.written_frames)
    }

    /// Drains captured packets and hands contiguous PCM to `emit(time, samples)`.
    /// `qpc_origin` and `now` are in 100 ns units of the session clock.
    pub fn pump(
        &mut self,
        qpc_origin: i64,
        now: i64,
        mut emit: impl FnMut(i64, &[i16]),
    ) -> Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0;
                let mut flags = 0;
                let mut qpc_position = 0;
                self.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    None,
                    Some(&mut qpc_position),
                )?;
                let time = qpc_position as i64 - qpc_origin;
                let sample_count = frames as usize * CHANNELS as usize;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    self.place(time, &vec![0; sample_count], &mut emit);
                } else {
                    // SAFETY: WASAPI guarantees `frames` frames of the negotiated 16-bit stereo
                    // format at `data` until ReleaseBuffer.
                    let samples = std::slice::from_raw_parts(data as *const i16, sample_count);
                    self.place(time, samples, &mut emit);
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }

        if now - self.written_end() > SILENCE_AFTER {
            let gap = time_to_frames(now - SILENCE_LAG - self.written_end());
            self.emit_silence(gap, &mut emit);
        }
        Ok(())
    }

    fn place(&mut self, time: i64, samples: &[i16], emit: &mut impl FnMut(i64, &[i16])) {
        let end = self.written_end();
        if time > end + DRIFT_TOLERANCE {
            self.emit_silence(time_to_frames(time - end), emit);
        }

        let end = self.written_end();
        let mut samples = samples;
        if time + DRIFT_TOLERANCE < end {
            let overlap = time_to_frames(end - time) * CHANNELS as usize;
            if overlap >= samples.len() {
                return;
            }
            samples = &samples[overlap..];
        }
        emit(end, samples);
        self.written_frames += samples.len() / CHANNELS as usize;
    }

    fn emit_silence(&mut self, frames: usize, emit: &mut impl FnMut(i64, &[i16])) {
        if frames == 0 {
            return;
        }
        emit(self.written_end(), &vec![0; frames * CHANNELS as usize]);
        self.written_frames += frames;
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Raw PCM for the replay buffer. 60 s of 48 kHz stereo is ~11 MB, cheaper than keeping
/// AAC segments, and it avoids the encoder-priming glitches that concatenated AAC streams have.
pub struct PcmRing {
    samples: VecDeque<i16>,
    start: i64,
    capacity_frames: usize,
}

impl PcmRing {
    pub fn new(length: i64) -> Self {
        let capacity_frames = time_to_frames(length);
        Self {
            samples: VecDeque::with_capacity(capacity_frames * CHANNELS as usize),
            start: 0,
            capacity_frames,
        }
    }

    pub fn push(&mut self, time: i64, samples: &[i16]) {
        if self.samples.is_empty() {
            self.start = time;
        }
        self.samples.extend(samples);
        let frames = self.samples.len() / CHANNELS as usize;
        if frames > self.capacity_frames {
            let excess = frames - self.capacity_frames;
            self.samples.drain(..excess * CHANNELS as usize);
            self.start += frames_to_time(excess);
        }
    }

    /// Samples from `from` onwards and the time the returned slice starts at.
    pub fn copy_from(&self, from: i64) -> (i64, Vec<i16>) {
        let skip = time_to_frames(from - self.start).min(self.samples.len() / CHANNELS as usize);
        let start = self.start + frames_to_time(skip);
        (
            start,
            self.samples
                .iter()
                .skip(skip * CHANNELS as usize)
                .copied()
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_only_the_newest_audio() {
        let mut ring = PcmRing::new(SECOND);
        ring.push(0, &vec![1; SAMPLE_RATE as usize * 2]);
        ring.push(SECOND, &vec![2; SAMPLE_RATE as usize]);
        let (start, samples) = ring.copy_from(0);
        assert_eq!(start, SECOND / 2);
        assert_eq!(samples.len(), SAMPLE_RATE as usize * 2);
        assert!(samples[..SAMPLE_RATE as usize].iter().all(|&s| s == 1));
        assert!(samples[SAMPLE_RATE as usize..].iter().all(|&s| s == 2));
    }

    #[test]
    fn copy_from_skips_audio_before_the_cutoff() {
        let mut ring = PcmRing::new(SECOND * 10);
        ring.push(SECOND, &vec![0; SAMPLE_RATE as usize * 4]);
        let (start, samples) = ring.copy_from(SECOND * 2);
        assert_eq!(start, SECOND * 2);
        assert_eq!(samples.len(), SAMPLE_RATE as usize * 2);
    }

    #[test]
    fn frame_time_conversion_round_trips() {
        assert_eq!(time_to_frames(frames_to_time(48_000)), 48_000);
        assert_eq!(frames_to_time(480), SECOND / 100);
    }
}
