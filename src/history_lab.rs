use crate::lab::{rgb_to_openmv_lab_fast, LabBatchRegion};
use crate::state::{FrameData, LabThreshold, MAX_HISTORY_FRAMES};
use serde::Serialize;
use std::sync::Arc;

type Pixel = [i32; 3];

struct Sample {
    seq: u64,
    target: Vec<Pixel>,
    bg: Vec<Pixel>,
}

#[derive(Debug, Serialize)]
pub struct Score {
    pub frames: usize,
    pub passed: usize,
    pub target_ratio: f32,
    pub background_ratio: Option<f32>,
    pub failed_seq: Vec<u64>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub threshold: LabThreshold,
    pub tuple: String,
    pub python: String,
    pub baseline: LabThreshold,
    pub before: Score,
    pub after: Score,
    pub validation_before: Score,
    pub validation_after: Score,
    pub min_recall: f32,
    pub max_background: f32,
}

const MAX_BG: f32 = 0.05;

fn sample(f: &FrameData, r: &LabBatchRegion, side: u32) -> Vec<Pixel> {
    let nx = side.min(r.w);
    let ny = side.min(r.h);
    let mut pixels = Vec::with_capacity((nx * ny) as usize);
    for j in 0..ny {
        let y = r.y + ((2 * j + 1) as u64 * r.h as u64 / (2 * ny) as u64) as u32;
        for i in 0..nx {
            let x = r.x + ((2 * i + 1) as u64 * r.w as u64 / (2 * nx) as u64) as u32;
            let k = (y as usize * f.width as usize + x as usize) * 3;
            let (l, a, b) = rgb_to_openmv_lab_fast(f.rgb[k], f.rgb[k + 1], f.rgb[k + 2]);
            pixels.push([l, a, b]);
        }
    }
    pixels
}

fn ratio(p: &[Pixel], t: LabThreshold) -> f32 {
    p.iter()
        .filter(|&&[l, a, b]| {
            l >= t.l_min
                && l <= t.l_max
                && a >= t.a_min
                && a <= t.a_max
                && b >= t.b_min
                && b <= t.b_max
        })
        .count() as f32
        / p.len() as f32
}

fn evaluate<'a>(frames: impl Iterator<Item = &'a Sample>, t: LabThreshold, min: f32) -> Score {
    let mut s = Score {
        frames: 0,
        passed: 0,
        target_ratio: 0.,
        background_ratio: None,
        failed_seq: vec![],
    };
    for f in frames {
        let hit = ratio(&f.target, t);
        let bg = if f.bg.is_empty() {
            0.
        } else {
            let v = ratio(&f.bg, t);
            *s.background_ratio.get_or_insert(0.) += v;
            v
        };
        s.frames += 1;
        s.target_ratio += hit;
        if hit >= min && bg <= MAX_BG {
            s.passed += 1;
        } else {
            s.failed_seq.push(f.seq);
        }
    }
    s.target_ratio /= s.frames as f32;
    s.background_ratio = s.background_ratio.map(|v| v / s.frames as f32);
    s
}

fn better(a: &Score, b: &Score) -> bool {
    let quality = |v: &Score| v.target_ratio - v.background_ratio.unwrap_or(0.);
    a.passed > b.passed || (a.passed == b.passed && quality(a) > quality(b))
}

fn bounds(channels: &[Vec<i32>; 3], cuts: [usize; 3]) -> LabThreshold {
    let range = |i: usize| {
        let v = &channels[i];
        let n = v.len() * cuts[i] / 100;
        (v[n], v[v.len() - 1 - n])
    };
    let (l_min, l_max) = range(0);
    let (a_min, a_max) = range(1);
    let (b_min, b_max) = range(2);
    LabThreshold {
        l_min,
        l_max,
        a_min,
        a_max,
        b_min,
        b_max,
    }
}

fn channels<'a>(frames: impl Iterator<Item = &'a Sample>) -> [Vec<i32>; 3] {
    let mut values = [vec![], vec![], vec![]];
    for f in frames {
        for p in &f.target {
            for i in 0..3 {
                values[i].push(p[i]);
            }
        }
    }
    for v in &mut values {
        v.sort_unstable();
    }
    values
}

// Frames arrive oldest first. Keep the latest frame on the training side.
pub fn optimize(
    frames: &[Arc<FrameData>],
    target: &LabBatchRegion,
    backgrounds: &[LabBatchRegion],
    min: f32,
    baseline: Option<LabThreshold>,
) -> Result<Report, String> {
    if !(2..=MAX_HISTORY_FRAMES).contains(&frames.len()) {
        return Err("需要至少两帧历史图像".into());
    }
    if !(0.5..=1.).contains(&min) || backgrounds.len() > 16 {
        return Err("min_recall 须在 0.5 到 1 之间，背景框最多 16 个".into());
    }
    let (w, h) = (frames[0].width, frames[0].height);
    for r in std::iter::once(target).chain(backgrounds) {
        if r.w == 0 || r.h == 0 || r.w > w.saturating_sub(r.x) || r.h > h.saturating_sub(r.y) {
            return Err("选框为空或超出图像边界".into());
        }
    }
    for r in backgrounds {
        if r.x < target.x + target.w
            && target.x < r.x + r.w
            && r.y < target.y + target.h
            && target.y < r.y + r.h
        {
            return Err("目标与背景框不能重叠".into());
        }
    }
    let mut samples = vec![];
    for f in frames.iter().rev() {
        if (f.width, f.height) != (w, h)
            || (w as usize)
                .checked_mul(h as usize)
                .and_then(|n| n.checked_mul(3))
                != Some(f.rgb.len())
        {
            return Err("历史分辨率变化或帧不完整，请重新采集".into());
        }
        samples.push(Sample {
            seq: f.seq,
            target: sample(f, target, 32),
            bg: backgrounds.iter().flat_map(|r| sample(f, r, 16)).collect(),
        });
    }
    let train = || samples.iter().step_by(2);
    let validation = || samples.iter().skip(1).step_by(2);
    let base = baseline.unwrap_or_else(|| bounds(&channels(samples.iter().take(1)), [2; 3]));
    let data = channels(train());
    let mut best = base;
    let mut score = evaluate(train(), base, min);
    // Search symmetric percentile trims, then refine each LAB axis independently.
    let mut cuts = [0; 3];
    for axis in 0..4 {
        let mut chosen = cuts;
        for n in [0, 1, 2, 3, 5, 7, 10, 15, 20] {
            let mut trial = cuts;
            if axis == 0 {
                trial = [n; 3];
            } else {
                trial[axis - 1] = n;
            }
            let t = bounds(&data, trial);
            if t == best {
                continue;
            }
            let s = evaluate(train(), t, min);
            if better(&s, &score) {
                best = t;
                score = s;
                chosen = trial;
            }
        }
        cuts = chosen;
    }
    let tuple = best.to_openmv_tuple();
    Ok(Report {
        threshold: best,
        python: format!("thresholds = [{tuple}]\nblobs = img.find_blobs(thresholds)"),
        tuple,
        baseline: base,
        before: evaluate(samples.iter(), base, min),
        after: evaluate(samples.iter(), best, min),
        validation_before: evaluate(validation(), base, min),
        validation_after: evaluate(validation(), best, min),
        min_recall: min,
        max_background: MAX_BG,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roi(x: u32) -> LabBatchRegion {
        serde_json::from_value(serde_json::json!({"x":x,"y":0,"w":1,"h":1})).unwrap()
    }

    fn frame(seq: u64, red: u8) -> Arc<FrameData> {
        Arc::new(FrameData {
            width: 2,
            height: 1,
            rgb: vec![red, 0, 0, 0, 255, 0],
            jpeg: None,
            seq,
            ts_ms: seq,
            log_cursor: 0,
        })
    }

    #[test]
    fn excludes_background_and_flags_missing_target() {
        let mut frames: Vec<_> = (0..240).map(|i| frame(i, 255)).collect();
        frames[2] = frame(2, 0);
        let wide = LabThreshold {
            l_min: 0,
            l_max: 100,
            a_min: -128,
            a_max: 127,
            b_min: -128,
            b_max: 127,
        };
        let r = optimize(&frames, &roi(0), &[roi(1)], 0.85, Some(wide)).unwrap();
        assert_eq!(r.before.passed, 0);
        assert_eq!(r.after.passed, 239);
        assert_eq!(r.validation_after.passed, 119);
        assert_eq!(r.after.failed_seq, vec![2]);
        assert_eq!(r.after.background_ratio, Some(0.));
    }

    #[test]
    fn learns_brightness_on_train_frames_only() {
        let frames = [frame(1, 155), frame(2, 155), frame(3, 255), frame(4, 255)];
        let r = optimize(&frames, &roi(0), &[], 0.85, None).unwrap();
        assert_eq!(r.before.passed, 2);
        assert_eq!(r.after.passed, 4);
        assert_eq!(r.after.background_ratio, None);
        let changed = [frame(1, 0), frame(2, 155), frame(3, 0), frame(4, 255)];
        let other = optimize(&changed, &roi(0), &[], 0.85, None).unwrap();
        assert_eq!(r.threshold, other.threshold);
        assert_eq!(other.validation_after.passed, 0);
    }

    #[test]
    fn rejects_invalid_inputs() {
        let frames = [frame(1, 255), frame(2, 255)];
        for n in 0..2 {
            assert!(optimize(&frames[..n], &roi(0), &[], 0.85, None).is_err());
        }
        assert!(optimize(&frames, &roi(0), &[roi(0)], 0.85, None).is_err());
        assert!(optimize(&frames, &roi(u32::MAX), &[], 0.85, None).is_err());
        let mut bad = frames.clone();
        Arc::make_mut(&mut bad[0]).rgb.clear();
        assert!(optimize(&bad, &roi(0), &[], 0.85, None).is_err());
    }

    #[test]
    fn mcp_selects_recent_frames_and_keeps_single_frame_mode() {
        use crate::state::AppShared;
        use serde_json::{json, Value};
        let shared = AppShared::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let run = |args: Value| {
            let req = json!({"jsonrpc":"2.0","method":"tools/call","id":3,
                "params":{"name":"openmv_auto_lab","arguments":args}});
            let reply = crate::mcp::handle_mcp_jsonrpc(&req.to_string(), &shared, &tx).unwrap();
            reply["result"].clone()
        };
        let args = json!({"target":{"x":0,"y":0,"w":1,"h":1},"history_frames":2});
        assert_eq!(run(args.clone())["isError"], true);
        {
            let mut st = shared.write().unwrap();
            st.frame_history
                .extend([frame(1, 0), frame(2, 255), frame(3, 255)]);
            st.frame = Some(frame(3, 255));
        }
        let result = run(args.clone());
        let data: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(data["after"]["frames"], 2);
        assert_eq!(data["after"]["passed"], 2);
        assert!(data["python"].as_str().unwrap().contains("img.find_blobs"));
        let single = run(json!({"target":args["target"]}));
        assert_eq!(single["isError"], false);
        assert!(single["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("target_recall"));
        assert!(rx.try_recv().is_err());
    }
}
