use windows::core::{w, Result};
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};

pub const fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a,
    }
}

pub const PANEL: D2D1_COLOR_F = rgba(18, 19, 22, 0.96);
pub const PANEL_BORDER: D2D1_COLOR_F = rgba(255, 255, 255, 0.06);
pub const HOVER: D2D1_COLOR_F = rgba(255, 255, 255, 0.06);
pub const TEXT: D2D1_COLOR_F = rgba(236, 237, 240, 0.95);
pub const MUTED: D2D1_COLOR_F = rgba(160, 164, 172, 0.9);
pub const ON: D2D1_COLOR_F = rgba(140, 200, 152, 1.0);
pub const WARNING: D2D1_COLOR_F = rgba(222, 184, 110, 1.0);
pub const RECORDING: D2D1_COLOR_F = rgba(235, 87, 87, 1.0);
pub const HUD_VALUE: D2D1_COLOR_F = rgba(242, 242, 242, 0.95);
pub const HUD_LABEL: D2D1_COLOR_F = rgba(235, 235, 235, 0.62);
pub const HUD_BACKDROP: D2D1_COLOR_F = rgba(10, 12, 14, 0.35);
pub const HUD_BACKDROP_FAINT: D2D1_COLOR_F = rgba(0, 0, 0, 0.28);
const TEXT_SHADOW: D2D1_COLOR_F = rgba(0, 0, 0, 0.8);

#[derive(Clone, Copy, PartialEq)]
pub struct Font {
    mono: bool,
    size: f32,
    bold: bool,
    right: bool,
}

impl Font {
    pub const fn ui(size: f32) -> Self {
        Self {
            mono: false,
            size,
            bold: false,
            right: false,
        }
    }

    /// Monospaced digits keep the HUD from jittering as values change every second.
    pub const fn mono(size: f32) -> Self {
        Self {
            mono: true,
            size,
            bold: false,
            right: false,
        }
    }

    pub const fn bold(self) -> Self {
        Self { bold: true, ..self }
    }

    pub const fn right(self) -> Self {
        Self {
            right: true,
            ..self
        }
    }
}

/// Software Direct2D into a DIB, then UpdateLayeredWindow. Redraws happen at most once per
/// second (or on input in the menu), so a GPU device would only add idle memory and wake-ups.
pub struct Painter {
    factory: ID2D1Factory,
    dwrite: IDWriteFactory,
    fonts: Vec<(Font, f32, IDWriteTextFormat)>,
}

impl Painter {
    pub fn new() -> Result<Self> {
        unsafe {
            Ok(Self {
                factory: D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?,
                dwrite: DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?,
                fonts: Vec::new(),
            })
        }
    }

    pub fn font(&mut self, font: Font, scale: f32) -> Result<IDWriteTextFormat> {
        if let Some((_, _, format)) = self
            .fonts
            .iter()
            .find(|(f, s, _)| *f == font && *s == scale)
        {
            return Ok(format.clone());
        }
        let format = unsafe {
            let format = self.dwrite.CreateTextFormat(
                if font.mono {
                    w!("Consolas")
                } else {
                    w!("Segoe UI")
                },
                None::<&IDWriteFontCollection>,
                if font.bold {
                    DWRITE_FONT_WEIGHT_SEMI_BOLD
                } else {
                    DWRITE_FONT_WEIGHT_NORMAL
                },
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font.size * scale,
                w!("ru-ru"),
            )?;
            format.SetTextAlignment(if font.right {
                DWRITE_TEXT_ALIGNMENT_TRAILING
            } else {
                DWRITE_TEXT_ALIGNMENT_LEADING
            })?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            format
        };
        self.fonts.push((font, scale, format.clone()));
        Ok(format)
    }

    pub fn text_width(&self, text: &str, format: &IDWriteTextFormat) -> f32 {
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let Ok(layout) = self
                .dwrite
                .CreateTextLayout(&wide, format, f32::MAX, f32::MAX)
            else {
                return 0.0;
            };
            let mut metrics = DWRITE_TEXT_METRICS::default();
            match layout.GetMetrics(&mut metrics) {
                Ok(()) => metrics.widthIncludingTrailingWhitespace,
                Err(_) => 0.0,
            }
        }
    }

    pub fn window(&self, hwnd: HWND) -> Result<LayeredWindow> {
        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_GDI_COMPATIBLE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let target = unsafe { self.factory.CreateDCRenderTarget(&properties)? };
        unsafe { target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE) };
        Ok(LayeredWindow {
            hwnd,
            target,
            dc: unsafe { CreateCompatibleDC(None) },
            bitmap: None,
            previous: HGDIOBJ::default(),
            width: 0,
            height: 0,
        })
    }
}

pub struct LayeredWindow {
    pub hwnd: HWND,
    target: ID2D1DCRenderTarget,
    dc: HDC,
    bitmap: Option<HBITMAP>,
    previous: HGDIOBJ,
    width: i32,
    height: i32,
}

impl LayeredWindow {
    pub fn present(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        draw: impl FnOnce(&Canvas),
    ) -> Result<()> {
        if (width, height) != (self.width, self.height) || self.bitmap.is_none() {
            self.resize(width, height)?;
        }
        unsafe {
            self.target.BindDC(
                self.dc,
                &RECT {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: height,
                },
            )?;
            self.target.BeginDraw();
            self.target.Clear(Some(&rgba(0, 0, 0, 0.0)));
            draw(&Canvas {
                target: &self.target,
            });
            self.target.EndDraw(None, None)?;

            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&POINT { x, y }),
                Some(&SIZE {
                    cx: width,
                    cy: height,
                }),
                Some(self.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
        }
    }

    fn resize(&mut self, width: i32, height: i32) -> Result<()> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let mut bits = std::ptr::null_mut();
            let bitmap =
                CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let previous = SelectObject(self.dc, bitmap.into());
            if let Some(old) = self.bitmap.replace(bitmap) {
                let _ = DeleteObject(old.into());
            } else {
                self.previous = previous;
            }
        }
        self.width = width;
        self.height = height;
        Ok(())
    }
}

impl Drop for LayeredWindow {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            if let Some(bitmap) = self.bitmap.take() {
                let _ = DeleteObject(bitmap.into());
            }
            let _ = DeleteDC(self.dc);
        }
    }
}

pub struct Canvas<'a> {
    target: &'a ID2D1DCRenderTarget,
}

impl Canvas<'_> {
    pub fn rounded(
        &self,
        left: f32,
        top: f32,
        right: f32,
        bottom: f32,
        radius: f32,
        fill: D2D1_COLOR_F,
    ) {
        unsafe {
            let Ok(brush) = self.target.CreateSolidColorBrush(&fill, None) else {
                return;
            };
            let rect = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left,
                    top,
                    right,
                    bottom,
                },
                radiusX: radius,
                radiusY: radius,
            };
            self.target.FillRoundedRectangle(&rect, &brush);
        }
    }

    pub fn outline(
        &self,
        left: f32,
        top: f32,
        right: f32,
        bottom: f32,
        radius: f32,
        stroke: D2D1_COLOR_F,
    ) {
        unsafe {
            let Ok(brush) = self.target.CreateSolidColorBrush(&stroke, None) else {
                return;
            };
            let rect = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: left + 0.5,
                    top: top + 0.5,
                    right: right - 0.5,
                    bottom: bottom - 0.5,
                },
                radiusX: radius,
                radiusY: radius,
            };
            self.target.DrawRoundedRectangle(&rect, &brush, 1.0, None);
        }
    }

    pub fn dot(&self, x: f32, y: f32, radius: f32, fill: D2D1_COLOR_F) {
        unsafe {
            let Ok(brush) = self.target.CreateSolidColorBrush(&fill, None) else {
                return;
            };
            let ellipse = D2D1_ELLIPSE {
                point: windows_numerics::Vector2 { X: x, Y: y },
                radiusX: radius,
                radiusY: radius,
            };
            self.target.FillEllipse(&ellipse, &brush);
        }
    }

    /// Text that stays readable over any game scene without a backdrop.
    pub fn text_shadowed(
        &self,
        text: &str,
        format: &IDWriteTextFormat,
        area: [f32; 4],
        color: D2D1_COLOR_F,
    ) {
        let [left, top, right, bottom] = area;
        self.text(
            text,
            format,
            [left + 1.0, top + 1.0, right + 1.0, bottom + 1.0],
            TEXT_SHADOW,
        );
        self.text(text, format, area, color);
    }

    /// `area` is `[left, top, right, bottom]`.
    pub fn text(
        &self,
        text: &str,
        format: &IDWriteTextFormat,
        area: [f32; 4],
        color: D2D1_COLOR_F,
    ) {
        let [left, top, right, bottom] = area;
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let Ok(brush) = self.target.CreateSolidColorBrush(&color, None) else {
                return;
            };
            self.target.DrawText(
                &wide,
                format,
                &D2D_RECT_F {
                    left,
                    top,
                    right,
                    bottom,
                },
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}
