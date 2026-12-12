use std::path::Path;
use std::time::{Duration, Instant};

use windows::core::{Interface, Result, HSTRING};
use windows::Win32::Foundation::{E_FAIL, GENERIC_WRITE, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

/// Desktop Duplication of one monitor. Frames stay on the GPU that drives the monitor,
/// which on hybrid laptops is usually the integrated one.
pub struct Duplicator {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    last_reconnect_attempt: Instant,
    pub width: u32,
    pub height: u32,
}

impl Duplicator {
    pub fn for_monitor(monitor: HMONITOR) -> Result<Self> {
        let (adapter, output) = find_output(monitor)?;
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device = device.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let context = context.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        // The encoder pipeline touches the immediate context from Media Foundation worker threads.
        unsafe {
            let _ = device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
        }

        let duplication = duplicate_with_retry(&output, &device)?;
        let desc = unsafe { duplication.GetDesc() };
        Ok(Self {
            device,
            context,
            output,
            duplication: Some(duplication),
            last_reconnect_attempt: Instant::now(),
            width: desc.ModeDesc.Width,
            height: desc.ModeDesc.Height,
        })
    }

    /// Copies the newest desktop image into `target` if the screen changed since the last call.
    /// Returns `Ok(false)` when nothing new was presented or the duplication is being re-created
    /// (mode switch, UAC prompt, exclusive fullscreen transition). After a reconnect `width` and
    /// `height` may differ: callers compare them before using `target`.
    pub fn acquire(&mut self, timeout_ms: u32, target: &ID3D11Texture2D) -> Result<bool> {
        let Some(duplication) = &self.duplication else {
            self.try_reconnect();
            return Ok(false);
        };

        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        if let Err(error) =
            unsafe { duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) }
        {
            return match error.code() {
                DXGI_ERROR_WAIT_TIMEOUT => Ok(false),
                DXGI_ERROR_ACCESS_LOST | DXGI_ERROR_INVALID_CALL => {
                    self.duplication = None;
                    self.try_reconnect();
                    Ok(false)
                }
                _ => Err(error),
            };
        }

        let presented = info.LastPresentTime != 0;
        if presented {
            if let Some(resource) = resource {
                let frame: ID3D11Texture2D = resource.cast()?;
                unsafe { self.context.CopyResource(target, &frame) };
            }
        }
        unsafe { duplication.ReleaseFrame()? };
        Ok(presented)
    }

    fn try_reconnect(&mut self) {
        if self.last_reconnect_attempt.elapsed() < Duration::from_millis(500) {
            return;
        }
        self.last_reconnect_attempt = Instant::now();
        let Ok(duplication) = (unsafe { self.output.DuplicateOutput(&self.device) }) else {
            return;
        };
        let desc = unsafe { duplication.GetDesc() };
        self.width = desc.ModeDesc.Width;
        self.height = desc.ModeDesc.Height;
        self.duplication = Some(duplication);
    }

    pub fn create_frame_texture(&self) -> Result<ID3D11Texture2D> {
        create_texture(
            &self.device,
            self.width,
            self.height,
            D3D11_USAGE_DEFAULT,
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
            0,
        )
    }

    /// Reads a texture back to the CPU as tightly packed BGRA rows.
    pub fn read_pixels(&self, texture: &ID3D11Texture2D) -> Result<Vec<u8>> {
        let staging = create_texture(
            &self.device,
            self.width,
            self.height,
            D3D11_USAGE_STAGING,
            0,
            D3D11_CPU_ACCESS_READ.0 as u32,
        )?;
        let row_bytes = self.width as usize * 4;
        let mut pixels = vec![0u8; row_bytes * self.height as usize];
        unsafe {
            self.context.CopyResource(&staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            for (row, chunk) in pixels.chunks_exact_mut(row_bytes).enumerate() {
                // SAFETY: the mapped staging texture holds `height` rows of `RowPitch` bytes,
                // and each row has at least `width * 4` valid bytes.
                let source = std::slice::from_raw_parts(
                    (mapped.pData as *const u8).add(row * mapped.RowPitch as usize),
                    row_bytes,
                );
                chunk.copy_from_slice(source);
            }
            self.context.Unmap(&staging, 0);
        }
        Ok(pixels)
    }
}

pub fn create_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    usage: D3D11_USAGE,
    bind: u32,
    cpu_access: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: cpu_access,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.ok_or_else(|| E_FAIL.into())
}

fn find_output(monitor: HMONITOR) -> Result<(IDXGIAdapter1, IDXGIOutput1)> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut fallback = None;
    for adapter_index in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_index) }) else {
            break;
        };
        for output_index in 0.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else {
                break;
            };
            let desc = unsafe { output.GetDesc()? };
            let output: IDXGIOutput1 = output.cast()?;
            if desc.Monitor == monitor {
                return Ok((adapter, output));
            }
            fallback.get_or_insert((adapter.clone(), output));
        }
    }
    fallback
        .ok_or_else(|| windows::core::Error::new(E_FAIL, "Не найден ни один монитор для захвата"))
}

/// DuplicateOutput fails transiently while another duplication of the same output is shutting down
/// or the desktop is switching modes, so give it a moment before reporting an error.
fn duplicate_with_retry(
    output: &IDXGIOutput1,
    device: &ID3D11Device,
) -> Result<IDXGIOutputDuplication> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match unsafe { output.DuplicateOutput(device) } {
            Ok(duplication) => return Ok(duplication),
            Err(error) if Instant::now() < deadline && error.code() != DXGI_ERROR_UNSUPPORTED => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(error),
        }
    }
}

pub fn save_png(path: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;

        let mut frame = None;
        let mut options = None;
        encoder.CreateNewFrame(&mut frame, &mut options)?;
        let frame = frame.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        frame.Initialize(options.as_ref())?;
        frame.SetSize(width, height)?;
        // The PNG encoder has no 32bppBGR and would quietly switch to 24bppBGR, reading our
        // 4-byte pixels as 3-byte ones. The desktop alpha is undefined anyway, so drop it here.
        let mut format = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut format)?;
        if format != GUID_WICPixelFormat24bppBGR {
            return Err(windows::core::Error::new(E_FAIL, "PNG без 24-битного BGR"));
        }
        frame.WritePixels(height, width * 3, &bgra_to_bgr(bgra))?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    Ok(())
}

fn bgra_to_bgr(bgra: &[u8]) -> Vec<u8> {
    bgra.chunks_exact(4)
        .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
        .collect()
}

/// One-off screenshot when no recording session is running.
pub fn grab_screenshot(monitor: HMONITOR, path: &Path) -> Result<()> {
    let mut duplicator = Duplicator::for_monitor(monitor)?;
    let target = duplicator.create_frame_texture()?;
    let deadline = Instant::now() + Duration::from_millis(1500);
    while !duplicator.acquire(100, &target)? {
        if Instant::now() > deadline {
            return Err(windows::core::Error::new(
                E_FAIL,
                "Экран не отдал ни одного кадра",
            ));
        }
    }
    let pixels = duplicator.read_pixels(&target)?;
    save_png(path, duplicator.width, duplicator.height, &pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_the_alpha_byte_of_every_pixel() {
        let bgra = [1, 2, 3, 255, 4, 5, 6, 0];
        assert_eq!(bgra_to_bgr(&bgra), [1, 2, 3, 4, 5, 6]);
    }
}
