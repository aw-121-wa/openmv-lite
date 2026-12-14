use crate::state::LabThreshold;
use serde::Serialize;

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
fn srgb_to_linear(c: f64) -> f64 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn lab_f(t: f64) -> f64 {
    const EPSILON: f64 = 216.0 / 24389.0; // (6/29)^3
    const KAPPA: f64 = 24389.0 / 27.0; // (29/3)^3
    if t > EPSILON {
        t.cbrt()
    } else {
        (KAPPA * t + 16.0) / 116.0
    }
}

/// Convert a single sRGB pixel `(r, g, b)` in `0..=255` to CIE LAB (D65)
/// mapped to OpenMV's range: `L: 0..=100, A: -128..=127, B: -128..=127`.
#[inline]
pub fn rgb_to_openmv_lab(r: u8, g: u8, b: u8) -> (i32, i32, i32) {
    let rl = srgb_to_linear(r as f64 / 255.0);
    let gl = srgb_to_linear(g as f64 / 255.0);
    let bl = srgb_to_linear(b as f64 / 255.0);

    // sRGB -> CIE XYZ (D65, 2-degree observer)
    let x = rl * 0.4124564 + gl * 0.3575761 + bl * 0.1804375;
    let y = rl * 0.2126729 + gl * 0.7151522 + bl * 0.0721750;
    let z = rl * 0.0193339 + gl * 0.1191920 + bl * 0.9503041;

    // Normalize against D65 reference white
    let fx = lab_f(x / 0.95047);
    let fy = lab_f(y / 1.00000);
    let fz = lab_f(z / 1.08883);

    let l = (116.0 * fy - 16.0).round().clamp(0.0, 100.0) as i32;
    let a = (500.0 * (fx - fy)).round().clamp(-128.0, 127.0) as i32;
    let b_val = (200.0 * (fy - fz)).round().clamp(-128.0, 127.0) as i32;

    (l, a, b_val)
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
            let (l, a, b) = rgb_to_openmv_lab(rgb[idx], rgb[idx + 1], rgb[idx + 2]);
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
            let (l, a, b) = rgb_to_openmv_lab(rgb[idx], rgb[idx + 1], rgb[idx + 2]);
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
        let (l, a, bv) = rgb_to_openmv_lab(r, g, b);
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
}
