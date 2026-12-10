use windows::core::Result;

use crate::config::{Corner, HudStyle};
use crate::ui::{self, Canvas, Font, LayeredWindow, Painter};

pub struct Reading {
    pub label: &'static str,
    pub value: String,
}

/// Where on which monitor a window goes. `monitor` is (left, top, right, bottom) in pixels.
#[derive(Clone, Copy)]
pub struct Placement {
    pub monitor: (i32, i32, i32, i32),
    pub scale: f32,
    pub corner: Corner,
}

impl Placement {
    fn origin(&self, width: f32, height: f32) -> (i32, i32) {
        let margin = (12.0 * self.scale) as i32;
        let (width, height) = (width.ceil() as i32, height.ceil() as i32);
        let (left, top, right, bottom) = self.monitor;
        match self.corner {
            Corner::TopLeft => (left + margin, top + margin),
            Corner::TopRight => (right - margin - width, top + margin),
            Corner::BottomLeft => (left + margin, bottom - margin - height),
            Corner::BottomRight => (right - margin - width, bottom - margin - height),
        }
    }
}

const HUD_SIZE: f32 = 11.0;
const SMALL_SIZE: f32 = 10.0;
const BIG_SIZE: f32 = 22.0;

pub fn draw_hud(
    painter: &mut Painter,
    window: &mut LayeredWindow,
    placement: Placement,
    style: HudStyle,
    readings: &[Reading],
) -> Result<()> {
    match style {
        HudStyle::BigFps
            if readings
                .first()
                .is_some_and(|reading| reading.label == "FPS") =>
        {
            draw_big_fps(painter, window, placement, readings)
        }
        HudStyle::Text | HudStyle::BigFps => draw_text(painter, window, placement, readings),
        HudStyle::Line => draw_line(painter, window, placement, readings),
        HudStyle::Column => draw_column(painter, window, placement, readings),
    }
}

fn widest(
    painter: &Painter,
    texts: impl Iterator<Item = impl AsRef<str>>,
    format: &windows::Win32::Graphics::DirectWrite::IDWriteTextFormat,
) -> f32 {
    texts
        .map(|text| painter.text_width(text.as_ref(), format))
        .fold(0.0, f32::max)
}

/// A: labels and values with a text shadow and no backdrop at all.
fn draw_text(
    painter: &mut Painter,
    window: &mut LayeredWindow,
    placement: Placement,
    readings: &[Reading],
) -> Result<()> {
    let scale = placement.scale;
    let font = painter.font(Font::mono(HUD_SIZE), scale)?;
    let gap = painter.text_width(" ", &font);
    let label_width = widest(painter, readings.iter().map(|r| r.label), &font) + gap;
    let value_width = widest(painter, readings.iter().map(|r| r.value.as_str()), &font);
    let row = 15.0 * scale;
    let width = label_width + value_width + 2.0;
    let height = row * readings.len() as f32 + 2.0;
    let (x, y) = placement.origin(width, height);

    window.present(
        x,
        y,
        width.ceil() as i32,
        height.ceil() as i32,
        |canvas: &Canvas| {
            for (index, reading) in readings.iter().enumerate() {
                let top = row * index as f32;
                canvas.text_shadowed(
                    reading.label,
                    &font,
                    [0.0, top, label_width, top + row],
                    ui::HUD_LABEL,
                );
                canvas.text_shadowed(
                    &reading.value,
                    &font,
                    [label_width, top, width, top + row],
                    ui::HUD_VALUE,
                );
            }
        },
    )
}

/// B: one thin strip with a barely visible backdrop.
fn draw_line(
    painter: &mut Painter,
    window: &mut LayeredWindow,
    placement: Placement,
    readings: &[Reading],
) -> Result<()> {
    let scale = placement.scale;
    let font = painter.font(Font::mono(HUD_SIZE), scale)?;
    let space = painter.text_width(" ", &font);
    let segment_gap = space * 2.0;
    let segments: Vec<(f32, f32)> = readings
        .iter()
        .map(|reading| {
            (
                painter.text_width(reading.label, &font),
                painter.text_width(&reading.value, &font),
            )
        })
        .collect();
    let pad_x = 8.0 * scale;
    let content: f32 = segments
        .iter()
        .map(|(label, value)| label + space + value)
        .sum::<f32>()
        + segment_gap * segments.len().saturating_sub(1) as f32;
    let width = content + pad_x * 2.0;
    let height = 20.0 * scale;
    let (x, y) = placement.origin(width, height);

    window.present(
        x,
        y,
        width.ceil() as i32,
        height.ceil() as i32,
        |canvas: &Canvas| {
            canvas.rounded(0.0, 0.0, width, height, 4.0 * scale, ui::HUD_BACKDROP_FAINT);
            let mut left = pad_x;
            for (reading, (label_width, value_width)) in readings.iter().zip(&segments) {
                canvas.text_shadowed(
                    reading.label,
                    &font,
                    [left, 0.0, left + label_width + 1.0, height],
                    ui::HUD_LABEL,
                );
                left += label_width + space;
                canvas.text_shadowed(
                    &reading.value,
                    &font,
                    [left, 0.0, left + value_width + 1.0, height],
                    ui::HUD_VALUE,
                );
                left += value_width + segment_gap;
            }
        },
    )
}

/// C: narrow translucent column with right-aligned values.
fn draw_column(
    painter: &mut Painter,
    window: &mut LayeredWindow,
    placement: Placement,
    readings: &[Reading],
) -> Result<()> {
    let scale = placement.scale;
    let label_font = painter.font(Font::mono(HUD_SIZE), scale)?;
    let value_font = painter.font(Font::mono(HUD_SIZE).right(), scale)?;
    let label_width = widest(painter, readings.iter().map(|r| r.label), &label_font);
    let value_width = widest(
        painter,
        readings.iter().map(|r| r.value.as_str()),
        &label_font,
    );
    let (pad_x, pad_y, gap, row) = (9.0 * scale, 6.0 * scale, 14.0 * scale, 15.0 * scale);
    let width = pad_x * 2.0 + label_width + gap + value_width;
    let height = pad_y * 2.0 + row * readings.len() as f32;
    let (x, y) = placement.origin(width, height);

    window.present(
        x,
        y,
        width.ceil() as i32,
        height.ceil() as i32,
        |canvas: &Canvas| {
            canvas.rounded(0.0, 0.0, width, height, 5.0 * scale, ui::HUD_BACKDROP);
            for (index, reading) in readings.iter().enumerate() {
                let top = pad_y + row * index as f32;
                canvas.text_shadowed(
                    reading.label,
                    &label_font,
                    [pad_x, top, width - pad_x, top + row],
                    ui::HUD_LABEL,
                );
                canvas.text_shadowed(
                    &reading.value,
                    &value_font,
                    [pad_x, top, width - pad_x, top + row],
                    ui::HUD_VALUE,
                );
            }
        },
    )
}

/// D: large FPS number, everything else in one small line below it.
fn draw_big_fps(
    painter: &mut Painter,
    window: &mut LayeredWindow,
    placement: Placement,
    readings: &[Reading],
) -> Result<()> {
    let scale = placement.scale;
    let big = painter.font(Font::mono(BIG_SIZE).bold(), scale)?;
    let small = painter.font(Font::mono(SMALL_SIZE), scale)?;
    let (fps, rest) = readings.split_first().expect("caller checked FPS is first");
    let fps_width = painter.text_width(&fps.value, &big);
    let unit = " fps";
    let unit_width = painter.text_width(unit, &small);
    let details: Vec<(String, f32, f32)> = rest
        .iter()
        .map(|reading| {
            let label = format!("{} ", reading.label.to_lowercase());
            let label_width = painter.text_width(&label, &small);
            let value_width = painter.text_width(&reading.value, &small);
            (label, label_width, value_width)
        })
        .collect();
    let space = painter.text_width("  ", &small);
    let details_width: f32 = details
        .iter()
        .map(|(_, label, value)| label + value + space)
        .sum();
    let big_row = 26.0 * scale;
    let small_row = if rest.is_empty() { 0.0 } else { 14.0 * scale };
    let width = (fps_width + unit_width).max(details_width) + 2.0;
    let height = big_row + small_row + 2.0;
    let (x, y) = placement.origin(width, height);

    window.present(
        x,
        y,
        width.ceil() as i32,
        height.ceil() as i32,
        |canvas: &Canvas| {
            canvas.text_shadowed(
                &fps.value,
                &big,
                [0.0, 0.0, fps_width + 1.0, big_row],
                ui::HUD_VALUE,
            );
            canvas.text_shadowed(
                unit,
                &small,
                [fps_width, 4.0 * scale, width, big_row],
                ui::HUD_LABEL,
            );
            let mut left = 0.0;
            for ((label, label_width, value_width), reading) in details.iter().zip(rest) {
                canvas.text_shadowed(
                    label,
                    &small,
                    [left, big_row, left + label_width + 1.0, big_row + small_row],
                    ui::HUD_LABEL,
                );
                left += label_width;
                canvas.text_shadowed(
                    &reading.value,
                    &small,
                    [left, big_row, left + value_width + 1.0, big_row + small_row],
                    ui::HUD_VALUE,
                );
                left += value_width + space;
            }
        },
    )
}

/// Recording timer and short-lived messages: a small separate window, so they never
/// resize or cover the performance readout.
pub fn draw_notice(
    painter: &mut Painter,
    window: &mut LayeredWindow,
    placement: Placement,
    recording: Option<&str>,
    toast: Option<&str>,
) -> Result<()> {
    let scale = placement.scale;
    let timer_font = painter.font(Font::mono(HUD_SIZE), scale)?;
    let toast_font = painter.font(Font::ui(12.0), scale)?;
    let dot = 3.5 * scale;
    let timer_row = if recording.is_some() {
        18.0 * scale
    } else {
        0.0
    };
    let toast_row = if toast.is_some() { 26.0 * scale } else { 0.0 };
    let pad_x = 10.0 * scale;
    let timer_width = recording.map_or(0.0, |text| {
        painter.text_width(text, &timer_font) + dot * 2.0 + 6.0 * scale
    });
    let toast_width = toast.map_or(0.0, |text| {
        painter.text_width(text, &toast_font) + pad_x * 2.0
    });
    let width = timer_width.max(toast_width) + 2.0;
    let height = timer_row
        + toast_row
        + if timer_row > 0.0 && toast_row > 0.0 {
            4.0 * scale
        } else {
            0.0
        };
    let (x, y) = placement.origin(width, height);
    let right_aligned = matches!(placement.corner, Corner::TopRight | Corner::BottomRight);

    window.present(
        x,
        y,
        width.ceil() as i32,
        height.ceil() as i32,
        |canvas: &Canvas| {
            let mut top = 0.0;
            if let Some(text) = recording {
                let left = if right_aligned {
                    width - timer_width
                } else {
                    0.0
                };
                canvas.dot(left + dot, top + timer_row / 2.0, dot, ui::RECORDING);
                canvas.text_shadowed(
                    text,
                    &timer_font,
                    [left + dot * 2.0 + 5.0 * scale, top, width, top + timer_row],
                    ui::HUD_VALUE,
                );
                top += timer_row + 4.0 * scale;
            }
            if let Some(text) = toast {
                let left = if right_aligned {
                    width - toast_width
                } else {
                    0.0
                };
                canvas.rounded(
                    left,
                    top,
                    left + toast_width,
                    top + toast_row,
                    6.0 * scale,
                    ui::PANEL,
                );
                canvas.text(
                    text,
                    &toast_font,
                    [left + pad_x, top, left + toast_width, top + toast_row],
                    ui::TEXT,
                );
            }
        },
    )
}
