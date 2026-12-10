mod audio;
mod encode;
mod replay;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;

use windows::core::{Result, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
};

use crate::capture::{self, Duplicator};
use crate::notify::{Notice, Notifier};
use audio::Loopback;
use encode::{pcm_sample, EncodedWriter, Target, VideoPipeline};
use replay::ReplayBuffer;

/// Prefixes an error with the step that failed, so a toast says more than "Invalid parameter".
pub trait Context<T> {
    fn context(self, step: &str) -> Result<T>;
}

impl<T> Context<T> for Result<T> {
    fn context(self, step: &str) -> Result<T> {
        self.map_err(|error| {
            windows::core::Error::new(error.code(), format!("{step}: {}", error.message()))
        })
    }
}

/// Media Foundation time unit: 100 ns.
pub const SECOND: i64 = 10_000_000;

pub enum Command {
    StartReplay,
    StopReplay,
    StartRecording(PathBuf),
    StopRecording,
    SaveReplay(PathBuf),
    Screenshot(PathBuf),
}

#[derive(Clone, Copy)]
pub struct Settings {
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub replay_seconds: u32,
    pub audio: bool,
}

/// COM and MF objects used here are free-threaded, so moving them between threads is sound.
pub struct SendBox<T>(pub T);
// SAFETY: only wraps free-threaded COM objects (Media Foundation, IStream on HGLOBAL).
unsafe impl<T> Send for SendBox<T> {}

/// MTA + Media Foundation for the lifetime of a worker thread.
pub struct MediaThread;

impl MediaThread {
    pub fn enter() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        }
        Ok(Self)
    }
}

impl Drop for MediaThread {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

/// Starts a capture session thread. It lives while replay or recording is active and exits
/// on its own afterwards, so an idle overlay holds no capture or encoder resources.
pub fn spawn(
    id: u64,
    monitor: HMONITOR,
    settings: Settings,
    first: Command,
    notifier: Arc<Notifier>,
) -> (Sender<Command>, JoinHandle<()>) {
    let (sender, receiver) = mpsc::channel();
    let monitor = monitor.0 as isize;
    let thread = std::thread::Builder::new()
        .name("capture".into())
        .spawn(move || {
            let result = MediaThread::enter().and_then(|_media| {
                let mut session =
                    Session::new(HMONITOR(monitor as _), settings, receiver, notifier.clone())?;
                session.run(first)
            });
            notifier.send(Notice::SessionEnded {
                id,
                error: result.err().map(|error| error.message()),
            });
        })
        .expect("failed to spawn capture thread");
    (sender, thread)
}

struct Recording {
    writer: EncodedWriter,
    path: PathBuf,
    start: i64,
}

impl Recording {
    fn write_audio(&self, time: i64, samples: &[i16]) -> Result<()> {
        let Some(stream) = self.writer.audio else {
            return Ok(());
        };
        let mut time = time - self.start;
        let mut samples = samples;
        if time < 0 {
            let skip = (audio::time_to_frames(-time) * audio::CHANNELS as usize).min(samples.len());
            samples = &samples[skip..];
            time = 0;
        }
        if samples.is_empty() {
            return Ok(());
        }
        unsafe {
            self.writer
                .writer
                .WriteSample(stream, &pcm_sample(samples, time)?)
        }
    }

    fn finish(self, notifier: &Notifier) {
        match unsafe { self.writer.writer.Finalize() } {
            Ok(()) => notifier.toast(format!("Запись сохранена: {}", file_name(&self.path))),
            Err(error) => {
                notifier.toast(format!("Не удалось сохранить запись: {}", error.message()))
            }
        }
    }
}

struct Session {
    settings: Settings,
    commands: Receiver<Command>,
    notifier: Arc<Notifier>,
    clock: Clock,
    duplicator: Duplicator,
    video: VideoPipeline,
    latest_frame: ID3D11Texture2D,
    has_frame: bool,
    audio: Option<Loopback>,
    replay: Option<ReplayBuffer>,
    recording: Option<Recording>,
    pending_screenshot: Option<PathBuf>,
}

impl Session {
    fn new(
        monitor: HMONITOR,
        settings: Settings,
        commands: Receiver<Command>,
        notifier: Arc<Notifier>,
    ) -> Result<Self> {
        let duplicator = Duplicator::for_monitor(monitor).context("захват экрана")?;
        let video = VideoPipeline::new(
            &duplicator.device,
            duplicator.width,
            duplicator.height,
            settings.fps,
            settings.bitrate_mbps,
        )
        .context("видеоконвейер")?;
        let latest_frame = duplicator.create_frame_texture()?;
        let audio = if settings.audio {
            Loopback::start()
                .map_err(|error| {
                    notifier.toast(format!("Звук не записывается: {}", error.message()))
                })
                .ok()
        } else {
            None
        };
        Ok(Self {
            settings,
            commands,
            notifier,
            clock: Clock::new(),
            duplicator,
            video,
            latest_frame,
            has_frame: false,
            audio,
            replay: None,
            recording: None,
            pending_screenshot: None,
        })
    }

    fn run(&mut self, first: Command) -> Result<()> {
        let result = self.capture_loop(first);
        if let Some(recording) = self.recording.take() {
            recording.finish(&self.notifier);
        }
        result
    }

    fn capture_loop(&mut self, first: Command) -> Result<()> {
        let timer = FrameTimer::new()?;
        let period = SECOND / self.settings.fps as i64;
        let mut next_tick = self.clock.now();
        self.handle(first)?;

        loop {
            loop {
                match self.commands.try_recv() {
                    Ok(command) => self.handle(command)?,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
            }
            if self.replay.is_none()
                && self.recording.is_none()
                && self.pending_screenshot.is_none()
            {
                return Ok(());
            }

            timer.sleep(next_tick - self.clock.now());
            let now = self.clock.now();
            next_tick += period;
            if next_tick < now {
                next_tick = now + period;
            }
            self.tick(now)?;
        }
    }

    fn tick(&mut self, now: i64) -> Result<()> {
        if (self.duplicator.width, self.duplicator.height) != (self.video.width, self.video.height)
        {
            return self.restart_for_new_resolution(now);
        }

        let fresh = self.duplicator.acquire(0, &self.latest_frame)?;
        self.has_frame |= fresh;

        if let Some(audio) = &mut self.audio {
            let mut failure = None;
            let replay = &mut self.replay;
            let recording = &self.recording;
            audio.pump(self.clock.origin, now, |time, samples| {
                if let Some(replay) = replay {
                    replay.push_audio(time, samples);
                }
                if let Some(recording) = recording {
                    if let Err(error) = recording.write_audio(time, samples) {
                        failure.get_or_insert(error);
                    }
                }
            })?;
            if let Some(error) = failure {
                return Err(error);
            }
        }

        if fresh {
            let context = &self.duplicator.context;
            if let Some(replay) = &mut self.replay {
                replay.write_frame(&self.video, context, &self.latest_frame, now)?;
            }
            if let Some(recording) = &self.recording {
                self.video.write_frame(
                    &recording.writer,
                    context,
                    &self.latest_frame,
                    now - recording.start,
                )?;
            }
        }

        if self.has_frame {
            if let Some(path) = self.pending_screenshot.take() {
                self.save_screenshot(path)?;
            }
        }
        Ok(())
    }

    fn handle(&mut self, command: Command) -> Result<()> {
        let now = self.clock.now();
        match command {
            Command::StartReplay => {
                self.replay.get_or_insert_with(|| {
                    ReplayBuffer::new(self.settings.replay_seconds, self.settings.fps)
                });
            }
            Command::StopReplay => self.replay = None,
            Command::StartRecording(path) => {
                if self.recording.is_none() {
                    self.recording = Some(self.start_recording(path, now)?);
                }
            }
            Command::StopRecording => {
                if let Some(recording) = self.recording.take() {
                    recording.finish(&self.notifier);
                }
            }
            Command::SaveReplay(path) => self.save_replay(path, now),
            Command::Screenshot(path) => self.pending_screenshot = Some(path),
        }
        Ok(())
    }

    fn start_recording(&self, path: PathBuf, now: i64) -> Result<Recording> {
        let writer = self
            .video
            .create_writer(Target::File(&path), self.audio.is_some())?;
        Ok(Recording {
            writer,
            path,
            start: now,
        })
    }

    fn save_replay(&mut self, path: PathBuf, now: i64) {
        let Some(replay) = &mut self.replay else {
            self.notifier.toast("Буфер повтора выключен");
            return;
        };
        let Some(job) = replay.snapshot(now) else {
            self.notifier.toast("Буфер повтора ещё пуст");
            return;
        };
        let notifier = self.notifier.clone();
        let job = SendBox(job);
        std::thread::spawn(move || {
            let job = job;
            let result = MediaThread::enter().and_then(|_media| replay::write_replay(job.0, &path));
            match result {
                Ok(()) => notifier.toast(format!("Повтор сохранён: {}", file_name(&path))),
                Err(error) => {
                    notifier.toast(format!("Не удалось сохранить повтор: {}", error.message()))
                }
            }
        });
    }

    fn save_screenshot(&self, path: PathBuf) -> Result<()> {
        let pixels = self.duplicator.read_pixels(&self.latest_frame)?;
        let (width, height) = (self.duplicator.width, self.duplicator.height);
        let notifier = self.notifier.clone();
        // PNG compression takes ~100 ms for 1440p; keep it off the capture thread.
        std::thread::spawn(move || {
            let result = MediaThread::enter()
                .and_then(|_media| capture::save_png(&path, width, height, &pixels));
            match result {
                Ok(()) => notifier.toast(format!("Скриншот сохранён: {}", file_name(&path))),
                Err(error) => notifier.toast(format!(
                    "Не удалось сохранить скриншот: {}",
                    error.message()
                )),
            }
        });
        Ok(())
    }

    /// Games often switch the display mode when entering fullscreen. Encoders are bound to one
    /// frame size, so the running recording is closed and continued in a new file.
    fn restart_for_new_resolution(&mut self, now: i64) -> Result<()> {
        let (width, height) = (self.duplicator.width, self.duplicator.height);
        self.video = VideoPipeline::new(
            &self.duplicator.device,
            width,
            height,
            self.settings.fps,
            self.settings.bitrate_mbps,
        )?;
        self.latest_frame = self.duplicator.create_frame_texture()?;
        self.has_frame = false;

        if self.replay.is_some() {
            self.replay = Some(ReplayBuffer::new(
                self.settings.replay_seconds,
                self.settings.fps,
            ));
            self.notifier.toast(format!(
                "Разрешение изменилось на {width}×{height}, буфер повтора начат заново"
            ));
        }
        if let Some(recording) = self.recording.take() {
            let next_path = continuation_path(&recording.path);
            recording.finish(&self.notifier);
            self.recording = Some(self.start_recording(next_path, now)?);
        }
        Ok(())
    }
}

fn continuation_path(path: &Path) -> PathBuf {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Запись");
    (2..)
        .map(|part| path.with_file_name(format!("{stem} (часть {part}).mp4")))
        .find(|candidate| !candidate.exists())
        .unwrap_or_else(|| path.to_path_buf())
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// QPC in 100 ns units, the same scale WASAPI uses for packet timestamps.
struct Clock {
    origin: i64,
    frequency: i64,
}

impl Clock {
    fn new() -> Self {
        let mut frequency = 0;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut frequency);
        }
        let mut clock = Self {
            origin: 0,
            frequency,
        };
        clock.origin = clock.absolute();
        clock
    }

    fn absolute(&self) -> i64 {
        let mut counter = 0;
        unsafe {
            let _ = QueryPerformanceCounter(&mut counter);
        }
        (counter as i128 * SECOND as i128 / self.frequency as i128) as i64
    }

    fn now(&self) -> i64 {
        self.absolute() - self.origin
    }
}

/// High-resolution waitable timer: precise frame pacing without raising the global timer
/// resolution via timeBeginPeriod, which costs power system-wide.
struct FrameTimer(HANDLE);

impl FrameTimer {
    fn new() -> Result<Self> {
        unsafe {
            let handle = CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0))?;
            Ok(Self(handle))
        }
    }

    fn sleep(&self, duration: i64) {
        if duration <= 0 {
            return;
        }
        let due = -duration;
        unsafe {
            if SetWaitableTimer(self.0, &due, 0, None, None, false).is_ok() {
                WaitForSingleObject(self.0, INFINITE);
            }
        }
    }
}

impl Drop for FrameTimer {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn screenshot_without_session(monitor: HMONITOR, path: PathBuf, notifier: Arc<Notifier>) {
    let monitor = monitor.0 as isize;
    std::thread::spawn(move || {
        let result = MediaThread::enter()
            .and_then(|_media| capture::grab_screenshot(HMONITOR(monitor as _), &path));
        match result {
            Ok(()) => notifier.toast(format!("Скриншот сохранён: {}", file_name(&path))),
            Err(error) => {
                notifier.toast(format!("Не удалось сделать скриншот: {}", error.message()))
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};

    /// Records the real desktop: run with `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn records_replay_recording_and_screenshot() {
        let out = std::env::temp_dir().join("featherlay-smoke");
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        let notifier = Arc::new(Notifier::new(HWND::default()));
        let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        let settings = Settings {
            fps: 60,
            bitrate_mbps: 0,
            replay_seconds: 10,
            audio: true,
        };

        let started = std::time::Instant::now();
        let (commands, thread) =
            spawn(1, monitor, settings, Command::StartReplay, notifier.clone());
        std::thread::sleep(Duration::from_secs(12));
        if thread.is_finished() {
            for notice in notifier.drain() {
                if let Notice::SessionEnded { error, .. } = notice {
                    panic!("session ended early: {error:?}");
                }
            }
        }
        commands
            .send(Command::StartRecording(out.join("recording.mp4")))
            .unwrap();
        commands
            .send(Command::Screenshot(out.join("shot.png")))
            .unwrap();
        std::thread::sleep(Duration::from_secs(4));
        commands
            .send(Command::SaveReplay(out.join("replay.mp4")))
            .unwrap();
        commands.send(Command::StopRecording).unwrap();
        std::thread::sleep(Duration::from_secs(3));
        drop(commands);
        thread.join().unwrap();
        println!("session ran {:?}", started.elapsed());

        for notice in notifier.drain() {
            match notice {
                Notice::Toast(text) => println!("toast: {text}"),
                Notice::SessionEnded { error, .. } => println!("ended: {error:?}"),
            }
        }
        for name in ["replay.mp4", "recording.mp4", "shot.png"] {
            let size = std::fs::metadata(out.join(name))
                .map(|m| m.len())
                .unwrap_or(0);
            println!("{name}: {size} bytes");
            assert!(size > 10_000, "{name} missing or empty");
        }
    }
}
