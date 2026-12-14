use crate::state::FrameData;
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;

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

fn draw_label(rgb: &mut [u8], w: u32, h: u32, x: u32, y: u32, text: &str, fg: [u8; 3]) {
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
        };
        let f2 = FrameData {
            width: 80,
            height: 60,
            rgb: vec![100u8; 80 * 60 * 3],
            jpeg: None,
            seq: 2,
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
    }
}
