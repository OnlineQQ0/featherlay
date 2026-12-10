use std::collections::HashMap;
use std::ffi::c_void;

use windows::core::{s, w};
use windows::Win32::Foundation::{FreeLibrary, FILETIME, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Performance::*;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::GetSystemTimes;

#[derive(Default, Clone, Copy)]
pub struct Snapshot {
    pub cpu_percent: Option<f32>,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub gpu_percent: Option<f32>,
    pub gpu_temperature: Option<u32>,
    pub vram_used_gb: Option<f32>,
    pub vram_total_gb: Option<f32>,
}

/// Sampled once per second while the HUD is visible and dropped when it is hidden,
/// so the counters cost nothing in the background.
pub struct SystemStats {
    previous_cpu: Option<CpuTimes>,
    gpu: GpuSource,
}

enum GpuSource {
    Nvml(Nvml),
    Pdh(PdhGpu),
    Unavailable,
}

impl SystemStats {
    pub fn new() -> Self {
        // NVML is a direct driver query; the PDH "GPU Engine" counter enumerates every engine of
        // every process and is several times more expensive, so it is only the fallback.
        let gpu = match Nvml::load() {
            Some(nvml) => GpuSource::Nvml(nvml),
            None => PdhGpu::open().map_or(GpuSource::Unavailable, GpuSource::Pdh),
        };
        Self {
            previous_cpu: CpuTimes::read(),
            gpu,
        }
    }

    pub fn sample(&mut self) -> Snapshot {
        let mut snapshot = Snapshot::default();

        if let Some(current) = CpuTimes::read() {
            if let Some(previous) = self.previous_cpu {
                snapshot.cpu_percent = current.usage_since(&previous);
            }
            self.previous_cpu = Some(current);
        }

        let mut memory = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if unsafe { GlobalMemoryStatusEx(&mut memory) }.is_ok() {
            snapshot.ram_total_gb = gigabytes(memory.ullTotalPhys);
            snapshot.ram_used_gb = gigabytes(memory.ullTotalPhys - memory.ullAvailPhys);
        }

        match &mut self.gpu {
            GpuSource::Nvml(nvml) => nvml.sample(&mut snapshot),
            GpuSource::Pdh(pdh) => snapshot.gpu_percent = pdh.busiest_adapter_percent(),
            GpuSource::Unavailable => {}
        }
        snapshot
    }
}

fn gigabytes(bytes: u64) -> f32 {
    bytes as f32 / (1024.0 * 1024.0 * 1024.0)
}

#[derive(Clone, Copy)]
struct CpuTimes {
    idle: u64,
    busy_and_idle: u64,
}

impl CpuTimes {
    fn read() -> Option<Self> {
        let (mut idle, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()? };
        let ticks =
            |time: FILETIME| ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64;
        // Kernel time already includes idle time.
        Some(Self {
            idle: ticks(idle),
            busy_and_idle: ticks(kernel) + ticks(user),
        })
    }

    fn usage_since(&self, previous: &CpuTimes) -> Option<f32> {
        let total = self.busy_and_idle.checked_sub(previous.busy_and_idle)?;
        let idle = self.idle.checked_sub(previous.idle)?;
        if total == 0 {
            return None;
        }
        Some((1.0 - idle as f32 / total as f32).clamp(0.0, 1.0) * 100.0)
    }
}

#[repr(C)]
#[derive(Default)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
#[derive(Default)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

type NvmlInit = unsafe extern "C" fn() -> i32;
type NvmlDeviceByIndex = unsafe extern "C" fn(u32, *mut *mut c_void) -> i32;
type NvmlUtilizationRates = unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> i32;
type NvmlTemperature = unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32;
type NvmlMemoryInfo = unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> i32;

const NVML_SUCCESS: i32 = 0;
const NVML_TEMPERATURE_GPU: u32 = 0;

/// NVIDIA management library, loaded at runtime so the binary still starts on AMD/Intel systems.
struct Nvml {
    library: HMODULE,
    device: *mut c_void,
    utilization: NvmlUtilizationRates,
    temperature: NvmlTemperature,
    memory: NvmlMemoryInfo,
    shutdown: NvmlInit,
}

impl Nvml {
    fn load() -> Option<Self> {
        unsafe {
            let library = LoadLibraryW(w!("nvml.dll"))
                .or_else(|_| {
                    LoadLibraryW(w!("C:\\Program Files\\NVIDIA Corporation\\NVSMI\\nvml.dll"))
                })
                .ok()?;
            let nvml = Self::bind(library);
            if nvml.is_none() {
                let _ = FreeLibrary(library);
            }
            nvml
        }
    }

    unsafe fn bind(library: HMODULE) -> Option<Self> {
        // SAFETY: the transmuted signatures match the documented NVML C API.
        unsafe {
            let init: NvmlInit = std::mem::transmute(GetProcAddress(library, s!("nvmlInit_v2"))?);
            let device_by_index: NvmlDeviceByIndex = std::mem::transmute(GetProcAddress(
                library,
                s!("nvmlDeviceGetHandleByIndex_v2"),
            )?);
            let utilization: NvmlUtilizationRates = std::mem::transmute(GetProcAddress(
                library,
                s!("nvmlDeviceGetUtilizationRates"),
            )?);
            let temperature: NvmlTemperature =
                std::mem::transmute(GetProcAddress(library, s!("nvmlDeviceGetTemperature"))?);
            let memory: NvmlMemoryInfo =
                std::mem::transmute(GetProcAddress(library, s!("nvmlDeviceGetMemoryInfo"))?);
            let shutdown: NvmlInit =
                std::mem::transmute(GetProcAddress(library, s!("nvmlShutdown"))?);

            if init() != NVML_SUCCESS {
                return None;
            }
            let mut device = std::ptr::null_mut();
            if device_by_index(0, &mut device) != NVML_SUCCESS {
                shutdown();
                return None;
            }
            Some(Self {
                library,
                device,
                utilization,
                temperature,
                memory,
                shutdown,
            })
        }
    }

    fn sample(&self, snapshot: &mut Snapshot) {
        unsafe {
            let mut utilization = NvmlUtilization::default();
            if (self.utilization)(self.device, &mut utilization) == NVML_SUCCESS {
                snapshot.gpu_percent = Some(utilization.gpu as f32);
            }
            let mut temperature = 0;
            if (self.temperature)(self.device, NVML_TEMPERATURE_GPU, &mut temperature)
                == NVML_SUCCESS
            {
                snapshot.gpu_temperature = Some(temperature);
            }
            let mut memory = NvmlMemory::default();
            if (self.memory)(self.device, &mut memory) == NVML_SUCCESS {
                snapshot.vram_used_gb = Some(gigabytes(memory.used));
                snapshot.vram_total_gb = Some(gigabytes(memory.total));
            }
        }
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        unsafe {
            (self.shutdown)();
            let _ = FreeLibrary(self.library);
        }
    }
}

struct PdhGpu {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    buffer: Vec<u8>,
}

impl PdhGpu {
    fn open() -> Option<Self> {
        unsafe {
            let mut query = PDH_HQUERY::default();
            if PdhOpenQueryW(None, 0, &mut query) != 0 {
                return None;
            }
            let mut counter = PDH_HCOUNTER::default();
            if PdhAddEnglishCounterW(
                query,
                w!("\\GPU Engine(*engtype_3D)\\Utilization Percentage"),
                0,
                &mut counter,
            ) != 0
            {
                PdhCloseQuery(query);
                return None;
            }
            PdhCollectQueryData(query);
            Some(Self {
                query,
                counter,
                buffer: Vec::new(),
            })
        }
    }

    /// Sums 3D engine load of all processes per adapter and reports the busiest adapter,
    /// which is what a game on a hybrid laptop is running on.
    fn busiest_adapter_percent(&mut self) -> Option<f32> {
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return None;
            }
            let mut size = 0;
            let mut count = 0;
            let status = PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                None,
            );
            if status != PDH_MORE_DATA {
                return None;
            }
            self.buffer.resize(size as usize, 0);
            let items = self.buffer.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
            if PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                Some(items),
            ) != 0
            {
                return None;
            }
            // SAFETY: PDH filled `count` items at the start of the buffer it asked us to allocate.
            let items = std::slice::from_raw_parts(items, count as usize);

            let mut per_adapter: HashMap<String, f64> = HashMap::new();
            for item in items {
                let name = item.szName.to_string().unwrap_or_default();
                *per_adapter
                    .entry(adapter_key(&name).to_string())
                    .or_default() += item.FmtValue.Anonymous.doubleValue;
            }
            per_adapter
                .values()
                .copied()
                .reduce(f64::max)
                .map(|percent| percent.min(100.0) as f32)
        }
    }
}

impl Drop for PdhGpu {
    fn drop(&mut self) {
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}

/// "pid_1234_luid_0x00000000_0x0000D1C2_phys_0_eng_0_engtype_3D" -> "luid_0x00000000_0x0000D1C2_phys_0"
fn adapter_key(instance: &str) -> &str {
    let start = instance.find("luid_").unwrap_or(0);
    let end = instance.find("_eng_").unwrap_or(instance.len());
    &instance[start..end.max(start)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_key_strips_process_and_engine() {
        assert_eq!(
            adapter_key("pid_1234_luid_0x00000000_0x0000D1C2_phys_0_eng_0_engtype_3D"),
            "luid_0x00000000_0x0000D1C2_phys_0"
        );
    }

    #[test]
    fn cpu_usage_is_share_of_non_idle_time() {
        let before = CpuTimes {
            idle: 100,
            busy_and_idle: 200,
        };
        let after = CpuTimes {
            idle: 175,
            busy_and_idle: 300,
        };
        assert_eq!(after.usage_since(&before), Some(25.0));
    }
}
