use crate::state::LabThreshold;
use crate::vision::{draw_crosshair, draw_label, draw_rect_outline};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::OnceLock;

/// 65536-entry RGB565 -> OpenMV LAB lookup table (192 KB, initialized once on first use).
/// Eliminates ~900k `powf`/`cbrt` calls per VGA frame (15-30x faster) and matches OpenMV's
/// native RGB565 LAB quantization.
static RGB565_LAB_LUT: OnceLock<Box<[(i8, i8, i8); 65536]>> = OnceLock::new();

fn rgb565_lab_lut() -> &'static [(i8, i8, i8); 65536] {
    RGB565_LAB_LUT.get_or_init(|| {
        let mut srgb_lin = [0.0f64; 256];
        for (i, slot) in srgb_lin.iter_mut().enumerate() {
            let c = i as f64 / 255.0;
            *slot = if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            };
        }
        let mut lut = vec![(0i8, 0i8, 0i8); 65536].into_boxed_slice();
        for idx in 0..65536usize {
            let r5 = (idx >> 11) & 0x1F;
            let g6 = (idx >> 5) & 0x3F;
            let b5 = idx & 0x1F;
            let r = (r5 << 3) | (r5 >> 2);
            let g = (g6 << 2) | (g6 >> 4);
            let b = (b5 << 3) | (b5 >> 2);
            let rl = srgb_lin[r];
            let gl = srgb_lin[g];
            let bl = srgb_lin[b];
            let x = rl * 0.4124564 + gl * 0.3575761 + bl * 0.1804375;
            let y = rl * 0.2126729 + gl * 0.7151522 + bl * 0.0721750;
            let z = rl * 0.0193339 + gl * 0.1191920 + bl * 0.9503041;
            let fx = lab_f_exact(x / 0.95047);
            let fy = lab_f_exact(y / 1.00000);
            let fz = lab_f_exact(z / 1.08883);
            let l = (116.0 * fy - 16.0).round().clamp(0.0, 100.0) as i8;
            let a = (500.0 * (fx - fy)).round().clamp(-128.0, 127.0) as i8;
            let bv = (200.0 * (fy - fz)).round().clamp(-128.0, 127.0) as i8;
            lut[idx] = (l, a, bv);
        }
        lut.try_into().expect("lut length 65536")
    })
}

/// O(1) LUT-accelerated sRGB -> OpenMV LAB conversion for hot per-pixel loops (mask/blobs/ROI).
#[inline]
pub fn rgb_to_openmv_lab_fast(r: u8, g: u8, b: u8) -> (i32, i32, i32) {
    let lut = rgb565_lab_lut();
    let idx = (((r as usize) & 0xF8) << 8) | (((g as usize) & 0xFC) << 3) | ((b as usize) >> 3);
    let (l, a, bv) = lut[idx];
    (l as i32, a as i32, bv as i32)
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct PixelRoi {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
    pub pixel_count: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct LabStats {
    pub roi: PixelRoi,
    pub lab: LabThreshold,
    pub tuple: String,
    pub robust_lab: LabThreshold,
    pub robust_tuple: String,
    pub mean: [f32; 3],
    pub median: [i32; 3],
}

#[inline]
fn lab_f_exact(t: f64) -> f64 {
    const EPSILON: f64 = 216.0 / 24389.0; // (6/29)^3
    const KAPPA: f64 = 24389.0 / 27.0; // (29/3)^3
    if t > EPSILON {
        t.cbrt()
    } else {
        (KAPPA * t + 16.0) / 116.0
    }
}

#[cfg(test)]
pub fn rgb_to_openmv_lab(r: u8, g: u8, b: u8) -> (i32, i32, i32) {
    rgb_to_openmv_lab_fast(r, g, b)
}

/// Compute `(L_min, L_max, A_min, A_max, B_min, B_max)` over a normalized ROI `[x0, y0, x1, y1]`
/// (each coordinate in `0.0..=1.0`) inside an RGB888 image buffer.
pub fn compute_roi_lab(
    rgb: &[u8],
    width: u32,
    height: u32,
    norm_x0: f32,
    norm_y0: f32,
    norm_x1: f32,
    norm_y1: f32,
) -> Option<LabThreshold> {
    if width == 0 || height == 0 || rgb.len() < (width as usize) * (height as usize) * 3 {
        return None;
    }

    let x_min_f = norm_x0.min(norm_x1).clamp(0.0, 1.0);
    let x_max_f = norm_x0.max(norm_x1).clamp(0.0, 1.0);
    let y_min_f = norm_y0.min(norm_y1).clamp(0.0, 1.0);
    let y_max_f = norm_y0.max(norm_y1).clamp(0.0, 1.0);

    let px0 = ((x_min_f * width as f32).floor() as u32).min(width - 1);
    let px1 = ((x_max_f * width as f32).floor() as u32).min(width - 1);
    let py0 = ((y_min_f * height as f32).floor() as u32).min(height - 1);
    let py1 = ((y_max_f * height as f32).floor() as u32).min(height - 1);

    let mut l_min = i32::MAX;
    let mut l_max = i32::MIN;
    let mut a_min = i32::MAX;
    let mut a_max = i32::MIN;
    let mut b_min = i32::MAX;
    let mut b_max = i32::MIN;

    let stride = width as usize * 3;
    for y in py0..=py1 {
        let row_offset = y as usize * stride;
        for x in px0..=px1 {
            let idx = row_offset + x as usize * 3;
            let (l, a, b) = rgb_to_openmv_lab_fast(rgb[idx], rgb[idx + 1], rgb[idx + 2]);
            if l < l_min {
                l_min = l;
            }
            if l > l_max {
                l_max = l;
            }
            if a < a_min {
                a_min = a;
            }
            if a > a_max {
                a_max = a;
            }
            if b < b_min {
                b_min = b;
            }
            if b > b_max {
                b_max = b;
            }
        }
    }

    if l_min == i32::MAX {
        return None;
    }

    Some(LabThreshold {
        l_min,
        l_max,
        a_min,
        a_max,
        b_min,
        b_max,
    })
}

fn percentile_from_hist(hist: &[u32], total: u32, pct: f64, offset: i32) -> i32 {
    if total == 0 {
        return offset;
    }
    let target = ((total as f64 - 1.0) * pct).round().clamp(0.0, (total - 1) as f64) as u32;
    let mut acc: u32 = 0;
    for (idx, &count) in hist.iter().enumerate() {
        acc += count;
        if acc > target {
            return idx as i32 + offset;
        }
    }
    (hist.len() as i32 - 1) + offset
}

/// Compute comprehensive LAB statistics over a pixel-coordinate ROI `[x0..=x1, y0..=y1]`.
/// Uses O(N) histograms for exact percentiles (5%-95% robust threshold + median) with zero sorting allocation.
pub fn compute_pixel_roi_lab_stats(
    rgb: &[u8],
    width: u32,
    height: u32,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    trim_pct: f64,
) -> Option<LabStats> {
    if width == 0 || height == 0 || rgb.len() < (width as usize) * (height as usize) * 3 {
        return None;
    }

    let px0 = x0.min(x1).min(width - 1);
    let px1 = x0.max(x1).min(width - 1);
    let py0 = y0.min(y1).min(height - 1);
    let py1 = y0.max(y1).min(height - 1);

    let mut l_hist = [0u32; 101]; // 0..=100
    let mut a_hist = [0u32; 256]; // -128..=127 (offset -128)
    let mut b_hist = [0u32; 256]; // -128..=127 (offset -128)

    let mut l_min = i32::MAX;
    let mut l_max = i32::MIN;
    let mut a_min = i32::MAX;
    let mut a_max = i32::MIN;
    let mut b_min = i32::MAX;
    let mut b_max = i32::MIN;

    let mut l_sum: i64 = 0;
    let mut a_sum: i64 = 0;
    let mut b_sum: i64 = 0;
    let mut count: u32 = 0;

    let stride = width as usize * 3;
    for y in py0..=py1 {
        let row_offset = y as usize * stride;
        for x in px0..=px1 {
            let idx = row_offset + x as usize * 3;
            let (l, a, b) = rgb_to_openmv_lab_fast(rgb[idx], rgb[idx + 1], rgb[idx + 2]);
            if l < l_min {
                l_min = l;
            }
            if l > l_max {
                l_max = l;
            }
            if a < a_min {
                a_min = a;
            }
            if a > a_max {
                a_max = a;
            }
            if b < b_min {
                b_min = b;
            }
            if b > b_max {
                b_max = b;
            }
            l_hist[l.clamp(0, 100) as usize] += 1;
            a_hist[(a.clamp(-128, 127) + 128) as usize] += 1;
            b_hist[(b.clamp(-128, 127) + 128) as usize] += 1;
            l_sum += l as i64;
            a_sum += a as i64;
            b_sum += b as i64;
            count += 1;
        }
    }

    if count == 0 {
        return None;
    }

    let low = (trim_pct.clamp(0.0, 45.0)) / 100.0;
    let high = 1.0 - low;

    let robust_lab = LabThreshold {
        l_min: percentile_from_hist(&l_hist, count, 0.05, 0),
        l_max: percentile_from_hist(&l_hist, count, 0.95, 0),
        a_min: percentile_from_hist(&a_hist, count, 0.05, -128),
        a_max: percentile_from_hist(&a_hist, count, 0.95, -128),
        b_min: percentile_from_hist(&b_hist, count, 0.05, -128),
        b_max: percentile_from_hist(&b_hist, count, 0.95, -128),
    };

    let lab = if trim_pct > 0.0 {
        LabThreshold {
            l_min: percentile_from_hist(&l_hist, count, low, 0),
            l_max: percentile_from_hist(&l_hist, count, high, 0),
            a_min: percentile_from_hist(&a_hist, count, low, -128),
            a_max: percentile_from_hist(&a_hist, count, high, -128),
            b_min: percentile_from_hist(&b_hist, count, low, -128),
            b_max: percentile_from_hist(&b_hist, count, high, -128),
        }
    } else {
        LabThreshold {
            l_min,
            l_max,
            a_min,
            a_max,
            b_min,
            b_max,
        }
    };

    let median = [
        percentile_from_hist(&l_hist, count, 0.5, 0),
        percentile_from_hist(&a_hist, count, 0.5, -128),
        percentile_from_hist(&b_hist, count, 0.5, -128),
    ];

    let c_f = count as f32;
    let mean = [
        ((l_sum as f32 / c_f) * 10.0).round() / 10.0,
        ((a_sum as f32 / c_f) * 10.0).round() / 10.0,
        ((b_sum as f32 / c_f) * 10.0).round() / 10.0,
    ];

    Some(LabStats {
        roi: PixelRoi {
            x: px0,
            y: py0,
            w: px1 - px0 + 1,
            h: py1 - py0 + 1,
            x0: px0,
            y0: py0,
            x1: px1,
            y1: py1,
            pixel_count: count as usize,
        },
        tuple: lab.to_openmv_tuple(),
        robust_tuple: robust_lab.to_openmv_tuple(),
        lab,
        robust_lab,
        mean,
        median,
    })
}

/// Compute a PC-side LAB threshold mask without re-running any OpenMV script.
/// - `overlay == false`: binary black/white mask (`255` for hit, `0` for miss).
/// - `overlay == true`: highlights matching pixels in vibrant neon green over dimmed original pixels.
/// Returns `(rgb_bytes, hit_pixels, hit_ratio)`.
pub fn compute_lab_mask(
    rgb: &[u8],
    width: u32,
    height: u32,
    thr: LabThreshold,
    overlay: bool,
) -> (Vec<u8>, usize, f32) {
    let total = (width as usize).saturating_mul(height as usize);
    let mut out = vec![0u8; total * 3];
    if total == 0 || rgb.len() < total * 3 {
        return (out, 0, 0.0);
    }

    let mut hits: usize = 0;
    for i in 0..total {
        let idx = i * 3;
        let r = rgb[idx];
        let g = rgb[idx + 1];
        let b = rgb[idx + 2];
        let (l, a, bv) = rgb_to_openmv_lab_fast(r, g, b);
        let matched = l >= thr.l_min
            && l <= thr.l_max
            && a >= thr.a_min
            && a <= thr.a_max
            && bv >= thr.b_min
            && bv <= thr.b_max;
        if matched {
            hits += 1;
            if overlay {
                out[idx] = (r as u16 / 3 + 40).min(255) as u8;
                out[idx + 1] = (g as u16 / 3 + 175).min(255) as u8;
                out[idx + 2] = (b as u16 / 3 + 90).min(255) as u8;
            } else {
                out[idx] = 255;
                out[idx + 1] = 255;
                out[idx + 2] = 255;
            }
        } else if overlay {
            out[idx] = r / 3;
            out[idx + 1] = g / 3;
            out[idx + 2] = b / 3;
        }
    }

    let ratio = hits as f32 / total as f32;
    (out, hits, ratio)
}

/// Request entry for `POST /lab/batch` multi-region sampling + background conflict analysis.
#[derive(Clone, Debug, Deserialize)]
pub struct LabBatchRegion {
    pub name: Option<String>,
    pub role: Option<String>,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    #[serde(default)]
    pub trim: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct LabBatchResultItem {
    pub name: String,
    pub role: String,
    #[serde(flatten)]
    pub stats: LabStats,
    /// Fraction of pixels in this region that fall inside the primary target's `robust_lab` threshold.
    pub overlap_with_target_robust: Option<f32>,
}

/// Measure LAB stats for multiple regions at once and compute each background region's overlap
/// against the first `"target"` region's robust (5%-95%) threshold.
pub fn compute_batch_lab_regions(
    rgb: &[u8],
    width: u32,
    height: u32,
    regions: &[LabBatchRegion],
) -> Vec<LabBatchResultItem> {
    let mut items = Vec::with_capacity(regions.len());
    let mut target_thr: Option<LabThreshold> = None;

    for (idx, r) in regions.iter().enumerate() {
        let x1 = r.x.saturating_add(r.w.saturating_sub(1));
        let y1 = r.y.saturating_add(r.h.saturating_sub(1));
        let Some(stats) =
            compute_pixel_roi_lab_stats(rgb, width, height, r.x, r.y, x1, y1, r.trim)
        else {
            continue;
        };
        let role = r
            .role
            .clone()
            .unwrap_or_else(|| if idx == 0 { "target".to_owned() } else { "background".to_owned() });
        let name = r.name.clone().unwrap_or_else(|| format!("region_{}", idx + 1));
        if target_thr.is_none() && role == "target" {
            target_thr = Some(stats.robust_lab);
        }
        items.push(LabBatchResultItem {
            name,
            role,
            stats,
            overlap_with_target_robust: None,
        });
    }

    if let Some(thr) = target_thr {
        let stride = width as usize * 3;
        for item in &mut items {
            if item.role == "target" {
                continue;
            }
            let mut hits: usize = 0;
            let mut total: usize = 0;
            for y in item.stats.roi.y0..=item.stats.roi.y1 {
                let row = y as usize * stride;
                for x in item.stats.roi.x0..=item.stats.roi.x1 {
                    let idx = row + x as usize * 3;
                    if idx + 2 >= rgb.len() {
                        continue;
                    }
                    let (l, a, b) = rgb_to_openmv_lab_fast(rgb[idx], rgb[idx + 1], rgb[idx + 2]);
                    if l >= thr.l_min
                        && l <= thr.l_max
                        && a >= thr.a_min
                        && a <= thr.a_max
                        && b >= thr.b_min
                        && b <= thr.b_max
                    {
                        hits += 1;
                    }
                    total += 1;
                }
            }
            if total > 0 {
                let ratio = hits as f32 / total as f32;
                item.overlap_with_target_robust = Some((ratio * 10000.0).round() / 10000.0);
            }
        }
    }

    items
}

/// Simulated OpenMV `find_blobs()` connected component descriptor.
#[derive(Clone, Debug, Serialize)]
pub struct BlobInfo {
    pub id: usize,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub cx: f32,
    pub cy: f32,
    pub pixels: usize,
    pub area: u32,
    pub density: f32,
}

#[derive(Clone, Debug, Serialize)]
pub struct BlobSimSummary {
    pub width: u32,
    pub height: u32,
    pub threshold: LabThreshold,
    pub tuple: String,
    pub hit_pixels: usize,
    pub total_pixels: usize,
    pub hit_ratio: f32,
    pub blob_count: usize,
    pub noise_components: usize,
    pub noise_pixels: usize,
    pub blobs: Vec<BlobInfo>,
}

/// Pure-Rust PC-side OpenMV `find_blobs()` simulator (8-connected components).
/// Returns structured blob descriptors + rendered mask/overlay RGB image with optional bounding boxes.
#[allow(clippy::too_many_arguments)]
pub fn simulate_lab_blobs(
    rgb: &[u8],
    width: u32,
    height: u32,
    thr: LabThreshold,
    min_pixels: usize,
    min_area: u32,
    max_blobs: usize,
    overlay: bool,
    draw_boxes: bool,
) -> (BlobSimSummary, Vec<u8>) {
    let w = width as usize;
    let h = height as usize;
    let total = w.saturating_mul(h);
    let mut out = vec![0u8; total * 3];
    if total == 0 || rgb.len() < total * 3 {
        return (
            BlobSimSummary {
                width,
                height,
                threshold: thr,
                tuple: thr.to_openmv_tuple(),
                hit_pixels: 0,
                total_pixels: 0,
                hit_ratio: 0.0,
                blob_count: 0,
                noise_components: 0,
                noise_pixels: 0,
                blobs: Vec::new(),
            },
            out,
        );
    }

    let mut mask = vec![0u8; total];
    let mut hit_pixels: usize = 0;

    for i in 0..total {
        let idx = i * 3;
        let r = rgb[idx];
        let g = rgb[idx + 1];
        let b = rgb[idx + 2];
        let (l, a, bv) = rgb_to_openmv_lab_fast(r, g, b);
        let matched = l >= thr.l_min
            && l <= thr.l_max
            && a >= thr.a_min
            && a <= thr.a_max
            && bv >= thr.b_min
            && bv <= thr.b_max;
        if matched {
            mask[i] = 1;
            hit_pixels += 1;
            if overlay {
                out[idx] = (r as u16 / 3 + 40).min(255) as u8;
                out[idx + 1] = (g as u16 / 3 + 175).min(255) as u8;
                out[idx + 2] = (b as u16 / 3 + 90).min(255) as u8;
            } else {
                out[idx] = 255;
                out[idx + 1] = 255;
                out[idx + 2] = 255;
            }
        } else if overlay {
            out[idx] = r / 3;
            out[idx + 1] = g / 3;
            out[idx + 2] = b / 3;
        }
    }

    // 8-connected BFS connected-component labeling
    let mut visited = vec![0u8; total];
    let mut queue: VecDeque<(usize, usize)> = VecDeque::new();
    let mut blobs: Vec<BlobInfo> = Vec::new();
    let mut noise_components: usize = 0;
    let mut noise_pixels: usize = 0;

    const DIRS: [(isize, isize); 8] = [
        (-1, -1),
        (0, -1),
        (1, -1),
        (-1, 0),
        (1, 0),
        (-1, 1),
        (0, 1),
        (1, 1),
    ];

    for sy in 0..h {
        for sx in 0..w {
            let start_idx = sy * w + sx;
            if mask[start_idx] == 0 || visited[start_idx] != 0 {
                continue;
            }
            visited[start_idx] = 1;
            queue.push_back((sx, sy));

            let mut min_x = sx;
            let mut max_x = sx;
            let mut min_y = sy;
            let mut max_y = sy;
            let mut px_count: usize = 0;
            let mut sum_x: u64 = 0;
            let mut sum_y: u64 = 0;

            while let Some((cx, cy)) = queue.pop_front() {
                px_count += 1;
                sum_x += cx as u64;
                sum_y += cy as u64;
                if cx < min_x {
                    min_x = cx;
                }
                if cx > max_x {
                    max_x = cx;
                }
                if cy < min_y {
                    min_y = cy;
                }
                if cy > max_y {
                    max_y = cy;
                }

                for &(dx, dy) in &DIRS {
                    let nx = cx as isize + dx;
                    let ny = cy as isize + dy;
                    if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h {
                        let nux = nx as usize;
                        let nuy = ny as usize;
                        let nidx = nuy * w + nux;
                        if mask[nidx] != 0 && visited[nidx] == 0 {
                            visited[nidx] = 1;
                            queue.push_back((nux, nuy));
                        }
                    }
                }
            }

            let bw = (max_x - min_x + 1) as u32;
            let bh = (max_y - min_y + 1) as u32;
            let area = bw.saturating_mul(bh);
            if px_count >= min_pixels && area >= min_area {
                let density = if area > 0 {
                    ((px_count as f32 / area as f32) * 1000.0).round() / 1000.0
                } else {
                    0.0
                };
                blobs.push(BlobInfo {
                    id: 0,
                    x: min_x as u32,
                    y: min_y as u32,
                    w: bw,
                    h: bh,
                    cx: ((sum_x as f32 / px_count as f32) * 10.0).round() / 10.0,
                    cy: ((sum_y as f32 / px_count as f32) * 10.0).round() / 10.0,
                    pixels: px_count,
                    area,
                    density,
                });
            } else {
                noise_components += 1;
                noise_pixels += px_count;
            }
        }
    }

    blobs.sort_by(|a, b| b.pixels.cmp(&a.pixels));
    if max_blobs > 0 && blobs.len() > max_blobs {
        blobs.truncate(max_blobs);
    }
    for (i, b) in blobs.iter_mut().enumerate() {
        b.id = i + 1;
        if draw_boxes {
            let box_color = if i == 0 { [255, 220, 40] } else { [80, 210, 255] };
            draw_rect_outline(&mut out, width, height, b.x, b.y, b.w, b.h, box_color);
            draw_crosshair(
                &mut out,
                width,
                height,
                b.cx.round() as u32,
                b.cy.round() as u32,
                3,
                [255, 80, 80],
            );
            let tag = format!("#{}", b.id);
            let ly = b.y.saturating_sub(8);
            draw_label(&mut out, width, height, b.x, ly, &tag, box_color);
        }
    }

    let hit_ratio = ((hit_pixels as f32 / total as f32) * 10000.0).round() / 10000.0;
    let summary = BlobSimSummary {
        width,
        height,
        threshold: thr,
        tuple: thr.to_openmv_tuple(),
        hit_pixels,
        total_pixels: total,
        hit_ratio,
        blob_count: blobs.len(),
        noise_components,
        noise_pixels,
        blobs,
    };
    (summary, out)
}

#[derive(Clone, Debug, Serialize)]
pub struct AutoLabResult {
    pub threshold: LabThreshold,
    pub tuple: String,
    pub target_recall: f32,
    pub background_fp_ratio: f32,
    pub initial_bg_fp_ratio: f32,
    pub target_pixels: usize,
    pub background_pixels: usize,
    pub shrink_steps: usize,
}

fn collect_region_labs(
    rgb: &[u8],
    width: u32,
    height: u32,
    r: &LabBatchRegion,
) -> Vec<(i32, i32, i32)> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let px0 = r.x.min(width - 1);
    let py0 = r.y.min(height - 1);
    let px1 = r.x.saturating_add(r.w.saturating_sub(1)).min(width - 1);
    let py1 = r.y.saturating_add(r.h.saturating_sub(1)).min(height - 1);
    let stride = width as usize * 3;
    let mut out = Vec::with_capacity(((px1 - px0 + 1) * (py1 - py0 + 1)) as usize);
    for y in py0..=py1 {
        let row = y as usize * stride;
        for x in px0..=px1 {
            let idx = row + x as usize * 3;
            if idx + 2 < rgb.len() {
                out.push(rgb_to_openmv_lab_fast(rgb[idx], rgb[idx + 1], rgb[idx + 2]));
            }
        }
    }
    out
}

#[inline]
fn count_in_thr(samples: &[(i32, i32, i32)], thr: LabThreshold) -> usize {
    samples
        .iter()
        .filter(|&&(l, a, b)| {
            l >= thr.l_min
                && l <= thr.l_max
                && a >= thr.a_min
                && a <= thr.a_max
                && b >= thr.b_min
                && b <= thr.b_max
        })
        .count()
}

/// Automatically compute an optimal LAB threshold for `target` while suppressing pixels
/// in `backgrounds`, keeping target recall >= `min_recall` (clamped to `0.50..=0.99`).
pub fn compute_auto_lab(
    rgb: &[u8],
    width: u32,
    height: u32,
    target: &LabBatchRegion,
    backgrounds: &[LabBatchRegion],
    min_recall: f32,
) -> Option<AutoLabResult> {
    let x1 = target.x.saturating_add(target.w.saturating_sub(1));
    let y1 = target.y.saturating_add(target.h.saturating_sub(1));
    let target_stats =
        compute_pixel_roi_lab_stats(rgb, width, height, target.x, target.y, x1, y1, 0.0)?;
    let target_labs = collect_region_labs(rgb, width, height, target);
    if target_labs.is_empty() {
        return None;
    }

    let mut bg_labs = Vec::new();
    for bg in backgrounds {
        bg_labs.extend(collect_region_labs(rgb, width, height, bg));
    }

    let min_recall = min_recall.clamp(0.50, 0.99);
    let mut thr = target_stats.robust_lab;
    let t_len = target_labs.len() as f32;
    let bg_len = bg_labs.len() as f32;

    let initial_bg_fp = if bg_labs.is_empty() {
        0.0
    } else {
        count_in_thr(&bg_labs, thr) as f32 / bg_len
    };

    let mut steps = 0usize;
    if !bg_labs.is_empty() {
        let mut cur_bg_hits = count_in_thr(&bg_labs, thr);
        let mut cur_t_hits = count_in_thr(&target_labs, thr);

        for _ in 0..240 {
            if cur_bg_hits == 0 {
                break;
            }
            let candidates = [
                LabThreshold { l_min: (thr.l_min + 1).min(thr.l_max), ..thr },
                LabThreshold { l_max: (thr.l_max - 1).max(thr.l_min), ..thr },
                LabThreshold { a_min: (thr.a_min + 1).min(thr.a_max), ..thr },
                LabThreshold { a_max: (thr.a_max - 1).max(thr.a_min), ..thr },
                LabThreshold { b_min: (thr.b_min + 1).min(thr.b_max), ..thr },
                LabThreshold { b_max: (thr.b_max - 1).max(thr.b_min), ..thr },
            ];

            let mut best: Option<(LabThreshold, usize, usize, f32)> = None;
            for cand in candidates {
                if cand == thr {
                    continue;
                }
                let t_hits = count_in_thr(&target_labs, cand);
                let recall = t_hits as f32 / t_len;
                if recall < min_recall {
                    continue;
                }
                let bg_hits = count_in_thr(&bg_labs, cand);
                if bg_hits >= cur_bg_hits {
                    continue;
                }
                let bg_drop = (cur_bg_hits - bg_hits) as f32 / bg_len;
                let t_loss = (cur_t_hits.saturating_sub(t_hits)) as f32 / t_len;
                let score = bg_drop / (t_loss + 0.0005);
                if best.map(|b| score > b.3).unwrap_or(true) {
                    best = Some((cand, t_hits, bg_hits, score));
                }
            }

            if let Some((next_thr, next_t, next_bg, _)) = best {
                thr = next_thr;
                cur_t_hits = next_t;
                cur_bg_hits = next_bg;
                steps += 1;
            } else {
                break;
            }
        }
    }

    let final_recall = count_in_thr(&target_labs, thr) as f32 / t_len;
    let final_bg_fp = if bg_labs.is_empty() {
        0.0
    } else {
        count_in_thr(&bg_labs, thr) as f32 / bg_len
    };

    Some(AutoLabResult {
        tuple: thr.to_openmv_tuple(),
        threshold: thr,
        target_recall: (final_recall * 10000.0).round() / 10000.0,
        background_fp_ratio: (final_bg_fp * 10000.0).round() / 10000.0,
        initial_bg_fp_ratio: (initial_bg_fp * 10000.0).round() / 10000.0,
        target_pixels: target_labs.len(),
        background_pixels: bg_labs.len(),
        shrink_steps: steps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_standard_srgb_to_lab_d65() {
        assert_eq!(rgb_to_openmv_lab(0, 0, 0), (0, 0, 0));
        assert_eq!(rgb_to_openmv_lab(255, 255, 255), (100, 0, 0));
        let (l, a, b) = rgb_to_openmv_lab(255, 0, 0);
        assert!((l - 53).abs() <= 1);
        assert!((a - 80).abs() <= 1);
        assert!((b - 67).abs() <= 1);
    }

    #[test]
    fn test_pixel_roi_lab_stats_robust() {
        // 10x1 image: 9 black pixels + 1 white outlier pixel
        let mut rgb = vec![0u8; 10 * 3];
        rgb[0] = 255;
        rgb[1] = 255;
        rgb[2] = 255;
        let stats = compute_pixel_roi_lab_stats(&rgb, 10, 1, 0, 0, 9, 0, 0.0).unwrap();
        assert_eq!(stats.roi.pixel_count, 10);
        assert_eq!(stats.lab.l_min, 0);
        assert_eq!(stats.lab.l_max, 100);
        assert_eq!(stats.median, [0, 0, 0]);
        assert_eq!(stats.robust_lab.l_min, 0);

        let (mask, hits, ratio) = compute_lab_mask(
            &rgb,
            10,
            1,
            LabThreshold {
                l_min: 90,
                l_max: 100,
                a_min: -10,
                a_max: 10,
                b_min: -10,
                b_max: 10,
            },
            false,
        );
        assert_eq!(hits, 1);
        assert!((ratio - 0.1).abs() < 1e-4);
        assert_eq!(&mask[0..3], &[255, 255, 255]);
        assert_eq!(&mask[3..6], &[0, 0, 0]);
    }

    #[test]
    fn test_blob_simulator_and_batch_conflict() {
        // 20x20 black image with a 6x6 red blob at (2..8, 2..8) and a 1px noise pixel at (18, 18)
        let mut rgb = vec![0u8; 20 * 20 * 3];
        for y in 2..8 {
            for x in 2..8 {
                let idx = (y * 20 + x) * 3;
                rgb[idx] = 255;
            }
        }
        let noise_idx = (18 * 20 + 18) * 3;
        rgb[noise_idx] = 255;

        let red_thr = LabThreshold {
            l_min: 40,
            l_max: 70,
            a_min: 60,
            a_max: 100,
            b_min: 50,
            b_max: 85,
        };
        let (summary, vis) = simulate_lab_blobs(&rgb, 20, 20, red_thr, 10, 10, 8, true, true);
        assert_eq!(vis.len(), 20 * 20 * 3);
        assert_eq!(summary.blob_count, 1);
        assert_eq!(summary.blobs[0].pixels, 36);
        assert_eq!(summary.blobs[0].x, 2);
        assert_eq!(summary.blobs[0].y, 2);
        assert_eq!(summary.blobs[0].w, 6);
        assert_eq!(summary.blobs[0].h, 6);
        assert_eq!(summary.noise_components, 1);
        assert_eq!(summary.noise_pixels, 1);

        let batch = compute_batch_lab_regions(
            &rgb,
            20,
            20,
            &[
                LabBatchRegion {
                    name: Some("red_target".to_owned()),
                    role: Some("target".to_owned()),
                    x: 2,
                    y: 2,
                    w: 6,
                    h: 6,
                    trim: 0.0,
                },
                LabBatchRegion {
                    name: Some("black_bg".to_owned()),
                    role: Some("background".to_owned()),
                    x: 10,
                    y: 10,
                    w: 6,
                    h: 6,
                    trim: 0.0,
                },
            ],
        );
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[1].overlap_with_target_robust, Some(0.0));

        let auto = compute_auto_lab(
            &rgb,
            20,
            20,
            &LabBatchRegion {
                name: None,
                role: None,
                x: 2,
                y: 2,
                w: 6,
                h: 6,
                trim: 0.0,
            },
            &[LabBatchRegion {
                name: None,
                role: None,
                x: 10,
                y: 10,
                w: 6,
                h: 6,
                trim: 0.0,
            }],
            0.9,
        )
        .unwrap();
        assert!(auto.target_recall >= 0.99);
        assert_eq!(auto.background_fp_ratio, 0.0);
    }
}
