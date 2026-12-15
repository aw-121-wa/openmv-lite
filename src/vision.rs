use crate::state::FrameData;
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use serde::Serialize;

/// Minimal 3x5 bitmap font glyphs for crisp coordinate ticks & burst timestamps.
fn glyph_3x5(ch: char) -> [u8; 5] {
    match ch {
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        '2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        '3' => [0b111, 0b001, 0b111, 0b001, 0b111],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        '6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b010, 0b010, 0b010],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        '#' => [0b101, 0b111, 0b101, 0b111, 0b101],
        '+' => [0b000, 0b010, 0b111, 0b010, 0b000],
        '-' => [0b000, 0b000, 0b111, 0b000, 0b000],
        'm' => [0b000, 0b101, 0b111, 0b101, 0b101],
        's' => [0b000, 0b011, 0b010, 0b001, 0b110],
        _ => [0, 0, 0, 0, 0],
    }
}

#[inline]
fn blend_pixel(rgb: &mut [u8], w: u32, h: u32, x: u32, y: u32, color: [u8; 3], alpha: f32) {
    if x >= w || y >= h {
        return;
    }
    let idx = (y as usize * w as usize + x as usize) * 3;
    if idx + 2 >= rgb.len() {
        return;
    }
    let inv = 1.0 - alpha;
    rgb[idx] = (rgb[idx] as f32 * inv + color[0] as f32 * alpha) as u8;
    rgb[idx + 1] = (rgb[idx + 1] as f32 * inv + color[1] as f32 * alpha) as u8;
    rgb[idx + 2] = (rgb[idx + 2] as f32 * inv + color[2] as f32 * alpha) as u8;
}

pub fn draw_label(rgb: &mut [u8], w: u32, h: u32, x: u32, y: u32, text: &str, fg: [u8; 3]) {
    let char_count = text.chars().count() as u32;
    if char_count == 0 {
        return;
    }
    let box_w = char_count * 4 + 2;
    let box_h = 7;

    // Dark translucent pill background for crisp legibility on any scene
    for dy in 0..box_h {
        for dx in 0..box_w {
            blend_pixel(rgb, w, h, x + dx, y + dy, [10, 12, 16], 0.72);
        }
    }

    let mut cx = x + 1;
    for ch in text.chars() {
        let rows = glyph_3x5(ch);
        for (ry, row_bits) in rows.iter().enumerate() {
            for rx in 0..3u32 {
                if (row_bits & (1 << (2 - rx))) != 0 {
                    blend_pixel(rgb, w, h, cx + rx, y + 1 + ry as u32, fg, 1.0);
                }
            }
        }
        cx += 4;
    }
}

/// Draw a semi-transparent pixel coordinate grid with numeric ticks (`0, 40, 80...`)
/// so AI vision models can read exact pixel coordinates for `GET /lab` and `roi=(x,y,w,h)`.
pub fn draw_grid_overlay(rgb: &[u8], width: u32, height: u32, step_override: Option<u32>) -> Vec<u8> {
    let mut out = rgb.to_vec();
    if width == 0 || height == 0 {
        return out;
    }

    let step = step_override
        .unwrap_or_else(|| if width <= 400 { 40 } else { 80 })
        .clamp(16, 200);

    let line_color = [60, 230, 180];
    let text_color = [245, 255, 245];

    // Vertical grid lines + top X ticks
    let mut x = step;
    while x < width {
        for y in 0..height {
            blend_pixel(&mut out, width, height, x, y, line_color, 0.35);
        }
        let label = x.to_string();
        let lx = x.saturating_sub(1).min(width.saturating_sub(18));
        draw_label(&mut out, width, height, lx, 1, &label, text_color);
        x += step;
    }

    // Horizontal grid lines + left Y ticks
    let mut y = step;
    while y < height {
        for x in 0..width {
            blend_pixel(&mut out, width, height, x, y, line_color, 0.35);
        }
        let label = y.to_string();
        let ly = y.saturating_sub(1).min(height.saturating_sub(8));
        draw_label(&mut out, width, height, 1, ly, &label, text_color);
        y += step;
    }

    // Origin marker
    draw_label(&mut out, width, height, 1, 1, "0", text_color);

    out
}

/// Stitch multiple captured frames horizontally into a single comparison image
/// with `#1 +0ms`, `#2 +300ms` labels on each tile.
pub fn stitch_horizontal_burst(
    frames: &[(&FrameData, u64)],
    grid: bool,
    grid_step: Option<u32>,
) -> Result<(u32, u32, Vec<u8>), String> {
    if frames.is_empty() {
        return Err("no frames to stitch".to_owned());
    }

    let gap: u32 = 4;
    let total_w: u32 = frames
        .iter()
        .map(|(f, _)| f.width)
        .sum::<u32>()
        .saturating_add(gap * (frames.len().saturating_sub(1) as u32));
    let max_h: u32 = frames.iter().map(|(f, _)| f.height).max().unwrap_or(0);

    if total_w == 0 || max_h == 0 {
        return Err("empty frame dimensions".to_owned());
    }

    let mut canvas = vec![20u8; total_w as usize * max_h as usize * 3];
    let mut x_offset: u32 = 0;

    for (idx, (frame, elapsed_ms)) in frames.iter().enumerate() {
        let mut tile_rgb = if grid {
            draw_grid_overlay(&frame.rgb, frame.width, frame.height, grid_step)
        } else {
            frame.rgb.clone()
        };

        let tag = format!("#{} +{}ms", idx + 1, elapsed_ms);
        let label_y = if grid { 10 } else { 2 };
        draw_label(
            &mut tile_rgb,
            frame.width,
            frame.height,
            2,
            label_y,
            &tag,
            [255, 235, 110],
        );

        let fw = frame.width as usize;
        let fh = frame.height as usize;
        for row in 0..fh {
            let src_start = row * fw * 3;
            let src_end = src_start + fw * 3;
            if src_end > tile_rgb.len() {
                break;
            }
            let dst_start = (row * total_w as usize + x_offset as usize) * 3;
            let dst_end = dst_start + fw * 3;
            if dst_end <= canvas.len() {
                canvas[dst_start..dst_end].copy_from_slice(&tile_rgb[src_start..src_end]);
            }
        }

        x_offset += frame.width + gap;
    }

    Ok((total_w, max_h, canvas))
}

pub fn encode_rgb_to_jpeg(
    rgb: &[u8],
    width: u32,
    height: u32,
    quality: u8,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity((width * height / 4).max(4096) as usize);
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode(rgb, width, height, ExtendedColorType::Rgb8)
        .map_err(|e| format!("JPEG encode failed: {e}"))?;
    Ok(out)
}

/// Draw a 1px crisp rectangle outline on an RGB888 buffer.
pub fn draw_rect_outline(
    rgb: &mut [u8],
    w: u32,
    h: u32,
    x: u32,
    y: u32,
    rw: u32,
    rh: u32,
    color: [u8; 3],
) {
    if rw == 0 || rh == 0 || w == 0 || h == 0 {
        return;
    }
    let x1 = x.saturating_add(rw - 1).min(w - 1);
    let y1 = y.saturating_add(rh - 1).min(h - 1);
    let x0 = x.min(w - 1);
    let y0 = y.min(h - 1);
    for px in x0..=x1 {
        blend_pixel(rgb, w, h, px, y0, color, 1.0);
        blend_pixel(rgb, w, h, px, y1, color, 1.0);
    }
    for py in y0..=y1 {
        blend_pixel(rgb, w, h, x0, py, color, 1.0);
        blend_pixel(rgb, w, h, x1, py, color, 1.0);
    }
}

/// Draw a small crosshair marker at `(cx, cy)`.
pub fn draw_crosshair(rgb: &mut [u8], w: u32, h: u32, cx: u32, cy: u32, radius: u32, color: [u8; 3]) {
    for d in 0..=radius {
        blend_pixel(rgb, w, h, cx.saturating_add(d), cy, color, 1.0);
        blend_pixel(rgb, w, h, cx.saturating_sub(d), cy, color, 1.0);
        blend_pixel(rgb, w, h, cx, cy.saturating_add(d), color, 1.0);
        blend_pixel(rgb, w, h, cx, cy.saturating_sub(d), color, 1.0);
    }
}

/// Quantitative image quality & exposure/focus diagnostics for AI vision debugging.
#[derive(Clone, Debug, Serialize)]
pub struct ImageMetrics {
    pub width: u32,
    pub height: u32,
    pub frame_seq: u64,
    pub luma_mean: f32,
    pub luma_std: f32,
    pub overexposed_ratio: f32,
    pub underexposed_ratio: f32,
    pub sharpness_laplacian: f32,
    pub rgb_mean: [f32; 3],
    pub motion_diff_ratio: Option<f32>,
    pub warnings: Vec<String>,
}

/// Compute exposure, contrast, focus sharpness (Laplacian variance), and inter-frame motion metrics.
pub fn compute_image_metrics(frame: &FrameData, prev_frame: Option<&FrameData>) -> ImageMetrics {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let total = w.saturating_mul(h);
    if total == 0 || frame.rgb.len() < total * 3 {
        return ImageMetrics {
            width: frame.width,
            height: frame.height,
            frame_seq: frame.seq,
            luma_mean: 0.0,
            luma_std: 0.0,
            overexposed_ratio: 0.0,
            underexposed_ratio: 0.0,
            sharpness_laplacian: 0.0,
            rgb_mean: [0.0, 0.0, 0.0],
            motion_diff_ratio: None,
            warnings: vec!["empty_frame".to_owned()],
        };
    }

    let mut luma = vec![0u8; total];
    let mut r_sum: u64 = 0;
    let mut g_sum: u64 = 0;
    let mut b_sum: u64 = 0;
    let mut l_sum: f64 = 0.0;
    let mut l_sq_sum: f64 = 0.0;
    let mut over_cnt: usize = 0;
    let mut under_cnt: usize = 0;

    for i in 0..total {
        let idx = i * 3;
        let r = frame.rgb[idx];
        let g = frame.rgb[idx + 1];
        let b = frame.rgb[idx + 2];
        r_sum += r as u64;
        g_sum += g as u64;
        b_sum += b as u64;

        let y = (0.2126 * r as f64 + 0.7152 * g as f64 + 0.0722 * b as f64)
            .round()
            .clamp(0.0, 255.0) as u8;
        luma[i] = y;
        let yf = y as f64;
        l_sum += yf;
        l_sq_sum += yf * yf;
        if y >= 250 || (r >= 252 && g >= 252 && b >= 252) {
            over_cnt += 1;
        }
        if y <= 10 {
            under_cnt += 1;
        }
    }

    let n = total as f64;
    let luma_mean = l_sum / n;
    let luma_var = (l_sq_sum / n - luma_mean * luma_mean).max(0.0);
    let luma_std = luma_var.sqrt();
    let over_ratio = over_cnt as f64 / n;
    let under_ratio = under_cnt as f64 / n;

    // 3x3 discrete Laplacian variance for focus/sharpness estimation
    let mut lap_sum: f64 = 0.0;
    let mut lap_sq_sum: f64 = 0.0;
    let mut lap_cnt: usize = 0;
    if w >= 3 && h >= 3 {
        for y in 1..(h - 1) {
            let row = y * w;
            for x in 1..(w - 1) {
                let c = luma[row + x] as f64;
                let lap = luma[row - w + x] as f64
                    + luma[row + w + x] as f64
                    + luma[row + x - 1] as f64
                    + luma[row + x + 1] as f64
                    - 4.0 * c;
                lap_sum += lap;
                lap_sq_sum += lap * lap;
                lap_cnt += 1;
            }
        }
    }
    let sharpness = if lap_cnt > 0 {
        let ln = lap_cnt as f64;
        let lm = lap_sum / ln;
        (lap_sq_sum / ln - lm * lm).max(0.0)
    } else {
        0.0
    };

    // Inter-frame motion difference if previous frame has identical dimensions
    let motion_diff_ratio = prev_frame.and_then(|pf| {
        if pf.width == frame.width && pf.height == frame.height && pf.rgb.len() == frame.rgb.len() {
            let mut diff_sum: u64 = 0;
            for (a, b) in frame.rgb.iter().zip(pf.rgb.iter()) {
                diff_sum += a.abs_diff(*b) as u64;
            }
            let ratio = diff_sum as f64 / (frame.rgb.len() as f64 * 255.0);
            Some(((ratio * 10000.0).round() / 10000.0) as f32)
        } else {
            None
        }
    });

    let mut warnings = Vec::new();
    if over_ratio > 0.10 {
        warnings.push(format!(
            "overexposed ({:.1}% pixels clipped bright; lower exposure/gain)",
            over_ratio * 100.0
        ));
    }
    if under_ratio > 0.25 {
        warnings.push(format!(
            "underexposed ({:.1}% pixels dark; increase exposure/lighting)",
            under_ratio * 100.0
        ));
    }
    if luma_std < 18.0 {
        warnings.push("low_contrast (flat scene or lens cap on)".to_owned());
    }
    if sharpness < 25.0 {
        warnings.push("low_sharpness (possible defocus or motion blur)".to_owned());
    }

    let round1 = |v: f64| ((v * 10.0).round() / 10.0) as f32;
    let round4 = |v: f64| ((v * 10000.0).round() / 10000.0) as f32;

    ImageMetrics {
        width: frame.width,
        height: frame.height,
        frame_seq: frame.seq,
        luma_mean: round1(luma_mean),
        luma_std: round1(luma_std),
        overexposed_ratio: round4(over_ratio),
        underexposed_ratio: round4(under_ratio),
        sharpness_laplacian: round1(sharpness),
        rgb_mean: [
            round1(r_sum as f64 / n),
            round1(g_sum as f64 / n),
            round1(b_sum as f64 / n),
        ],
        motion_diff_ratio,
        warnings,
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FrameDiffReport {
    pub before: ImageMetrics,
    pub after: ImageMetrics,
    pub luma_delta: f32,
    pub sharpness_delta: f32,
    pub sharpness_pct_change: Option<f32>,
    pub overexposed_delta: f32,
    pub pixel_diff_ratio: Option<f32>,
}

/// Stitch `before` and `after` side-by-side and compute quantitative metric deltas.
pub fn compare_before_after_frames(
    before: &FrameData,
    after: &FrameData,
    grid: bool,
) -> Result<(FrameDiffReport, u32, u32, Vec<u8>), String> {
    let m_before = compute_image_metrics(before, None);
    let m_after = compute_image_metrics(after, Some(before));

    let round1 = |v: f32| (v * 10.0).round() / 10.0;
    let round4 = |v: f32| (v * 10000.0).round() / 10000.0;

    let sharpness_pct = if m_before.sharpness_laplacian > 0.1 {
        Some(round1(
            (m_after.sharpness_laplacian - m_before.sharpness_laplacian)
                / m_before.sharpness_laplacian
                * 100.0,
        ))
    } else {
        None
    };

    let report = FrameDiffReport {
        luma_delta: round1(m_after.luma_mean - m_before.luma_mean),
        sharpness_delta: round1(m_after.sharpness_laplacian - m_before.sharpness_laplacian),
        sharpness_pct_change: sharpness_pct,
        overexposed_delta: round4(m_after.overexposed_ratio - m_before.overexposed_ratio),
        pixel_diff_ratio: m_after.motion_diff_ratio,
        before: m_before,
        after: m_after,
    };

    let (w, h, rgb) = stitch_horizontal_burst(&[(before, 0), (after, 1)], grid, None)?;
    Ok((report, w, h, rgb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_grid_overlay_and_burst_stitch() {
        let f1 = FrameData {
            width: 80,
            height: 60,
            rgb: vec![30u8; 80 * 60 * 3],
            jpeg: None,
            seq: 1,
            ts_ms: 1000,
            log_cursor: 0,
        };
        let f2 = FrameData {
            width: 80,
            height: 60,
            rgb: vec![100u8; 80 * 60 * 3],
            jpeg: None,
            seq: 2,
            ts_ms: 1300,
            log_cursor: 1,
        };

        let gridded = draw_grid_overlay(&f1.rgb, f1.width, f1.height, Some(40));
        assert_eq!(gridded.len(), f1.rgb.len());
        assert_ne!(gridded, f1.rgb);

        let (bw, bh, buf) = stitch_horizontal_burst(&[(&f1, 0), (&f2, 300)], true, Some(40))
            .expect("burst stitch failed");
        assert_eq!(bw, 80 + 4 + 80);
        assert_eq!(bh, 60);
        assert_eq!(buf.len(), (bw * bh * 3) as usize);

        let jpg = encode_rgb_to_jpeg(&buf, bw, bh, 85).expect("jpeg encode failed");
        assert!(jpg.len() > 100);
        assert_eq!(&jpg[0..2], &[0xFF, 0xD8]);

        let m = compute_image_metrics(&f2, Some(&f1));
        assert!(m.luma_mean > 90.0 && m.luma_mean < 110.0);
        assert!(m.motion_diff_ratio.unwrap_or(0.0) > 0.25);
        assert!(!m.warnings.is_empty());

        let (diff, dw, dh, _) = compare_before_after_frames(&f1, &f2, false).unwrap();
        assert_eq!(dw, 80 + 4 + 80);
        assert_eq!(dh, 60);
        assert!(diff.luma_delta > 60.0);
    }
}
