use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;

use windows::core::{GUID, PWSTR};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_SUCCESS};
use windows::Win32::System::Diagnostics::Etw::*;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// Present events are counted per process from the graphics runtimes' ETW providers,
/// the same source PresentMon uses. Nothing is injected into the game, so anti-cheat
/// software has nothing to object to. Real-time ETW sessions need administrator rights
/// (or membership in "Performance Log Users").
const DXGI_PROVIDER: GUID = GUID::from_u128(0xca11c036_0102_4a2d_a6ad_f03cfed5d3c9);
const D3D9_PROVIDER: GUID = GUID::from_u128(0x783aca0a_790e_4d7f_8451_aa850511c6b9);
const DXGI_PRESENT_START: u16 = 42;
const DXGI_PRESENT_MPO_START: u16 = 55;
const D3D9_PRESENT_START: u16 = 1;
const TRACE_LEVEL_INFORMATION: u8 = 4;

const SESSION_NAME: &str = "Featherlay-FPS";
const MAX_TIMESTAMPS: usize = 1024;

static TARGET_PID: AtomicU32 = AtomicU32::new(0);
static PRESENTS: Mutex<VecDeque<i64>> = Mutex::new(VecDeque::new());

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
                &[DXGI_PRESENT_START, DXGI_PRESENT_MPO_START],
            );
            enable_provider(session, &D3D9_PROVIDER, &[D3D9_PRESENT_START]);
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
        let presents = presents();
        let newest = *presents.back()?;
        let mut now = 0;
        unsafe {
            let _ = QueryPerformanceCounter(&mut now);
        }
        // ETW delivers buffers in batches, so allow some delivery delay before calling it a stall.
        if now - newest > self.qpc_frequency * 2 {
            return Some(0.0);
        }
        let window_start = newest - self.qpc_frequency;
        let in_window: Vec<i64> = presents
            .iter()
            .copied()
            .filter(|&t| t >= window_start)
            .collect();
        if in_window.len() < 2 {
            return None;
        }
        let span =
            (in_window[in_window.len() - 1] - in_window[0]) as f32 / self.qpc_frequency as f32;
        Some((in_window.len() - 1) as f32 / span)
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

fn presents() -> std::sync::MutexGuard<'static, VecDeque<i64>> {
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
    let is_present = (header.ProviderId == DXGI_PROVIDER
        && (id == DXGI_PRESENT_START || id == DXGI_PRESENT_MPO_START))
        || (header.ProviderId == D3D9_PROVIDER && id == D3D9_PRESENT_START);
    if !is_present {
        return;
    }
    let mut presents = presents();
    if presents.len() == MAX_TIMESTAMPS {
        presents.pop_front();
    }
    presents.push_back(header.TimeStamp);
}

unsafe fn enable_provider<const N: usize>(
    session: CONTROLTRACE_HANDLE,
    provider: &GUID,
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
            0,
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
                0,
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
