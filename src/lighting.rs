use crate::lab::{rgb_to_openmv_lab_fast, LabBatchRegion};
use crate::state::{AppShared, FrameData, LabThreshold};
use eframe::egui;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

type Lab = [i32; 3];
type Rgb = [u8; 3];
pub type Store = Arc<Mutex<Library>>;
const LIMIT: usize = 64;
const CONDITIONS: [&str; 10] = [
    "original",
    "partial_shadow",
    "dim",
    "deep_shadow",
    "bright",
    "warm",
    "cool",
    "glare",
    "noise",
    "cool_shadow",
];

#[derive(Clone, Serialize, Deserialize)]
struct Sample {
    id: u64,
    scene: String,
    background: bool,
    validation: bool,
    seq: u64,
    ts_ms: u64,
    pixels: Vec<Rgb>,
}

#[derive(Default)]
pub struct Library {
    path: Option<PathBuf>,
    error: Option<String>,
    samples: Vec<Sample>,
    pub revision: u64,
}

impl Library {
    pub fn load(path: PathBuf) -> Self {
        let mut bank = Self {
            path: Some(path.clone()),
            ..Default::default()
        };
        match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Vec<Sample>>(&bytes) {
                Ok(s) if s.len() <= LIMIT && s.iter().all(|v| v.pixels.len() == 256) => {
                    bank.samples = s
                }
                _ => bank.error = Some("样本文件格式异常，已保留原文件".into()),
            },
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => bank.error = Some(e.to_string()),
            _ => {}
        }
        bank
    }
    fn save(&mut self, next: Vec<Sample>) -> Result<(), String> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        if let Some(path) = &self.path {
            let bytes = serde_json::to_vec(&next).map_err(|e| e.to_string())?;
            let temp = path.with_extension(format!("{}.tmp", std::process::id()));
            std::fs::write(&temp, bytes)
                .and_then(|_| std::fs::rename(&temp, path))
                .map_err(|e| format!("无法保存样本: {e}"))?;
        }
        self.samples = next;
        self.revision += 1;
        Ok(())
    }
    fn snapshot(&self) -> Result<Vec<Sample>, String> {
        if let Some(e) = &self.error {
            return Err(e.clone());
        }
        Ok(self.samples.clone())
    }
    fn add(
        &mut self,
        frame: &FrameData,
        regions: &[(LabBatchRegion, bool)],
        scene: &str,
        validation: bool,
    ) -> Result<Vec<u64>, String> {
        if regions.is_empty() || self.samples.len() + regions.len() > LIMIT {
            return Err("请选择区域，样本总数最多 64".into());
        }
        if scene.trim().is_empty() || scene.chars().count() > 64 {
            return Err("场地名长度须为 1–64".into());
        }
        let mut next = self.snapshot()?;
        let mut ids = vec![];
        for (r, background) in regions {
            if r.w == 0
                || r.h == 0
                || r.w > frame.width.saturating_sub(r.x)
                || r.h > frame.height.saturating_sub(r.y)
            {
                return Err("样本框超出图像".into());
            }
            let mut pixels = Vec::with_capacity(256);
            // Equal weight per ROI; keep the spatial grid for shadow simulation.
            for j in 0..16u64 {
                for i in 0..16u64 {
                    let x = r.x as u64 + (2 * i + 1) * r.w as u64 / 32;
                    let y = r.y as u64 + (2 * j + 1) * r.h as u64 / 32;
                    let k = (y * frame.width as u64 + x)
                        .checked_mul(3)
                        .ok_or("图像尺寸错误")? as usize;
                    let p = frame
                        .rgb
                        .get(k..)
                        .and_then(|p| p.get(..3))
                        .ok_or("帧数据不完整")?;
                    pixels.push([p[0], p[1], p[2]]);
                }
            }
            let id = next
                .last()
                .map_or(1, |s| s.id.saturating_add(1))
                .max(self.revision + 1);
            next.push(Sample {
                id,
                scene: scene.trim().into(),
                background: *background,
                validation,
                seq: frame.seq,
                ts_ms: frame.ts_ms,
                pixels,
            });
            ids.push(id);
        }
        self.save(next)?;
        Ok(ids)
    }
    fn remove(&mut self, id: u64) -> Result<(), String> {
        let mut next = self.snapshot()?;
        let i = next.iter().position(|s| s.id == id).ok_or("样本不存在")?;
        next.remove(i);
        self.save(next)
    }
}

fn simulate(p: Rgb, i: usize, c: usize) -> Lab {
    let [r, g, b] = p.map(|x| x as f32);
    let shadow = i % 16 < 6 + i / 64;
    let values = match c {
        1 if shadow => [r * 0.52, g * 0.52, b * 0.52],
        2 => [r * 0.76, g * 0.76, b * 0.76],
        3 => [r * 0.42, g * 0.42, b * 0.42],
        4 => [r * 1.24, g * 1.24, b * 1.24],
        5 => [r * 1.14, g, b * 0.82],
        6 => [r * 0.84, g, b * 1.16],
        7 if i % 16 < 5 => [r, g, b].map(|v| v * 0.68 + 81.6),
        8 => {
            std::array::from_fn(|k| p[k] as f32 + ((i * 37 + k * 53 + i * i * 7) % 17) as f32 - 8.)
        }
        9 if shadow => [r * 0.44, g * 0.53, b * 0.64],
        _ => [r, g, b],
    };
    let [r, g, b] = values.map(|v| v.round().clamp(0., 255.) as u8);
    let (l, a, b) = rgb_to_openmv_lab_fast(r, g, b);
    [l, a, b]
}

fn matches([l, a, b]: Lab, t: &LabThreshold) -> bool {
    (t.l_min..=t.l_max).contains(&l)
        && (t.a_min..=t.a_max).contains(&a)
        && (t.b_min..=t.b_max).contains(&b)
}

struct Case<'a> {
    source: &'a Sample,
    condition: usize,
    pixels: Vec<Lab>,
}
impl Case<'_> {
    fn hit(&self, ts: &[LabThreshold]) -> f32 {
        self.pixels
            .iter()
            .filter(|&&p| ts.iter().any(|t| matches(p, t)))
            .count() as f32
            / self.pixels.len() as f32
    }
}

// Deterministic median split along the axis with the widest spread.
// Keep separate LAB boxes for dark and bright modes instead of filling the gap.
fn split(groups: &mut Vec<Vec<Lab>>) -> bool {
    let mut best = (0, 0, 0);
    for (i, g) in groups.iter().enumerate() {
        for axis in 0..3 {
            let lo = g.iter().map(|p| p[axis]).min().unwrap();
            let hi = g.iter().map(|p| p[axis]).max().unwrap();
            if hi - lo > best.0 {
                best = (hi - lo, i, axis)
            }
        }
    }
    let (span, index, axis) = best;
    if span == 0 {
        return false;
    }
    let g = &mut groups[index];
    g.sort_unstable_by_key(|p| p[axis]);
    let cut = (1..g.len())
        .filter(|&i| g[i - 1][axis] != g[i][axis])
        .min_by_key(|&i| (i * 2).abs_diff(g.len()))
        .unwrap();
    let tail = g.split_off(cut);
    groups.push(tail);
    true
}

fn candidates(group: &[Lab]) -> Vec<LabThreshold> {
    let channels: [Vec<i32>; 3] = std::array::from_fn(|k| {
        let mut v = group.iter().map(|p| p[k]).collect::<Vec<_>>();
        v.sort_unstable();
        v
    });
    [(0, 0), (0, 3), (1, 2), (3, 1), (6, 0)]
        .into_iter()
        .map(|(trim, margin)| {
            let n = group.len() * trim / 100;
            let range = |k: usize, lo: i32, hi: i32| {
                (
                    (channels[k][n] - margin).max(lo),
                    (channels[k][group.len() - 1 - n] + margin).min(hi),
                )
            };
            let (l_min, l_max) = range(0, 0, 100);
            let (a_min, a_max) = range(1, -128, 127);
            let (b_min, b_max) = range(2, -128, 127);
            LabThreshold {
                l_min,
                l_max,
                a_min,
                a_max,
                b_min,
                b_max,
            }
        })
        .collect()
}

fn fit(cases: &[Case], max: usize) -> Result<Vec<LabThreshold>, String> {
    let train: Vec<_> = cases.iter().filter(|c| !c.source.validation).collect();
    let points: Vec<Lab> = train
        .iter()
        .filter(|c| !c.source.background)
        .flat_map(|c| c.pixels.iter().copied())
        .collect();
    if points.is_empty() {
        return Err("请先添加参与调参的目标样本".into());
    }
    let mut groups = vec![points];
    let mut best = vec![];
    let mut loss = f32::INFINITY;
    loop {
        let sets: Vec<_> = groups.iter().map(|g| candidates(g)).collect();
        for i in 0..sets[0].len() {
            let ts: Vec<_> = sets.iter().map(|v| v[i]).collect();
            let mut worst = [0f32; 2];
            let mut sum = [0f32; 2];
            let mut count = [0u32; 2];
            for c in &train {
                let k = c.source.background as usize;
                let hit = c.hit(&ts);
                let err = if k == 1 { hit } else { 1. - hit };
                worst[k] = worst[k].max(err);
                let weight = if c.condition == 0 { 5 } else { 1 };
                sum[k] += err * weight as f32;
                count[k] += weight;
            }
            let avg = |i: usize| sum[i] / count[i].max(1) as f32;
            // Penalize large boxes that also accept unobserved colors between modes.
            let volume: f32 = ts
                .iter()
                .map(|t| {
                    ((t.l_max - t.l_min + 1) * (t.a_max - t.a_min + 1) * (t.b_max - t.b_min + 1))
                        as f32
                        / (101. * 256. * 256.)
                })
                .sum();
            let cost = 0.6 * volume
                + avg(0)
                + 2. * avg(1)
                + 0.55 * worst[0]
                + 0.8 * worst[1]
                + 0.001 * ts.len() as f32;
            if cost < loss {
                loss = cost;
                best = ts;
            }
        }
        if groups.len() >= max || !split(&mut groups) {
            break;
        }
    }
    Ok(best)
}

#[derive(Serialize)]
struct Row {
    condition: &'static str,
    validation: bool,
    target_min: Option<f32>,
    background_max: Option<f32>,
}
#[derive(Serialize)]
struct Report {
    thresholds: Vec<LabThreshold>,
    python: String,
    maixpy: String,
    results: Vec<Row>,
    real_samples: Vec<Value>,
    warnings: Vec<String>,
}

fn analyze(
    samples: &[Sample],
    max: usize,
    manual: Option<Vec<LabThreshold>>,
) -> Result<Report, String> {
    if samples.is_empty() {
        return Err("样本库为空".into());
    }
    if !(1..=6).contains(&max) {
        return Err("阈值组数须为 1–6".into());
    }
    let mut cases = vec![];
    for s in samples {
        for condition in 0..CONDITIONS.len() {
            cases.push(Case {
                source: s,
                condition,
                pixels: s
                    .pixels
                    .iter()
                    .enumerate()
                    .map(|(i, &p)| simulate(p, i, condition))
                    .collect(),
            });
        }
    }
    let thresholds = match manual {
        None => fit(&cases, max)?,
        Some(t) => {
            if t.is_empty()
                || t.len() > 6
                || t.iter().any(|v| {
                    v.l_min < 0
                        || v.l_max > 100
                        || v.l_min > v.l_max
                        || v.a_min < -128
                        || v.a_max > 127
                        || v.a_min > v.a_max
                        || v.b_min < -128
                        || v.b_max > 127
                        || v.b_min > v.b_max
                })
            {
                return Err("无效 LAB 阈值".into());
            }
            t
        }
    };
    let mut results = vec![];
    let mut warnings = vec![];
    for validation in [false, true] {
        for (i, &condition) in CONDITIONS.iter().enumerate() {
            let mut row = Row {
                condition,
                validation,
                target_min: None,
                background_max: None,
            };
            for case in cases
                .iter()
                .filter(|c| c.condition == i && c.source.validation == validation)
            {
                let hit = case.hit(&thresholds);
                if case.source.background {
                    row.background_max = Some(hit.max(row.background_max.unwrap_or(0.)))
                } else {
                    row.target_min = Some(hit.min(row.target_min.unwrap_or(1.)))
                }
            }
            if row.target_min.is_some() || row.background_max.is_some() {
                results.push(row);
            }
        }
    }
    if !samples.iter().any(|s| s.background && !s.validation) {
        warnings.push("缺少训练背景，无法优化背景误检".into())
    }
    if !samples.iter().any(|s| s.validation && !s.background)
        || !samples.iter().any(|s| s.validation && s.background)
    {
        warnings.push("请用新场地的目标和背景做独立验证".into())
    }
    if results.iter().any(|r| {
        r.target_min.is_some_and(|v| v < 0.85) || r.background_max.is_some_and(|v| v > 0.05)
    }) {
        warnings.push("有场景目标命中低于 85% 或背景命中超过 5%，请复核".into())
    }
    let real_samples=cases.iter().filter(|c|c.condition==0).map(|c|json!({"id":c.source.id,"scene":c.source.scene,"background":c.source.background,"validation":c.source.validation,"hit":c.hit(&thresholds)})).collect();
    let tuples = thresholds
        .iter()
        .map(|t| t.to_openmv_tuple())
        .collect::<Vec<_>>()
        .join(",\n    ");
    let python=format!("thresholds = [\n    {tuples}\n]\nblobs = img.find_blobs(thresholds, pixels_threshold=20, area_threshold=20, merge=True, margin=1)");
    let lists = tuples.replace('(', "[").replace(')', "]");
    let maixpy = format!(
        "thresholds = [\n    {lists}\n]\nblobs = img.find_blobs(thresholds, pixels_threshold=20)"
    );
    Ok(Report {
        maixpy,
        thresholds,
        python,
        results,
        real_samples,
        warnings,
    })
}

pub fn definition() -> Value {
    json!({
        "name":"openmv_lighting_lab",
        "description":"Persist labeled RGB samples across venues, optimize LAB boxes and stress-test shadows. Capture uses latest cached frame; pass seq to reject a changed frame. Set validation=true for held-out scenes. test accepts thresholds from optimize. Rates are sampled pixel fractions, not object accuracy.",
        "inputSchema":{"type":"object","required":["action"],"properties":{
            "action":{"type":"string","enum":["list","capture","remove","optimize","test"]},
            "scene":{"type":"string","description":"Required for capture. One library per HTTP port, use one target color."},
            "role":{"type":"string","enum":["target","background"]},
            "validation":{"type":"boolean","default":false},
            "seq":{"type":"integer"},
            "roi":{"type":"object","required":["x","y","w","h"],"properties":{
                "x":{"type":"integer"},"y":{"type":"integer"},"w":{"type":"integer"},"h":{"type":"integer"}
            }},
            "id":{"type":"integer","description":"Sample ID for remove"},
            "max_groups":{"type":"integer","minimum":1,"maximum":6,"default":4},
            "thresholds":{"type":"array","description":"Required for test. Reuse optimize thresholds unchanged.","items":{"type":"object","properties":{
                "l_min":{"type":"integer"},"l_max":{"type":"integer"},"a_min":{"type":"integer"},"a_max":{"type":"integer"},"b_min":{"type":"integer"},"b_max":{"type":"integer"}
            }}}
        }}
    })
}

pub fn run(shared: &AppShared, args: &Value) -> Result<Value, String> {
    let store = shared
        .read()
        .map_err(|_| "state unavailable")?
        .lighting
        .clone();
    let lock = || store.lock().map_err(|_| "library unavailable");
    match args["action"].as_str() {
        Some("list") => {
            let items:Vec<_>=lock()?.snapshot()?.iter().map(|s|json!({"id":s.id,"scene":s.scene,"role":if s.background{"background"}else{"target"},"validation":s.validation,"seq":s.seq,"ts_ms":s.ts_ms})).collect();
            Ok(json!({"samples":items}))
        }
        Some("capture") => {
            let frame = shared
                .read()
                .map_err(|_| "state unavailable")?
                .frame
                .clone()
                .ok_or("no cached frame")?;
            if args
                .get("seq")
                .is_some_and(|v| v.as_u64() != Some(frame.seq))
            {
                return Err("frame changed".into());
            }
            let background = match args["role"].as_str() {
                Some("target") => false,
                Some("background") => true,
                _ => return Err("role required".into()),
            };
            let roi = serde_json::from_value(args["roi"].clone()).map_err(|e| e.to_string())?;
            let validation = match args.get("validation") {
                None => false,
                Some(v) => v.as_bool().ok_or("invalid validation")?,
            };
            let ids = lock()?.add(
                &frame,
                &[(roi, background)],
                args["scene"].as_str().ok_or("scene required")?,
                validation,
            )?;
            Ok(json!({"id":ids[0],"seq":frame.seq,"ts_ms":frame.ts_ms}))
        }
        Some("remove") => {
            lock()?.remove(args["id"].as_u64().ok_or("id required")?)?;
            Ok(json!({"removed":args["id"]}))
        }
        Some("optimize" | "test") => {
            let max = match args.get("max_groups") {
                None => 4,
                Some(v) => v.as_u64().ok_or("invalid max_groups")? as usize,
            };
            let manual = if args["action"] == "test" {
                Some(
                    serde_json::from_value(args["thresholds"].clone())
                        .map_err(|e| e.to_string())?,
                )
            } else {
                None
            };
            let samples = lock()?.snapshot()?;
            Ok(json!(analyze(&samples, max, manual)?))
        }
        _ => Err("invalid action".into()),
    }
}

pub struct Panel {
    pub open: bool,
    scene: String,
    validation: bool,
    max: usize,
    revision: u64,
    result: Option<Report>,
    message: String,
    job: Option<std::thread::JoinHandle<Result<Report, String>>>,
    preview: Option<(u64, egui::TextureHandle)>,
}

impl Default for Panel {
    fn default() -> Self {
        Self {
            open: false,
            scene: "场地 1".into(),
            validation: false,
            max: 4,
            revision: 0,
            result: None,
            message: String::new(),
            job: None,
            preview: None,
        }
    }
}

impl Panel {
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        shared: &AppShared,
        frame: Option<&FrameData>,
        regions: &[(LabBatchRegion, bool)],
        current: Option<LabThreshold>,
    ) {
        if !self.open {
            return;
        }
        let Ok(state) = shared.read() else { return };
        let board = state.board;
        let store = state.lighting.clone();
        drop(state);
        let Ok(mut bank) = store.lock() else { return };
        if self.revision != bank.revision {
            self.revision = bank.revision;
            self.result = None;
            self.job = None;
            self.preview = None;
        }
        if let Some(job) = &self.job {
            if job.is_finished() {
                let res = self
                    .job
                    .take()
                    .unwrap()
                    .join()
                    .unwrap_or_else(|_| Err("分析失败".into()));
                match res {
                    Ok(r) => self.result = Some(r),
                    Err(e) => self.message = e,
                }
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(60));
            }
        }
        egui::Window::new("多场地 LAB · 阴影测试")
            .open(&mut self.open)
            .default_width(460.)
            .vscroll(true)
            .show(ctx, |ui| {
                if let Some(e) = &bank.error {
                    ui.colored_label(egui::Color32::LIGHT_RED, e);
                    return;
                }
                ui.label("每个端口标定一种目标色。空格冻结后，绿框选目标，Shift 拖红框选背景。");
                ui.horizontal(|ui| {
                    ui.label("场地");
                    ui.add(egui::TextEdit::singleline(&mut self.scene).desired_width(160.));
                    ui.checkbox(&mut self.validation, "仅验证（不调参）");
                });
                ui.horizontal_wrapped(|ui| {
                    for (label, kind) in [("保存绿框", false), ("保存全部红框", true)] {
                        if ui
                            .add_enabled(
                                frame.is_some() && regions.iter().any(|r| r.1 == kind),
                                egui::Button::new(label),
                            )
                            .clicked()
                        {
                            let selected: Vec<_> =
                                regions.iter().filter(|r| r.1 == kind).cloned().collect();
                            self.message = match bank.add(
                                frame.unwrap(),
                                &selected,
                                &self.scene,
                                self.validation,
                            ) {
                                Ok(ids) => format!("已保存 {} 个样本", ids.len()),
                                Err(e) => e,
                            };
                        }
                    }
                    ui.label(format!("{}/64", bank.samples.len()));
                });
                let mut remove = None;
                egui::ScrollArea::vertical()
                    .max_height(112.)
                    .id_salt("sample_list")
                    .show(ui, |ui| {
                        for s in &bank.samples {
                            ui.horizontal(|ui| {
                                let p = s.pixels[128];
                                ui.colored_label(egui::Color32::from_rgb(p[0], p[1], p[2]), "■");
                                ui.label(format!(
                                    "#{}  {}  {}  {}",
                                    s.id,
                                    s.scene,
                                    if s.background { "背景" } else { "目标" },
                                    if s.validation { "验证" } else { "调参" }
                                ));
                                if let Some(r) = &self.result {
                                    if let Some(v) = r
                                        .real_samples
                                        .iter()
                                        .find(|v| v["id"] == s.id)
                                        .and_then(|v| v["hit"].as_f64())
                                    {
                                        ui.label(format!("{:.1}%", v * 100.));
                                    }
                                }
                                if ui.small_button("移除").clicked() {
                                    remove = Some(s.id)
                                }
                            });
                        }
                    });
                if let Some(id) = remove {
                    self.message = bank.remove(id).err().unwrap_or_default();
                }
                if self.revision != bank.revision {
                    ctx.request_repaint();
                    return;
                }
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.add(egui::Slider::new(&mut self.max, 1..=6).text("最多组数"));
                    let busy = self.job.is_some();
                    let fit = ui
                        .add_enabled(!busy, egui::Button::new("联合优化"))
                        .clicked();
                    let test = ui
                        .add_enabled(
                            !busy && current.is_some(),
                            egui::Button::new("测试当前单阈值"),
                        )
                        .clicked();
                    if fit || test {
                        let samples = bank.samples.clone();
                        let max = self.max;
                        let manual = if test { current.map(|t| vec![t]) } else { None };
                        self.message.clear();
                        self.result = None;
                        self.preview = None;
                        self.job = Some(std::thread::spawn(move || analyze(&samples, max, manual)));
                        ctx.request_repaint();
                    }
                    if busy {
                        ui.spinner();
                    }
                });
                if !self.message.is_empty() {
                    ui.label(&self.message);
                }
                let Some(report) = &self.result else { return };
                for msg in &report.warnings {
                    ui.colored_label(egui::Color32::YELLOW, msg);
                }
                ui.label("像素命中率 · 目标取最低值，背景取最高值。除实拍外均为模拟。");
                egui::Grid::new("illumination")
                    .striped(true)
                    .show(ui, |ui| {
                        for h in ["条件", "调参目标", "调参背景", "验证目标", "验证背景"]
                        {
                            ui.strong(h);
                        }
                        ui.end_row();
                        for (i, name) in [
                            "实拍",
                            "局部阴影",
                            "暗光",
                            "深阴影",
                            "强光",
                            "暖光",
                            "冷光",
                            "局部高光",
                            "噪声",
                            "冷色阴影",
                        ]
                        .iter()
                        .enumerate()
                        {
                            ui.label(*name);
                            for valid in [false, true] {
                                let row = report.results.iter().find(|r| {
                                    r.validation == valid && r.condition == CONDITIONS[i]
                                });
                                for (j, value) in [
                                    row.and_then(|r| r.target_min),
                                    row.and_then(|r| r.background_max),
                                ]
                                .iter()
                                .enumerate()
                                {
                                    if let Some(v) = value {
                                        let bad = if j == 0 { *v < 0.85 } else { *v > 0.05 };
                                        ui.colored_label(
                                            if bad {
                                                egui::Color32::LIGHT_RED
                                            } else {
                                                egui::Color32::LIGHT_GREEN
                                            },
                                            format!("{:.1}%", v * 100.),
                                        );
                                    } else {
                                        ui.label("—");
                                    }
                                }
                            }
                            ui.end_row();
                        }
                    });
                if board != crate::workspace::Board::Maix
                    && ui.button(format!("复制 {} Python", board.name())).clicked()
                {
                    ctx.copy_text(report.python.clone());
                }
                if board == crate::workspace::Board::Maix
                    && ui.button("复制 MaixPy · MaixCam").clicked()
                {
                    ctx.copy_text(report.maixpy.clone());
                }
                ui.monospace(if board == crate::workspace::Board::Maix {
                    &report.maixpy
                } else {
                    &report.python
                });
                if let Some(f) = frame {
                    ui.collapsing("多阈值命中预览 · 当前画面", |ui| {
                        if self.preview.as_ref().map(|v| v.0) != Some(f.seq) {
                            let step =
                                f.width.div_ceil(400).max(f.height.div_ceil(300)).max(1) as usize;
                            let mut pixels = vec![];
                            for row in f.rgb.chunks_exact(f.width as usize * 3).step_by(step) {
                                for p in row.chunks_exact(3).step_by(step) {
                                    let (l, a, b) = rgb_to_openmv_lab_fast(p[0], p[1], p[2]);
                                    pixels.push(
                                        if report.thresholds.iter().any(|t| matches([l, a, b], t)) {
                                            egui::Color32::from_rgb(p[0], p[1], p[2])
                                        } else {
                                            egui::Color32::BLACK
                                        },
                                    );
                                }
                            }
                            let size = [
                                (f.width as usize).div_ceil(step),
                                (f.height as usize).div_ceil(step),
                            ];
                            self.preview = Some((
                                f.seq,
                                ctx.load_texture(
                                    "lighting_mask",
                                    egui::ColorImage { size, pixels },
                                    Default::default(),
                                ),
                            ));
                        }
                        if let Some((_, tex)) = &self.preview {
                            ui.image(tex);
                        }
                    });
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(id: u64, color: Rgb, bg: bool, validation: bool) -> Sample {
        Sample {
            id,
            scene: format!("site-{id}"),
            background: bg,
            validation,
            seq: id,
            ts_ms: id,
            pixels: vec![color; 256],
        }
    }

    #[test]
    fn shadow_and_unseen_venue() {
        let red = [212, 40, 30];
        let train = vec![
            sample(1, red, false, false),
            sample(2, [30, 140, 65], true, false),
        ];
        let base = analyze(&train, 4, None).unwrap();
        let mut all = train;
        all.push(sample(3, [110, 21, 16], false, true));
        all.push(sample(4, [15, 90, 30], true, true));
        let report = analyze(&all, 4, None).unwrap();
        assert_eq!(base.thresholds, report.thresholds);
        assert_eq!(report.results.len(), 20);
        let original = report
            .results
            .iter()
            .find(|r| r.condition == "original" && r.validation)
            .unwrap();
        assert_eq!(original.target_min, Some(1.));
        assert_eq!(original.background_max, Some(0.));
        let shadow = report
            .results
            .iter()
            .find(|r| r.condition == "partial_shadow" && !r.validation)
            .unwrap();
        assert_eq!(shadow.target_min, Some(1.));
        let narrow = candidates(&[simulate(red, 0, 0)])[0];
        let before = analyze(&all, 1, Some(vec![narrow])).unwrap();
        assert!(before.results[1].target_min.unwrap() < 0.6);
        assert!(report.python.contains("merge=True"));
        println!(
            "groups={} partial shadow {:?} -> {:?}, holdout {:?}",
            report.thresholds.len(),
            before.results[1].target_min,
            shadow.target_min,
            original.target_min
        );
    }

    #[test]
    fn multiple_boxes_exclude_intermediate_distractor() {
        let a = sample(1, [200, 30, 20], false, false);
        let b = sample(2, [80, 10, 5], false, false);
        let bg = sample(3, [100, 60, 30], true, false);
        let case = |s, p| Case {
            source: s,
            condition: 0,
            pixels: vec![p; 256],
        };
        let cases = [
            case(&a, [50, 70, 60]),
            case(&b, [20, 30, 20]),
            case(&bg, [40, 35, 55]),
        ];
        let one = fit(&cases, 1).unwrap();
        let many = fit(&cases, 4).unwrap();
        assert_eq!(many.len(), 2);
        assert_eq!(cases[2].hit(&one), 1.);
        assert_eq!(cases[2].hit(&many), 0.);
        assert_eq!(cases[0].hit(&many) + cases[1].hit(&many), 2.);
    }

    #[test]
    fn panel_and_tool_discovery() {
        let shared = AppShared::default();
        let (tx, _) = std::sync::mpsc::channel();
        let list = crate::mcp::handle_mcp_jsonrpc(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
            &shared,
            &tx,
        )
        .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 22);
        assert!(tools.iter().any(|v| v["name"] == "openmv_lighting_lab"));
        let samples = vec![
            sample(1, [220, 40, 10], false, false),
            sample(2, [0, 100, 20], true, true),
        ];
        let report = analyze(&samples, 4, None).unwrap();
        shared.read().unwrap().lighting.lock().unwrap().samples = samples;
        let mut panel = Panel {
            open: true,
            result: Some(report),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let out = ctx.run(Default::default(), |ctx| {
                panel.show(ctx, &shared, None, &[], None)
            });
            assert!(!out.shapes.is_empty());
        }
    }

    #[test]
    fn mcp_library_round_trip() {
        let shared = AppShared::default();
        let path = std::env::temp_dir().join(format!(
            "omv-light-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = shared.read().unwrap().lighting.clone();
        *store.lock().unwrap() = Library::load(path.clone());
        shared.write().unwrap().frame = Some(Arc::new(FrameData {
            width: 2,
            height: 1,
            rgb: vec![220, 50, 10, 20, 140, 20],
            jpeg: None,
            seq: 23,
            ts_ms: 42,
            log_cursor: 0,
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        let call = |args: Value| {
            let request = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"openmv_lighting_lab","arguments":args}});
            let reply = crate::mcp::handle_mcp_jsonrpc(&request.to_string(), &shared, &tx).unwrap();
            assert_eq!(reply["result"]["isError"], false, "{reply}");
            serde_json::from_str::<Value>(reply["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap()
        };
        for (x, role) in ["target", "background"].iter().enumerate() {
            call(
                json!({"action":"capture","scene":"A","role":role,"seq":23,"roi":{"x":x,"y":0,"w":1,"h":1}}),
            );
        }
        *store.lock().unwrap() = Library::load(path.clone());
        let list = call(json!({"action":"list"}));
        assert_eq!(list["samples"].as_array().unwrap().len(), 2);
        let optimized = call(json!({"action":"optimize"}));
        let test = call(json!({"action":"test","thresholds":optimized["thresholds"]}));
        assert_eq!(optimized, test);
        call(json!({"action":"remove","id":1}));
        assert!(run(&shared, &json!({"action":"optimize"})).is_err());
        assert!(run(&shared, &json!({"action":"test","thresholds":[]})).is_err());
        assert!(run(&shared, &json!({"action":"capture","seq":22})).is_err());
        assert!(rx.try_recv().is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn invalid_rois_and_unsaved_changes() {
        let mut bank = Library::default();
        let f = FrameData {
            width: 1,
            height: 1,
            rgb: vec![1, 2, 3],
            jpeg: None,
            seq: 1,
            ts_ms: 1,
            log_cursor: 0,
        };
        let r = |w| serde_json::from_value(json!({"x":0,"y":0,"w":w,"h":1})).unwrap();
        assert!(bank
            .add(&f, &[(r(1), false), (r(2), true)], "test", false)
            .is_err());
        assert!(bank.samples.is_empty());
        assert!(analyze(&[], 1, None).is_err());
        assert!(analyze(&[sample(1, [0; 3], false, true)], 4, None).is_err());
    }
}
