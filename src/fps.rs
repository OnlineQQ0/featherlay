use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;

use windows::core::{GUID, PWSTR};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_SUCCESS};
use windows::Win32::System::Diagnostics::Etw::*;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// Present events are counted per process from ETW, the same source PresentMon uses: the
/// D3D9 and DXGI runtimes for Direct3D games, and the graphics kernel (DxgKrnl) for Vulkan
/// and OpenGL, whose drivers present through it without a user-mode runtime event. Nothing is injected into the game, so anti-cheat
/// software has nothing to object to. Real-time ETW sessions need administrator rights
/// (or membership in "Performance Log Users").
const DXGI_PROVIDER: GUID = GUID::from_u128(0xca11c036_0102_4a2d_a6ad_f03cfed5d3c9);
const D3D9_PROVIDER: GUID = GUID::from_u128(0x783aca0a_790e_4d7f_8451_aa850511c6b9);
const DXGI_PRESENT_START: u16 = 42;
const DXGI_PRESENT_MPO_START: u16 = 55;
const D3D9_PRESENT_START: u16 = 1;
const DXGKRNL_PROVIDER: GUID = GUID::from_u128(0x802ec45a_1e99_4b83_9920_87c98277ba9d);
const DXGKRNL_FLIP: u16 = 168;
const DXGKRNL_PRESENT_HISTORY_START: u16 = 171;
const DXGKRNL_PRESENT_HISTORY_DETAILED_START: u16 = 215;
const DXGKRNL_KEYWORD_BASE: u64 = 0x1;
const DXGKRNL_KEYWORD_PRESENT: u64 = 0x800_0000;
const TRACE_LEVEL_INFORMATION: u8 = 4;

const SESSION_NAME: &str = "Featherlay-FPS";
const MAX_TIMESTAMPS: usize = 4096;

/// Which event a timestamp came from. A Direct3D present also shows up in the kernel, so
/// runtime events win whenever there are any; kernel events are kept apart by kind because a
/// present may log more than one of them, and each kind alone fires at most once per frame.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Source {
    Runtime,
    KernelFlip,
    KernelHistory,
    KernelHistoryDetailed,
}

const KERNEL_SOURCES: [Source; 3] = [
    Source::KernelFlip,
    Source::KernelHistory,
    Source::KernelHistoryDetailed,
];

static TARGET_PID: AtomicU32 = AtomicU32::new(0);
static PRESENTS: Mutex<VecDeque<(i64, Source)>> = Mutex::new(VecDeque::new());

pub enum StartError {
    NeedsAdmin,
    Failed,
}

pub struct FpsMonitor {
    properties: Vec<u64>,
    consumer: Option<JoinHandle<()>>,
    qpc_frequency: i64,
}

#[repr(C)]
struct EventIdFilter<const N: usize> {
    filter_in: u8,
    reserved: u8,
    count: u16,
    events: [u16; N],
}

impl FpsMonitor {
    pub fn start() -> Result<Self, StartError> {
        let mut properties = new_properties();
        let mut session = CONTROLTRACE_HANDLE::default();
        let name = wide(SESSION_NAME);
        unsafe {
            let mut status = StartTraceW(
                &mut session,
                windows::core::PCWSTR(name.as_ptr()),
                properties_ptr(&mut properties),
            );
            if status == ERROR_ALREADY_EXISTS {
                // Left over from a crashed run: real-time sessions outlive their process.
                stop_session(&mut new_properties());
                properties = new_properties();
                status = StartTraceW(
                    &mut session,
                    windows::core::PCWSTR(name.as_ptr()),
                    properties_ptr(&mut properties),
                );
            }
            match status {
                ERROR_SUCCESS => {}
                ERROR_ACCESS_DENIED => return Err(StartError::NeedsAdmin),
                _ => return Err(StartError::Failed),
            }

            enable_provider(
                session,
                &DXGI_PROVIDER,
                0,
                &[DXGI_PRESENT_START, DXGI_PRESENT_MPO_START],
            );
            enable_provider(session, &D3D9_PROVIDER, 0, &[D3D9_PRESENT_START]);
            enable_provider(
                session,
                &DXGKRNL_PROVIDER,
                DXGKRNL_KEYWORD_BASE | DXGKRNL_KEYWORD_PRESENT,
                &[
                    DXGKRNL_FLIP,
                    DXGKRNL_PRESENT_HISTORY_START,
                    DXGKRNL_PRESENT_HISTORY_DETAILED_START,
                ],
            );
        }

        let consumer = std::thread::Builder::new()
            .name("fps-etw".into())
            .spawn(move || unsafe {
                let mut name = wide(SESSION_NAME);
                let mut logfile = EVENT_TRACE_LOGFILEW {
                    LoggerName: PWSTR(name.as_mut_ptr()),
                    ..Default::default()
                };
                logfile.Anonymous1.ProcessTraceMode =
                    PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
                logfile.Anonymous2.EventRecordCallback = Some(on_event);
                let handle = OpenTraceW(&mut logfile);
                if handle.Value == u64::MAX {
                    return;
                }
                let _ = ProcessTrace(&[handle], None, None);
                let _ = CloseTrace(handle);
            })
            .ok();

        let mut qpc_frequency = 0;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut qpc_frequency);
        }
        Ok(Self {
            properties,
            consumer,
            qpc_frequency,
        })
    }

    pub fn set_target(&self, pid: u32) {
        if TARGET_PID.swap(pid, Ordering::Relaxed) != pid {
            presents().clear();
        }
    }

    /// Average FPS over the last second of presents. `None` until the target presented anything.
    pub fn current(&self) -> Option<f32> {
        let mut now = 0;
        unsafe {
            let _ = QueryPerformanceCounter(&mut now);
        }
        frame_rate(presents().make_contiguous(), now, self.qpc_frequency)
    }
}

impl Drop for FpsMonitor {
    fn drop(&mut self) {
        unsafe { stop_session(&mut self.properties) };
        if let Some(consumer) = self.consumer.take() {
            let _ = consumer.join();
        }
        presents().clear();
    }
}

/// `presents` are (QPC timestamp, source) in arrival order; `frequency` is QPC ticks per second.
fn frame_rate(presents: &[(i64, Source)], now: i64, frequency: i64) -> Option<f32> {
    let newest = presents.iter().map(|(time, _)| *time).max()?;
    // ETW delivers buffers in batches, so allow some delivery delay before calling it a stall.
    if now - newest > frequency * 2 {
        return Some(0.0);
    }
    let window_start = newest - frequency;
    let rate_of = |source: Source| {
        let times: Vec<i64> = presents
            .iter()
            .filter(|(time, kind)| *kind == source && *time >= window_start)
            .map(|(time, _)| *time)
            .collect();
        let (first, last) = (*times.iter().min()?, *times.iter().max()?);
        if times.len() < 2 || last == first {
            return None;
        }
        Some((times.len() - 1) as f32 * frequency as f32 / (last - first) as f32)
    };
    if presents
        .iter()
        .any(|(time, kind)| *kind == Source::Runtime && *time >= window_start)
    {
        return rate_of(Source::Runtime);
    }
    KERNEL_SOURCES
        .into_iter()
        .filter_map(rate_of)
        .max_by(f32::total_cmp)
}

fn presents() -> std::sync::MutexGuard<'static, VecDeque<(i64, Source)>> {
    PRESENTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    // SAFETY: ETW passes a valid record for the duration of the callback.
    let header = unsafe { &(*record).EventHeader };
    if header.ProcessId != TARGET_PID.load(Ordering::Relaxed) {
        return;
    }
    let id = header.EventDescriptor.Id;
    let source = match header.ProviderId {
        DXGI_PROVIDER if id == DXGI_PRESENT_START || id == DXGI_PRESENT_MPO_START => {
            Source::Runtime
        }
        D3D9_PROVIDER if id == D3D9_PRESENT_START => Source::Runtime,
        DXGKRNL_PROVIDER => match id {
            DXGKRNL_FLIP => Source::KernelFlip,
            DXGKRNL_PRESENT_HISTORY_START => Source::KernelHistory,
            DXGKRNL_PRESENT_HISTORY_DETAILED_START => Source::KernelHistoryDetailed,
            _ => return,
        },
        _ => return,
    };
    let mut presents = presents();
    if presents.len() == MAX_TIMESTAMPS {
        presents.pop_front();
    }
    presents.push_back((header.TimeStamp, source));
}

unsafe fn enable_provider<const N: usize>(
    session: CONTROLTRACE_HANDLE,
    provider: &GUID,
    keywords: u64,
    events: &[u16; N],
) {
    // Filter inside the provider so the game does not even format events we would discard.
    let filter = EventIdFilter {
        filter_in: 1,
        reserved: 0,
        count: N as u16,
        events: *events,
    };
    let mut descriptor = EVENT_FILTER_DESCRIPTOR {
        Ptr: &filter as *const _ as u64,
        Size: std::mem::size_of_val(&filter) as u32,
        Type: EVENT_FILTER_TYPE_EVENT_ID,
    };
    let parameters = ENABLE_TRACE_PARAMETERS {
        Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
        EnableFilterDesc: &mut descriptor,
        FilterDescCount: 1,
        ..Default::default()
    };
    unsafe {
        let status = EnableTraceEx2(
            session,
            provider,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
            TRACE_LEVEL_INFORMATION,
            keywords,
            0,
            0,
            Some(&parameters),
        );
        if status != ERROR_SUCCESS {
            let _ = EnableTraceEx2(
                session,
                provider,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_INFORMATION,
                keywords,
                0,
                0,
                None,
            );
        }
    }
}

unsafe fn stop_session(properties: &mut [u64]) {
    let name = wide(SESSION_NAME);
    unsafe {
        let _ = ControlTraceW(
            CONTROLTRACE_HANDLE::default(),
            windows::core::PCWSTR(name.as_ptr()),
            properties_ptr(properties),
            EVENT_TRACE_CONTROL_STOP,
        );
    }
}

/// EVENT_TRACE_PROPERTIES followed by room for the session name, 8-byte aligned.
fn new_properties() -> Vec<u64> {
    let header = std::mem::size_of::<EVENT_TRACE_PROPERTIES>();
    let total = header + 1024;
    let mut buffer = vec![0u64; total.div_ceil(8)];
    // SAFETY: the buffer is zeroed, aligned and larger than EVENT_TRACE_PROPERTIES.
    let properties = unsafe { &mut *(buffer.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES) };
    properties.Wnode.BufferSize = total as u32;
    properties.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
    // 1 = QueryPerformanceCounter timestamps, so event times compare directly with QPC.
    properties.Wnode.ClientContext = 1;
    properties.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
    // Small buffers fill quickly at game frame rates, keeping the readout responsive.
    properties.BufferSize = 4;
    properties.MinimumBuffers = 4;
    properties.MaximumBuffers = 16;
    properties.FlushTimer = 1;
    properties.LoggerNameOffset = header as u32;
    buffer
}

fn properties_ptr(buffer: &mut [u64]) -> *mut EVENT_TRACE_PROPERTIES {
    buffer.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ: i64 = 1000;

    fn every(step: i64, count: i64, source: Source) -> Vec<(i64, Source)> {
        (0..count).map(|i| (i * step, source)).collect()
    }

    #[test]
    fn kernel_events_measure_vulkan_and_opengl() {
        let presents = every(10, 101, Source::KernelHistoryDetailed);
        let fps = frame_rate(&presents, 1000, HZ).expect("fps");
        assert!((fps - 100.0).abs() < 0.5, "{fps}");
    }

    #[test]
    fn runtime_events_win_over_kernel_duplicates() {
        let mut presents = every(16, 63, Source::Runtime);
        presents.extend(every(8, 125, Source::KernelHistory));
        let fps = frame_rate(&presents, 1000, HZ).expect("fps");
        assert!((fps - 62.5).abs() < 0.5, "{fps}");
    }

    #[test]
    fn two_kernel_events_per_frame_are_not_double_counted() {
        let mut presents = every(20, 51, Source::KernelHistory);
        presents.extend(every(20, 51, Source::KernelHistoryDetailed));
        let fps = frame_rate(&presents, 1000, HZ).expect("fps");
        assert!((fps - 50.0).abs() < 0.5, "{fps}");
    }

    #[test]
    fn stalled_target_reads_zero() {
        let presents = every(10, 10, Source::Runtime);
        assert_eq!(frame_rate(&presents, 5000, HZ), Some(0.0));
    }
}
