use crate::workspace::Board;
use crate::config::{exe_dir, AppConfig};
use crate::dfu::{spawn_firmware_update, spawn_online_firmware_update};
use crate::editor::{
    replace_or_insert_lab_threshold, show_python_editor, OPENMV_TEMPLATES,
};
use crate::lab::{
    compute_auto_lab, compute_lab_mask, compute_pixel_roi_lab_stats, compute_roi_lab,
    rgb_to_openmv_lab_fast, simulate_lab_blobs, LabBatchRegion,
};
use crate::recorder::AviMjpegRecorder;
use crate::server::{
    clean_abs_path, create_dataset_session_dir, next_fs_req_id, refresh_cached_serial_ports,
    run_fs_probe,
};
use crate::state::{AppShared, FrameData, LabThreshold, WorkerCommand};
use crate::util::{
    base64_decode, build_fs_delete_script, build_fs_list_script, build_fs_read_script,
    build_fs_write_script,
};
use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_BAUD_RATE: u32 = 921_600;
const FILE_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Debug)]
struct FsEntryItem {
    name: String,
    is_dir: bool,
    size: u64,
}

#[derive(Default)]
struct FsManagerState {
    busy: bool,
    status: String,
    space_info: String,
    entries: Vec<FsEntryItem>,
}

#[derive(Clone, Debug)]
struct PortItem {
    port_name: String,
    label: String,
    is_openmv: bool,
}

#[derive(Clone, Copy, Debug)]
struct NormalizedRoi {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

#[derive(Clone, Copy, Debug)]
struct HoverPixelInfo {
    x: u32,
    y: u32,
    r: u8,
    g: u8,
    b: u8,
    l: i32,
    a: i32,
    bv: i32,
}

pub struct OpenMvApp {
    board: Board,
    shared: AppShared,
    cmd_tx: Sender<WorkerCommand>,
    http_port: u16,
    config: AppConfig,

    // Serial port selection (synced asynchronously from background port scanner)
    ports: Vec<PortItem>,
    last_ports_version: u64,
    selected_port: String,
    auto_reconnect: bool,
    auto_connect_on_start: bool,

    // Built-in Python code editor & file watcher
    show_editor: bool,
    script_path: Option<PathBuf>,
    code_buffer: String,
    code_dirty: bool,
    last_synced_editor_rev: u64,
    watch_auto_push: bool,
    last_script_mtime: Option<SystemTime>,
    last_poll_instant: Instant,

    // Frame texture cache + freeze + Black-Box Time Machine + LAB mask/blob preview
    texture: Option<egui::TextureHandle>,
    last_rendered_key: (u64, bool, bool, bool, Option<LabThreshold>),
    frozen_frame: Option<Arc<FrameData>>,
    maix: crate::maix::Panel,
    inputs: crate::inputs::Panel,
    lighting_panel: crate::lighting::Panel,
    replay_frames: Vec<Arc<FrameData>>,
    history_job: Option<std::thread::JoinHandle<Result<crate::history_lab::Report, String>>>,
    history_report: Option<Result<crate::history_lab::Report, String>>,
    replay_idx: usize,
    mask_preview: bool,
    mask_overlay: bool,
    blob_sim_preview: bool,
    mask_hit_ratio: f32,
    mask_blob_count: usize,
    mask_noise_count: usize,

    // Mouse ROI drag (left=target green, Shift+left=background red), LAB picker, crosshair & hover pixel microscope
    roi: Option<NormalizedRoi>,
    bg_rois: Vec<NormalizedRoi>,
    dragging_roi: bool,
    dragging_bg_roi: bool,
    robust_lab_mode: bool,
    manual_lab_override: bool,
    roi_lab: Option<LabThreshold>,
    target_px: Option<(u32, u32)>,
    release_strip_debug: bool,
    copy_feedback_until: Option<Instant>,
    hover_pixel: Option<HoverPixelInfo>,

    // Pure-Rust AVI-MJPEG recorder
    recorder: Option<AviMjpegRecorder>,
    last_recorded_seq: u64,

    // Bottom panel tab: false=Logs, true=Serial Plotter
    bottom_tab_plotter: bool,

    // Onboard Flash/SD file manager window
    show_fs_window: bool,
    fs_state: Arc<Mutex<FsManagerState>>,

    // Dataset capture pacing
    dataset_interval_ms: u64,
    last_dataset_save: Instant,
    last_dataset_seq: u64,
}

impl OpenMvApp {
    pub fn new(
        board:Board,
        shared: AppShared,
        cmd_tx: Sender<WorkerCommand>,
        http_port: u16,
    ) -> Self {
        let cfg = AppConfig::load(http_port);
        let (initial_code, initial_mtime) = match cfg.last_script.as_ref() {
            Some(path) => match std::fs::read_to_string(path) {
                Ok(text) => (
                    text,
                    std::fs::metadata(path)
                        .ok()
                        .and_then(|m| m.modified().ok()),
                ),
                Err(_) => (board.template().to_owned(), None),
            },
            None => (board.template().to_owned(), None),
        };

        let mut app = Self {
            board,
            shared,
            cmd_tx,
            http_port,
            selected_port: cfg.last_port.clone(),
            auto_reconnect: cfg.auto_reconnect,
            auto_connect_on_start: cfg.auto_connect_on_start,
            show_editor: cfg.show_editor,
            script_path: cfg.last_script.clone(),
            code_buffer: initial_code,
            code_dirty: false,
            last_synced_editor_rev: 0,
            watch_auto_push: cfg.watch_auto_push,
            dataset_interval_ms: cfg.dataset_interval_ms.clamp(50, 10_000),
            config: cfg,
            ports: Vec::new(),
            last_ports_version: 0,
            last_script_mtime: initial_mtime,
            last_poll_instant: Instant::now(),
            texture: None,
            last_rendered_key: (0, false, false, false, None),
            frozen_frame: None,
            maix: Default::default(),
            inputs: Default::default(),
            lighting_panel: Default::default(),
            replay_frames: Vec::new(),
            history_job: None,
            history_report: None,
            replay_idx: 0,
            mask_preview: false,
            mask_overlay: true,
            blob_sim_preview: true,
            mask_hit_ratio: 0.0,
            mask_blob_count: 0,
            mask_noise_count: 0,
            roi: None,
            bg_rois: Vec::new(),
            dragging_roi: false,
            dragging_bg_roi: false,
            robust_lab_mode: true,
            manual_lab_override: false,
            roi_lab: None,
            target_px: None,
            release_strip_debug: true,
            copy_feedback_until: None,
            hover_pixel: None,
            recorder: None,
            last_recorded_seq: 0,
            bottom_tab_plotter: false,
            show_fs_window: false,
            fs_state: Arc::new(Mutex::new(FsManagerState::default())),
            last_dataset_save: Instant::now(),
            last_dataset_seq: 0,
        };

        app.sync_editor_to_shared();
        app.inputs.board = board;
        if board != Board::OpenMv {return app;}
        app.refresh_ports();
        let _ = app
            .cmd_tx
            .send(WorkerCommand::SetAutoReconnect(app.auto_reconnect));

        // Startup auto-connect if enabled and a port is available
        if app.auto_connect_on_start && !app.selected_port.is_empty() {
            let _ = app.cmd_tx.send(WorkerCommand::Connect {
                port_name: app.selected_port.clone(),
                baud_rate: DEFAULT_BAUD_RATE,
            });
        }

        app
    }

    fn sync_editor_to_shared(&mut self) {
        if let Ok(mut st) = self.shared.write() {
            st.editor_code = self.code_buffer.clone();
            st.editor_file = self.script_path.as_ref().map(|p| p.display().to_string());
            st.editor_revision = st.editor_revision.wrapping_add(1);
            self.last_synced_editor_rev = st.editor_revision;
        }
    }

    fn save_config(&mut self) {
        self.config.last_port = self.selected_port.clone();
        self.config.last_script = self.script_path.clone();
        self.config.watch_auto_push = self.watch_auto_push;
        self.config.auto_reconnect = self.auto_reconnect;
        self.config.auto_connect_on_start = self.auto_connect_on_start;
        self.config.show_editor = self.show_editor;
        self.config.dataset_interval_ms = self.dataset_interval_ms;
        self.config.save(self.http_port);
    }

    /// Trigger an asynchronous serial port refresh off the UI thread.
    fn refresh_ports(&mut self) {
        let sh = Arc::clone(&self.shared);
        std::thread::spawn(move || {
            let _ = refresh_cached_serial_ports(&sh);
        });
    }

    /// Sync cached ports from background scanner with zero blocking on the UI thread.
    fn sync_ports_from_shared(&mut self) {
        let Ok(st) = self.shared.read() else {
            return;
        };
        if st.ports_version == self.last_ports_version && !self.ports.is_empty() {
            return;
        }
        self.last_ports_version = st.ports_version;
        let items: Vec<PortItem> = st
            .cached_ports
            .iter()
            .map(|p| PortItem {
                port_name: p.port_name.clone(),
                label: p.label.clone(),
                is_openmv: p.is_openmv,
            })
            .collect();
        let still_exists = items.iter().any(|i| i.port_name == self.selected_port);
        if !still_exists {
            self.selected_port = items
                .first()
                .map(|i| i.port_name.clone())
                .unwrap_or_default();
        }
        self.ports = items;
    }

    fn open_script_dialog(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("Python Script", &["py"])
            .pick_file()
        {
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    self.code_buffer = text;
                    self.code_dirty = false;
                    self.sync_editor_to_shared();
                    self.last_script_mtime = std::fs::metadata(&path)
                        .ok()
                        .and_then(|m| m.modified().ok());
                    self.script_path = Some(path);
                    self.save_config();
                }
                Err(e) => {
                    if let Ok(mut st) = self.shared.write() {
                        st.push_system_log(format!("[错误] 打开脚本失败: {e}"));
                    }
                }
            }
        }
    }

    fn save_script_to_disk(&mut self, force_dialog: bool, connected: bool) {
        let target = if force_dialog || self.script_path.is_none() {
            let default_name = self
                .script_path
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("main.py");
            rfd::FileDialog::new()
                .set_file_name(default_name)
                .add_filter("Python Script", &["py"])
                .save_file()
        } else {
            self.script_path.clone()
        };

        let Some(path) = target else {
            return;
        };

        match std::fs::write(&path, &self.code_buffer) {
            Ok(()) => {
                self.code_dirty = false;
                self.last_script_mtime = std::fs::metadata(&path)
                    .ok()
                    .and_then(|m| m.modified().ok());
                self.script_path = Some(path.clone());
                self.save_config();
                if let Ok(mut st) = self.shared.write() {
                    st.push_system_log(format!("[编辑器] 已保存脚本: {}", path.display()));
                }
                if self.watch_auto_push && connected {
                    self.push_current_script();
                }
            }
            Err(e) => {
                if let Ok(mut st) = self.shared.write() {
                    st.push_system_log(format!("[错误] 保存脚本失败: {e}"));
                }
            }
        }
    }

    fn push_current_script(&self) {
        if self.code_buffer.trim().is_empty() {
            if let Ok(mut st) = self.shared.write() {
                st.push_system_log("[提示] 当前脚本为空，无法运行");
            }
            return;
        }
        let _ = self.cmd_tx.send(WorkerCommand::ExecScript {
            script: self.code_buffer.clone(),
        });
    }

    fn deploy_current_script(&self) {
        if self.code_buffer.trim().is_empty() {
            if let Ok(mut st) = self.shared.write() {
                st.push_system_log("[提示] 当前脚本为空，无法写入 main.py");
            }
            return;
        }
        let mut script = self.code_buffer.clone();
        if self.release_strip_debug {
            let mut patched = false;
            let mut out = String::with_capacity(script.len());
            for line in script.lines() {
                let t = line.trim_start();
                if t.starts_with("DRAW_OVERLAY = True") || t.starts_with("DRAW_OVERLAY=True") {
                    let indent = &line[..line.len() - t.len()];
                    out.push_str(indent);
                    out.push_str("DRAW_OVERLAY = False  # auto-disabled on Flash deploy\n");
                    patched = true;
                } else if t.starts_with("DEBUG = True") || t.starts_with("DEBUG=True") {
                    let indent = &line[..line.len() - t.len()];
                    out.push_str(indent);
                    out.push_str("DEBUG = False  # auto-disabled on Flash deploy\n");
                    patched = true;
                } else {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            if patched {
                script = out;
                if let Ok(mut st) = self.shared.write() {
                    st.push_system_log("[正式版隔离] 已自动关闭烧录脚本中的 DRAW_OVERLAY / DEBUG 调试开关（RAM 调试不受影响）");
                }
            }
        }
        let _ = self.cmd_tx.send(WorkerCommand::DeployScript {
            script,
            reset: true,
        });
    }

    fn poll_script_watcher(&mut self, connected: bool) {
        if !self.watch_auto_push {
            return;
        }
        let Some(path) = self.script_path.clone() else {
            return;
        };
        if self.last_poll_instant.elapsed() < FILE_POLL_INTERVAL {
            return;
        }
        self.last_poll_instant = Instant::now();

        if let Ok(meta) = std::fs::metadata(&path) {
            if let Ok(mtime) = meta.modified() {
                let changed = match self.last_script_mtime {
                    Some(prev) => mtime > prev,
                    None => {
                        self.last_script_mtime = Some(mtime);
                        false
                    }
                };
                if changed {
                    self.last_script_mtime = Some(mtime);
                    // Reload updated file from external editor (e.g. Zed / VS Code) into built-in editor too
                    let mut content = std::fs::read_to_string(&path);
                    if content.is_err() {
                        std::thread::sleep(Duration::from_millis(40));
                        content = std::fs::read_to_string(&path);
                    }
                    if let Ok(script) = content {
                        self.code_buffer = script;
                        self.code_dirty = false;
                        self.sync_editor_to_shared();
                        if connected {
                            if let Ok(mut st) = self.shared.write() {
                                st.push_system_log(format!(
                                    "[监听] 检测到外部保存，已同步并自动推送: {}",
                                    path.file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("script.py")
                                ));
                            }
                            self.push_current_script();
                        }
                    }
                }
            }
        }
    }

    fn tick_dataset_capture(&mut self, latest_frame: Option<&Arc<FrameData>>) {
        let Some(frame) = latest_frame else {
            return;
        };
        if frame.seq == self.last_dataset_seq {
            return;
        }

        let (active, dir_opt, interval_ms, count) = match self.shared.read() {
            Ok(st) => (
                st.dataset_active,
                st.dataset_dir.clone(),
                st.dataset_interval_ms,
                st.dataset_count,
            ),
            Err(_) => return,
        };
        if !active {
            return;
        }
        if self.last_dataset_save.elapsed() < Duration::from_millis(interval_ms) {
            return;
        }
        let Some(dir) = dir_opt else {
            return;
        };

        if let Ok(jpeg) = frame.to_jpeg_bytes() {
            let next_idx = count + 1;
            let file_path = dir.join(format!("{next_idx:04}.jpg"));
            if std::fs::write(&file_path, &jpeg).is_ok() {
                self.last_dataset_save = Instant::now();
                self.last_dataset_seq = frame.seq;
                if let Ok(mut st) = self.shared.write() {
                    st.dataset_count = next_idx;
                }
            }
        }
    }

    fn toggle_dataset_capture(&mut self) {
        let is_active = self
            .shared
            .read()
            .map(|st| st.dataset_active)
            .unwrap_or(false);
        if is_active {
            if let Ok(mut st) = self.shared.write() {
                st.dataset_active = false;
                let c = st.dataset_count;
                st.push_system_log(format!("[数据集] 已停止采集，共保存 {c} 张样本"));
            }
        } else {
            match create_dataset_session_dir() {
                Ok(dir) => {
                    let dir_str = clean_abs_path(dir.clone());
                    self.last_dataset_save =
                        Instant::now() - Duration::from_millis(self.dataset_interval_ms);
                    if let Ok(mut st) = self.shared.write() {
                        st.dataset_active = true;
                        st.dataset_dir = Some(dir);
                        st.dataset_count = 0;
                        st.dataset_interval_ms = self.dataset_interval_ms;
                        st.push_system_log(format!(
                            "[数据集] 开始采集 (每 {}ms) -> {dir_str}",
                            self.dataset_interval_ms
                        ));
                    }
                }
                Err(e) => {
                    if let Ok(mut st) = self.shared.write() {
                        st.push_system_log(format!("[错误] 创建数据集目录失败: {e}"));
                    }
                }
            }
        }
    }

    fn norm_roi_to_region(r: NormalizedRoi, w: u32, h: u32) -> LabBatchRegion {
        let x0 = ((r.x0.min(r.x1).clamp(0.0, 1.0) * w as f32).floor() as u32).min(w.saturating_sub(1));
        let x1 = ((r.x0.max(r.x1).clamp(0.0, 1.0) * w as f32).floor() as u32).min(w.saturating_sub(1));
        let y0 = ((r.y0.min(r.y1).clamp(0.0, 1.0) * h as f32).floor() as u32).min(h.saturating_sub(1));
        let y1 = ((r.y0.max(r.y1).clamp(0.0, 1.0) * h as f32).floor() as u32).min(h.saturating_sub(1));
        LabBatchRegion {
            name: None,
            role: None,
            x: x0,
            y: y0,
            w: x1.saturating_sub(x0) + 1,
            h: y1.saturating_sub(y0) + 1,
            trim: 0.0,
        }
    }

    fn update_roi_lab(&mut self, frame: &FrameData) {
        if self.manual_lab_override {
            return;
        }
        let new_lab = self.roi.and_then(|r| {
            if self.robust_lab_mode {
                let reg = Self::norm_roi_to_region(r, frame.width, frame.height);
                compute_pixel_roi_lab_stats(
                    &frame.rgb,
                    frame.width,
                    frame.height,
                    reg.x,
                    reg.y,
                    reg.x + reg.w.saturating_sub(1),
                    reg.y + reg.h.saturating_sub(1),
                    0.0,
                )
                .map(|s| s.robust_lab)
            } else {
                compute_roi_lab(&frame.rgb, frame.width, frame.height, r.x0, r.y0, r.x1, r.y1)
            }
        });
        if new_lab != self.roi_lab {
            self.roi_lab = new_lab;
            if let Ok(mut st) = self.shared.write() {
                st.roi_lab = new_lab;
            }
        }
    }

    fn run_gui_auto_lab(&mut self, frame: &FrameData) {
        let Some(target_norm) = self.roi else {
            return;
        };
        let target = Self::norm_roi_to_region(target_norm, frame.width, frame.height);
        let bgs: Vec<LabBatchRegion> = self
            .bg_rois
            .iter()
            .map(|&r| Self::norm_roi_to_region(r, frame.width, frame.height))
            .collect();
        if let Some(res) = compute_auto_lab(&frame.rgb, frame.width, frame.height, &target, &bgs, 0.85)
        {
            self.roi_lab = Some(res.threshold);
            self.manual_lab_override = true;
            self.mask_preview = true;
            if let Ok(mut st) = self.shared.write() {
                st.roi_lab = Some(res.threshold);
                st.push_system_log(format!(
                    "[Auto LAB] {} (目标召回 {:.1}%, 背景误检 {:.1}% -> {:.1}%)",
                    res.tuple,
                    res.target_recall * 100.0,
                    res.initial_bg_fp_ratio * 100.0,
                    res.background_fp_ratio * 100.0
                ));
            }
        }
    }

    fn history_window(&mut self, ctx: &egui::Context) {
        if self.history_job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(60));
        }
        if self.history_job.as_ref().is_some_and(|job| job.is_finished()) {
            if let Some(job) = self.history_job.take() {
                self.history_report = Some(job.join().unwrap_or_else(|_| Err("计算失败".into())));
            }
        }
        let Some(result) = &self.history_report else { return };
        let mut open = true;
        egui::Window::new("历史 LAB 验证").open(&mut open).show(ctx, |ui| {
            let r = match result {
                Err(e) => { ui.colored_label(egui::Color32::LIGHT_RED, e); return; }
                Ok(r) => r,
            };
            ui.label("固定选框抽样 · 目标命中 ≥ 85% · 有背景框时背景命中 ≤ 5%");
            ui.monospace(format!("原值  {}", r.baseline.to_openmv_tuple()));
            ui.monospace(format!("推荐  {}", r.tuple));
            egui::Grid::new("history_scores").striped(true).show(ui, |ui| {
                for h in ["范围", "通过帧", "目标命中", "背景命中"] { ui.strong(h); }
                ui.end_row();
                for (label, score) in [("全部 · 原值",&r.before), ("全部 · 推荐",&r.after),
                    ("验证 · 原值",&r.validation_before), ("验证 · 推荐",&r.validation_after)] {
                    ui.label(label);
                    ui.label(format!("{}/{}",score.passed,score.frames));
                    ui.label(format!("{:.1}%",score.target_ratio*100.));
                    ui.label(score.background_ratio.map(|v|format!("{:.1}%",v*100.)).unwrap_or_else(||"未选".into()));
                    ui.end_row();
                }
            });
            if r.validation_after.passed < r.validation_before.passed {
                ui.colored_label(egui::Color32::YELLOW, "验证帧通过数下降，建议保留原值");
            }
            ui.horizontal(|ui| {
                if ui.button("应用并预览").clicked() {
                    self.roi_lab = Some(r.threshold);
                    self.manual_lab_override = true;
                    self.mask_preview = true;
                    if let Ok(mut st) = self.shared.write() { st.roi_lab = self.roi_lab; }
                }
                if ui.button("复制 Python").clicked() { ctx.copy_text(r.python.clone()); }
                if !r.after.failed_seq.is_empty() && ui.button("下一异常帧").clicked() {
                    let n = self.replay_frames.len();
                    if let Some(i) = (1..=n).map(|d|(self.replay_idx+d)%n)
                        .find(|&i| r.after.failed_seq.contains(&self.replay_frames[i].seq)) {
                        self.replay_idx = i;
                        self.frozen_frame = Some(self.replay_frames[i].clone());
                    }
                }
            });
        });
        if !open { self.history_report = None; }
    }

    fn reset_history_report(&mut self) {
        self.history_job = None;
        self.history_report = None;
    }

    fn clear_roi(&mut self) {
        self.reset_history_report();
        self.roi = None;
        self.bg_rois.clear();
        self.target_px = None;
        self.dragging_roi = false;
        self.dragging_bg_roi = false;
        self.manual_lab_override = false;
        self.roi_lab = None;
        self.mask_preview = false;
        if let Ok(mut st) = self.shared.write() {
            st.roi_lab = None;
        }
    }

    fn toggle_freeze(&mut self, live_frame: Option<&Arc<FrameData>>) {
        if self.frozen_frame.is_some() {
            self.frozen_frame = None;
            self.reset_history_report();
            self.replay_frames.clear();
            self.replay_idx = 0;
        } else {
            let history: Vec<Arc<FrameData>> = self
                .shared
                .read()
                .ok()
                .map(|st| st.frame_history.iter().cloned().collect())
                .unwrap_or_default();
            if !history.is_empty() {
                self.replay_idx = history.len() - 1;
                self.frozen_frame = Some(Arc::clone(&history[self.replay_idx]));
                self.replay_frames = history;
            } else if let Some(f) = live_frame {
                self.replay_frames = vec![Arc::clone(f)];
                self.replay_idx = 0;
                self.frozen_frame = Some(Arc::clone(f));
            }
        }
    }

    fn toggle_recording(&mut self, frame: Option<&Arc<FrameData>>, fps: f32) {
        if let Some(rec) = self.recorder.take() {
            match rec.finish() {
                Ok((path, count)) => {
                    if let Ok(mut st) = self.shared.write() {
                        st.push_system_log(format!(
                            "[录像] 已保存 {count} 帧 -> {}",
                            clean_abs_path(path)
                        ));
                    }
                }
                Err(e) => {
                    if let Ok(mut st) = self.shared.write() {
                        st.push_system_log(format!("[错误] 封装录像失败: {e}"));
                    }
                }
            }
            return;
        }

        let Some(f) = frame else {
            if let Ok(mut st) = self.shared.write() {
                st.push_system_log("[提示] 当前无画面帧，无法开始录像");
            }
            return;
        };

        let dir = exe_dir().join("recordings");
        let _ = std::fs::create_dir_all(&dir);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let target = dir.join(format!("openmv_{ts}.avi"));
        let target_fps = (fps.round() as u32).clamp(10, 60);
        match AviMjpegRecorder::create(&target, f.width, f.height, target_fps) {
            Ok(rec) => {
                self.last_recorded_seq = 0;
                self.recorder = Some(rec);
                if let Ok(mut st) = self.shared.write() {
                    st.push_system_log(format!(
                        "[录像] 开始录制 AVI-MJPEG ({}x{} @{}fps) -> {}",
                        f.width,
                        f.height,
                        target_fps,
                        clean_abs_path(target)
                    ));
                }
            }
            Err(e) => {
                if let Ok(mut st) = self.shared.write() {
                    st.push_system_log(format!("[错误] 启动录像失败: {e}"));
                }
            }
        }
    }

    fn tick_recording(&mut self, live_frame: Option<&Arc<FrameData>>) {
        let (Some(rec), Some(frame)) = (self.recorder.as_mut(), live_frame) else {
            return;
        };
        if frame.seq == self.last_recorded_seq {
            return;
        }
        self.last_recorded_seq = frame.seq;
        if let Ok(jpg) = frame.to_jpeg_bytes() {
            let _ = rec.push_jpeg(&jpg);
        }
    }

    fn trigger_fs_list(&self, ctx: egui::Context) {
        let fs_state = Arc::clone(&self.fs_state);
        if let Ok(mut fs) = fs_state.lock() {
            if fs.busy {
                return;
            }
            fs.busy = true;
            fs.status = "正在读取板载文件列表...".to_owned();
        }
        let sh = Arc::clone(&self.shared);
        let tx = self.cmd_tx.clone();
        std::thread::spawn(move || {
            let req_id = next_fs_req_id();
            let probe = build_fs_list_script("/", req_id);
            let res = run_fs_probe(&sh, &tx, probe, req_id, 3500);
            if let Ok(mut fs) = fs_state.lock() {
                fs.busy = false;
                match res {
                    Ok(val) if val.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                        let mut list = Vec::new();
                        if let Some(arr) = val.get("entries").and_then(|v| v.as_array()) {
                            for item in arr {
                                list.push(FsEntryItem {
                                    name: item
                                        .get("name")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_owned(),
                                    is_dir: item
                                        .get("is_dir")
                                        .and_then(|v| v.as_bool())
                                        .unwrap_or(false),
                                    size: item.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                                });
                            }
                        }
                        list.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
                        let free_kb = val.get("free_bytes").and_then(|v| v.as_u64()).map(|b| b / 1024);
                        let total_kb = val.get("total_bytes").and_then(|v| v.as_u64()).map(|b| b / 1024);
                        fs.space_info = match (free_kb, total_kb) {
                            (Some(f), Some(t)) => format!("剩余 {f} KB / 总计 {t} KB"),
                            _ => String::new(),
                        };
                        fs.status = format!("共 {} 个项目", list.len());
                        fs.entries = list;
                    }
                    Ok(val) => {
                        fs.status = format!(
                            "读取失败: {}",
                            val.get("error").and_then(|v| v.as_str()).unwrap_or("unknown")
                        );
                    }
                    Err(e) => fs.status = format!("读取失败: {e}"),
                }
            }
            ctx.request_repaint();
        });
    }

    fn trigger_fs_read_to_editor(&self, filename: String, ctx: egui::Context) {
        let fs_state = Arc::clone(&self.fs_state);
        if let Ok(mut fs) = fs_state.lock() {
            if fs.busy {
                return;
            }
            fs.busy = true;
            fs.status = format!("正在读取 /{filename}...");
        }
        let sh = Arc::clone(&self.shared);
        let tx = self.cmd_tx.clone();
        std::thread::spawn(move || {
            let path = format!("/{filename}");
            let req_id = next_fs_req_id();
            let probe = build_fs_read_script(&path, 131_072, req_id);
            let res = run_fs_probe(&sh, &tx, probe, req_id, 4000);
            if let Ok(mut fs) = fs_state.lock() {
                fs.busy = false;
                match res {
                    Ok(val) if val.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                        if let Some(b64) = val.get("content_b64").and_then(|v| v.as_str()) {
                            match base64_decode(b64).and_then(|b| {
                                String::from_utf8(b).map_err(|_| "该文件不是 UTF-8 文本".to_owned())
                            }) {
                                Ok(text) => {
                                    if let Ok(mut st) = sh.write() {
                                        st.editor_code = text;
                                        st.editor_revision = st.editor_revision.wrapping_add(1);
                                        st.push_system_log(format!(
                                            "[板载文件] 已加载 {path} 到内置编辑器"
                                        ));
                                    }
                                    fs.status = format!("已打开 {path} 到编辑器");
                                }
                                Err(e) => fs.status = e,
                            }
                        }
                    }
                    Ok(val) => {
                        fs.status = format!(
                            "读取失败: {}",
                            val.get("error").and_then(|v| v.as_str()).unwrap_or("unknown")
                        );
                    }
                    Err(e) => fs.status = format!("读取失败: {e}"),
                }
            }
            ctx.request_repaint();
        });
    }

    fn trigger_fs_upload(&self, local_path: PathBuf, ctx: egui::Context) {
        let filename = local_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("upload.bin")
            .to_owned();
        let data = match std::fs::read(&local_path) {
            Ok(d) => d,
            Err(e) => {
                if let Ok(mut fs) = self.fs_state.lock() {
                    fs.status = format!("读取本地文件失败: {e}");
                }
                return;
            }
        };
        let fs_state = Arc::clone(&self.fs_state);
        if let Ok(mut fs) = fs_state.lock() {
            if fs.busy {
                return;
            }
            fs.busy = true;
            fs.status = format!("正在上传 /{filename} ({} 字节)...", data.len());
        }
        let sh = Arc::clone(&self.shared);
        let tx = self.cmd_tx.clone();
        std::thread::spawn(move || {
            let remote = format!("/{filename}");
            let req_id = next_fs_req_id();
            let probe = build_fs_write_script(&remote, &data, req_id);
            let res = run_fs_probe(&sh, &tx, probe, req_id, 6000);
            let mut ok = false;
            if let Ok(mut fs) = fs_state.lock() {
                fs.busy = false;
                match res {
                    Ok(val) if val.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                        ok = true;
                        fs.status = format!("已上传 {remote}");
                    }
                    Ok(val) => {
                        fs.status = format!(
                            "上传失败: {}",
                            val.get("error").and_then(|v| v.as_str()).unwrap_or("unknown")
                        );
                    }
                    Err(e) => fs.status = format!("上传失败: {e}"),
                }
            }
            if ok {
                // Auto-refresh list
                let req2 = next_fs_req_id();
                if let Ok(val) = run_fs_probe(&sh, &tx, build_fs_list_script("/", req2), req2, 3000)
                {
                    if let Ok(mut fs) = fs_state.lock() {
                        if let Some(arr) = val.get("entries").and_then(|v| v.as_array()) {
                            let mut list: Vec<FsEntryItem> = arr
                                .iter()
                                .map(|item| FsEntryItem {
                                    name: item.get("name").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                                    is_dir: item.get("is_dir").and_then(|v| v.as_bool()).unwrap_or(false),
                                    size: item.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                                })
                                .collect();
                            list.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
                            fs.entries = list;
                        }
                    }
                }
            }
            ctx.request_repaint();
        });
    }

    fn trigger_fs_delete(&self, filename: String, ctx: egui::Context) {
        let fs_state = Arc::clone(&self.fs_state);
        if let Ok(mut fs) = fs_state.lock() {
            if fs.busy {
                return;
            }
            fs.busy = true;
            fs.status = format!("正在删除 /{filename}...");
        }
        let sh = Arc::clone(&self.shared);
        let tx = self.cmd_tx.clone();
        std::thread::spawn(move || {
            let remote = format!("/{filename}");
            let req_id = next_fs_req_id();
            let probe = build_fs_delete_script(&remote, req_id);
            let res = run_fs_probe(&sh, &tx, probe, req_id, 3000);
            if let Ok(mut fs) = fs_state.lock() {
                fs.busy = false;
                match res {
                    Ok(val) if val.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                        fs.entries.retain(|e| e.name != filename);
                        fs.status = format!("已删除 {remote}");
                    }
                    Ok(val) => {
                        fs.status = format!(
                            "删除失败: {}",
                            val.get("error").and_then(|v| v.as_str()).unwrap_or("unknown")
                        );
                    }
                    Err(e) => fs.status = format!("删除失败: {e}"),
                }
            }
            ctx.request_repaint();
        });
    }

    fn save_current_frame_dialog(&self, frame: Option<&Arc<FrameData>>) {
        let Some(frame) = frame else {
            if let Ok(mut st) = self.shared.write() {
                st.push_system_log("[提示] 当前没有可保存的画面帧");
            }
            return;
        };

        let Some(path) = rfd::FileDialog::new()
            .set_file_name("openmv_frame.jpg")
            .add_filter("JPEG Image", &["jpg", "jpeg"])
            .save_file()
        else {
            return;
        };

        match frame.to_jpeg_bytes() {
            Ok(bytes) => match std::fs::write(&path, bytes) {
                Ok(()) => {
                    if let Ok(mut st) = self.shared.write() {
                        st.push_system_log(format!("[系统] 已保存当前帧到: {}", path.display()));
                    }
                }
                Err(e) => {
                    if let Ok(mut st) = self.shared.write() {
                        st.push_system_log(format!("[错误] 保存帧失败: {e}"));
                    }
                }
            },
            Err(e) => {
                if let Ok(mut st) = self.shared.write() {
                    st.push_system_log(format!("[错误] JPEG 编码失败: {e}"));
                }
            }
        }
    }
}

impl OpenMvApp {
    pub fn background(&mut self,ctx:&egui::Context){
        let changed=self.maix.tick(ctx,&self.shared);
        let open=self.inputs.open;
        self.inputs.open=false;
        let input_changed=self.inputs.tick(ctx,&self.shared);
        self.inputs.open=open;
        if changed||input_changed {
            if self.frozen_frame.is_some(){self.toggle_freeze(None);}
            self.clear_roi();
        }
        let (frame,active)=self.shared.read().map(|s|(s.frame.clone(),s.dataset_active)).unwrap_or_default();
        if self.recorder.is_some(){self.tick_recording(frame.as_ref());}
        if active{self.tick_dataset_capture(frame.as_ref());ctx.request_repaint_after(Duration::from_millis(80));}
    }
}
impl eframe::App for OpenMvApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let board=self.board;
        let usb=board==Board::OpenMv;
        if let Some(code) = self.maix.window(ctx, &self.shared, &self.code_buffer) {
            self.script_path = None;
            self.code_buffer = code;
            self.code_dirty = true;
            self.show_editor = true;
            self.sync_editor_to_shared();
        }
        let maix_changed = self.maix.tick(ctx, &self.shared);
        if self.inputs.tick(ctx, &self.shared) || maix_changed {
            if self.frozen_frame.is_some() { self.toggle_freeze(None); }
            self.clear_roi();
        }
        self.history_window(ctx);
        // Zero-blocking sync of cached serial ports from background scanner
        if usb {self.sync_ports_from_shared();}

        // Pull any editor updates pushed by AI via `POST /editor`
        if let Ok(st) = self.shared.read() {
            if st.editor_revision != self.last_synced_editor_rev {
                self.code_buffer = st.editor_code.clone();
                self.code_dirty = true;
                self.last_synced_editor_rev = st.editor_revision;
                self.show_editor = true;
            }
        }

        let (
            connected,
            active_port,
            fps,
            status_msg,
            live_frame,
            logs,
            log_entries,
            dataset_active,
            dataset_count,
            dfu_busy,
            fb_enabled,
            log_recording,
        ) = match self.shared.read() {
            Ok(st) => (
                st.connected,
                st.port_name.clone(),
                st.fps,
                st.status_message.clone(),
                st.frame.clone(),
                st.logs.clone(),
                st.log_entries.clone(),
                st.dataset_active,
                st.dataset_count,
                st.dfu_busy,
                st.fb_enabled,
                st.log_record_path.is_some(),
            ),
            Err(_) => (
                false,
                None,
                0.0,
                "状态锁异常".to_owned(),
                None,
                Default::default(),
                Default::default(),
                false,
                0,
                false,
                true,
                false,
            ),
        };

        // Sync UI selected port if auto-reconnect picked up a reassigned COM port
        if let Some(ref p) = active_port {
            if self.selected_port != *p {
                self.selected_port = p.clone();
                self.refresh_ports();
                self.save_config();
            }
        }

        // Ctrl+S shortcut saves built-in editor buffer
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::S)) {
            self.save_script_to_disk(false, connected);
        }

        // Spacebar toggles freeze-frame (Black-Box Time Machine) when not typing in the editor
        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::Space)) {
            self.toggle_freeze(live_frame.as_ref());
        }
        // Left/Right arrow keys step frame-by-frame during frozen replay
        if !ctx.wants_keyboard_input() && self.frozen_frame.is_some() && self.replay_frames.len() > 1 {
            if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) && self.replay_idx > 0 {
                self.replay_idx -= 1;
                self.frozen_frame = Some(Arc::clone(&self.replay_frames[self.replay_idx]));
            } else if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight))
                && self.replay_idx + 1 < self.replay_frames.len()
            {
                self.replay_idx += 1;
                self.frozen_frame = Some(Arc::clone(&self.replay_frames[self.replay_idx]));
            }
        }

        if self.recorder.is_some() {
            self.tick_recording(live_frame.as_ref());
        }

        if dataset_active {
            self.tick_dataset_capture(live_frame.as_ref());
            ctx.request_repaint_after(Duration::from_millis(80));
        }

        if self.watch_auto_push && self.script_path.is_some() {
            self.poll_script_watcher(connected);
            ctx.request_repaint_after(FILE_POLL_INTERVAL);
        }

        let display_frame = self.frozen_frame.clone().or(live_frame);
        if self.lighting_panel.open {
            let mut regions = Vec::new();
            if let Some(f) = &display_frame {
                let region = |r| Self::norm_roi_to_region(r, f.width, f.height);
                if let Some(r) = self.roi { regions.push((region(r), false)); }
                regions.extend(self.bg_rois.iter().map(|&r| (region(r), true)));
            }
            self.lighting_panel.show(ctx, &self.shared, display_frame.as_deref(), &regions, self.roi_lab);
        }

        if let Some(ref frame_data) = display_frame {
            if frame_data.seq != self.last_rendered_key.0 && self.roi.is_some() {
                self.update_roi_lab(frame_data);
            }

            let active_mask_lab = if self.mask_preview { self.roi_lab } else { None };
            let render_key = (
                frame_data.seq,
                self.mask_preview,
                self.mask_overlay,
                self.blob_sim_preview,
                active_mask_lab,
            );

            if render_key != self.last_rendered_key {
                self.last_rendered_key = render_key;
                let color_image = if let Some(thr) = active_mask_lab {
                    if self.blob_sim_preview {
                        let (summary, vis_rgb) = simulate_lab_blobs(
                            &frame_data.rgb,
                            frame_data.width,
                            frame_data.height,
                            thr,
                            20,
                            20,
                            16,
                            self.mask_overlay,
                            true,
                        );
                        self.mask_hit_ratio = summary.hit_ratio;
                        self.mask_blob_count = summary.blob_count;
                        self.mask_noise_count = summary.noise_components;
                        egui::ColorImage::from_rgb(
                            [frame_data.width as usize, frame_data.height as usize],
                            &vis_rgb,
                        )
                    } else {
                        let (mask_rgb, _hits, ratio) = compute_lab_mask(
                            &frame_data.rgb,
                            frame_data.width,
                            frame_data.height,
                            thr,
                            self.mask_overlay,
                        );
                        self.mask_hit_ratio = ratio;
                        self.mask_blob_count = 0;
                        self.mask_noise_count = 0;
                        egui::ColorImage::from_rgb(
                            [frame_data.width as usize, frame_data.height as usize],
                            &mask_rgb,
                        )
                    }
                } else {
                    egui::ColorImage::from_rgb(
                        [frame_data.width as usize, frame_data.height as usize],
                        &frame_data.rgb,
                    )
                };

                match &mut self.texture {
                    Some(tex) => tex.set(color_image, egui::TextureOptions::LINEAR),
                    None => {
                        self.texture = Some(ctx.load_texture(
                            "openmv_frame",
                            color_image,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                }
            }
        }

        let (frame_w, frame_h) = display_frame
            .as_ref()
            .map(|f| (f.width, f.height))
            .unwrap_or((0, 0));

        let status_msg=if self.maix.ready(){"SSH 已连接".to_owned()}
            else if !self.inputs.status.is_empty()&&!connected {self.inputs.status.clone()}
            else if !usb { "等待输入".to_owned() }else{status_msg};
        // --- 1. Top Toolbar ---
        egui::TopBottomPanel::top("top_toolbar")
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .fill(egui::Color32::from_gray(23))
                    .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_gray(40)))
                    .inner_margin(egui::Margin::symmetric(12.0, 8.0)),
            )
            .show(ctx, |ui| {
                // Row 1: Serial port connection & telemetry pill badges + AI & Settings menus
                ui.horizontal(|ui| {
                    if usb {
                    ui.label(
                        egui::RichText::new("串口")
                            .color(egui::Color32::from_gray(172))
                            .strong(),
                    );

                    let selected_label = self
                        .ports
                        .iter()
                        .find(|p| p.port_name == self.selected_port)
                        .map(|p| p.label.as_str())
                        .unwrap_or(if self.selected_port.is_empty() {
                            "未检测到串口"
                        } else {
                            self.selected_port.as_str()
                        });

                    let mut port_changed = false;
                    egui::ComboBox::from_id_salt("com_port_selector")
                        .width(235.0)
                        .selected_text(selected_label)
                        .show_ui(ui, |ui| {
                            for item in &self.ports {
                                let text = if item.is_openmv {
                                    egui::RichText::new(&item.label)
                                        .color(egui::Color32::from_rgb(80, 230, 150))
                                        .strong()
                                } else {
                                    egui::RichText::new(&item.label)
                                };
                                if ui
                                    .selectable_value(
                                        &mut self.selected_port,
                                        item.port_name.clone(),
                                        text,
                                    )
                                    .changed()
                                {
                                    port_changed = true;
                                }
                            }
                        });
                    if port_changed {
                        self.save_config();
                    }

                    if ui.button("↻").on_hover_text("异步刷新串口列表").clicked() {
                        self.refresh_ports();
                    }

                    if connected {
                        let btn = egui::Button::new(
                            egui::RichText::new("断开").color(egui::Color32::WHITE).strong(),
                        )
                        .fill(egui::Color32::from_gray(64));
                        if ui.add(btn).clicked() {
                            let _ = self.cmd_tx.send(WorkerCommand::Disconnect);
                        }
                    } else {
                        let btn = egui::Button::new(
                            egui::RichText::new("连接").color(egui::Color32::from_gray(23)).strong(),
                        )
                        .fill(egui::Color32::from_gray(229));
                        if ui
                            .add_enabled(!self.maix.active() && !self.selected_port.is_empty(), btn)
                            .clicked()
                        {
                            self.save_config();
                            let _ = self.cmd_tx.send(WorkerCommand::Connect {
                                port_name: self.selected_port.clone(),
                                baud_rate: DEFAULT_BAUD_RATE,
                            });
                        }
                    }

                    } else {
                        let label=if board==Board::Maix {"MaixPy   /   SSH"}else{"CanMV   /   MJPEG"};
                        ui.label(egui::RichText::new(label).color(egui::Color32::from_gray(183)).strong());
                        if board==Board::Maix {ui.toggle_value(&mut self.maix.open,"设备连接");}
                        ui.toggle_value(&mut self.inputs.open,"图像源");
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Settings dropdown (packs low-frequency persistent switches neatly)
                        if usb {ui.menu_button("选项", |ui| {
                            if ui
                                .checkbox(&mut self.watch_auto_push, "保存自动推送")
                                .on_hover_text("兼容外置编辑器（Zed/VS Code）与内置编辑器 Ctrl+S 保存自动推送")
                                .changed()
                            {
                                if self.watch_auto_push {
                                    if let Some(ref path) = self.script_path {
                                        self.last_script_mtime = std::fs::metadata(path)
                                            .ok()
                                            .and_then(|m| m.modified().ok());
                                    }
                                }
                                self.save_config();
                            }
                            if ui.checkbox(&mut self.auto_reconnect, "拔线自动重连 (400ms)").changed() {
                                let _ = self
                                    .cmd_tx
                                    .send(WorkerCommand::SetAutoReconnect(self.auto_reconnect));
                                self.save_config();
                            }
                            if ui.checkbox(&mut self.auto_connect_on_start, "启动自动连接").changed() {
                                self.save_config();
                            }
                            ui.separator();
                            ui.checkbox(&mut self.release_strip_debug, "烧录 main.py 自动关画框")
                                .on_hover_text("正式写入 /main.py 时自动将 DRAW_OVERLAY=True / DEBUG=True 改为 False");
                        });

                        }
                        ui.menu_button("AI 接入", |ui| {
                            if ui.button("复制 MCP 配置 (JSON)").clicked() {
                                let exe = std::env::current_exe()
                                    .ok()
                                    .map(|p| p.to_string_lossy().replace('\\', "\\\\"))
                                    .unwrap_or_else(|| "visionlink.exe".to_owned());
                                let cfg_json = format!(
                                    "{{\n  \"mcpServers\": {{\n    \"visionlink\": {{\n      \"command\": \"{exe}\",\n      \"args\": [\"--mcp\", \"--http-port\", \"{}\"]\n    }}\n  }}\n}}",
                                    self.http_port
                                );
                                ctx.copy_text(cfg_json);
                                if let Ok(mut st) = self.shared.write() {
                                    st.push_system_log("[系统] 已复制 MCP 配置 JSON（可直接粘贴到 Cursor / Claude / Antigravity）");
                                }
                                ui.close_menu();
                            }
                            if ui.button("复制 HTTP AI 接管提示词").clicked() {
                                let prompt = format!(
                                    "本机已运行 VisionLink (http://127.0.0.1:{}/)。请先 GET http://127.0.0.1:{}/ 了解全部接口（含看图、LAB自动调参、find_blobs仿真、智能闭环测试、事件触发抓帧、板载文件读写与编辑器协同），然后帮我调试当前设备。",
                                    self.http_port, self.http_port
                                );
                                ctx.copy_text(prompt);
                                if let Ok(mut st) = self.shared.write() {
                                    st.push_system_log("[系统] 已复制 AI 接管提示词，直接发给任意 AI 即可");
                                }
                                ui.close_menu();
                            }
                            if ui.button("复制本地接口地址").clicked() {
                                ctx.copy_text(format!("http://127.0.0.1:{}/", self.http_port));
                                ui.close_menu();
                            }
                        });

                        if frame_w>0 {draw_status_pill(ui,&format!("{frame_w} × {frame_h}"),egui::Color32::from_gray(183),egui::Color32::from_gray(38));}
                        if usb && frame_w>0 {
                        let fps_col = if fps >= 15.0 {
                            egui::Color32::from_rgb(153, 210, 173)
                        } else if fps > 0.0 {
                            egui::Color32::from_rgb(255, 200, 80)
                        } else {
                            egui::Color32::from_gray(172)
                        };
                        draw_status_pill(
                            ui,
                            &format!("{fps:.1} FPS"),
                            fps_col,
                            egui::Color32::from_gray(38),
                        );

                        }
                        let (dot_col, badge_bg) = if connected || self.maix.ready() {
                            (
                                egui::Color32::from_rgb(157, 211, 172),
                                egui::Color32::from_gray(38),
                            )
                        } else if status_msg.contains("重连") {
                            (
                                egui::Color32::from_rgb(255, 195, 75),
                                egui::Color32::from_rgb(48, 38, 20),
                            )
                        } else {
                            (
                                egui::Color32::from_gray(172),
                                egui::Color32::from_gray(38),
                            )
                        };
                        let summary=status_msg.chars().take(26).collect::<String>();
                        draw_status_pill(ui, &format!("● {summary}"), dot_col, badge_bg).on_hover_text(status_msg);
                    });
                });

                ui.add_space(6.0);

                // Editor and device actions
                ui.horizontal_wrapped(|ui| {
                    let ed_btn = if self.show_editor {
                        egui::Button::new(
                            egui::RichText::new("代码编辑器").color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_gray(56))
                    } else {
                        egui::Button::new("代码编辑器")
                    };
                    if ui
                        .add(ed_btn)
                        .on_hover_text("显示/隐藏左侧内置 Python 代码编辑器")
                        .clicked()
                    {
                        self.show_editor = !self.show_editor;
                        self.save_config();
                    }

                    if ui.button("打开 .py").clicked() {
                        self.open_script_dialog();
                    }

                    let file_label = match &self.script_path {
                        Some(p) => {
                            let name = p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("script.py");
                            if self.code_dirty {
                                format!("{name}*")
                            } else {
                                name.to_owned()
                            }
                        }
                        None => {
                            if self.code_dirty {
                                "未命名.py*".to_owned()
                            } else {
                                "内置示例.py".to_owned()
                            }
                        }
                    };
                    let lbl = draw_status_pill(
                        ui,
                        &file_label,
                        egui::Color32::from_gray(183),
                        egui::Color32::from_gray(32),
                    );
                    if let Some(ref p) = self.script_path {
                        lbl.on_hover_text(p.display().to_string());
                    }

                    ui.separator();

                    if board!=Board::K230 {
                    let maix = self.maix.ready() && !connected;
                    let run_btn = egui::Button::new(
                        egui::RichText::new(if maix { "▶ MaixPy" } else { "▶ 运行" }).color(egui::Color32::WHITE).strong(),
                    )
                    .fill(if connected || maix {
                        egui::Color32::from_gray(64)
                    } else {
                        egui::Color32::from_gray(38)
                    });
                    if ui
                        .add_enabled(connected || maix, run_btn)
                        .on_hover_text(if maix { "替换本次 SSH 会话中的脚本" } else { "推送当前编辑器中的 Python 代码到 OpenMV RAM 运行" })
                        .clicked()
                    {
                        if maix {
                            self.maix.send(serde_json::json!({"action":"run","script":self.code_buffer}));
                        } else {
                            self.push_current_script();
                        }
                    }

                    let stop_btn = egui::Button::new(
                        egui::RichText::new("■ 停止").color(if connected || maix {
                            egui::Color32::from_rgb(255, 145, 145)
                        } else {
                            egui::Color32::from_gray(166)
                        }),
                    );
                    if ui.add_enabled(connected || maix, stop_btn).clicked() {
                        if maix {
                            self.maix.send(serde_json::json!({"action":"stop"}));
                        } else {
                            let _ = self.cmd_tx.send(WorkerCommand::StopScript);
                        }
                    }

                    } else {
                        if ui.button("复制脚本").clicked(){ctx.copy_text(self.code_buffer.clone());}
                        ui.weak("请在 CanMV IDE 中运行");
                    }
                    if usb {
                    if ui
                        .add_enabled(connected, egui::Button::new("↻ 复位"))
                        .on_hover_text("发送 SYS_RESET 软重启 OpenMV")
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::ResetDevice);
                    }

                    let deploy_btn = egui::Button::new(
                        egui::RichText::new("写入 main.py").color(if connected {
                            egui::Color32::from_gray(204)
                        } else {
                            egui::Color32::from_gray(166)
                        }),
                    );
                    if ui
                        .add_enabled(connected, deploy_btn)
                        .on_hover_text(
                            "永久写入板载 Flash /main.py 并软复位（可在右上角[⚙ 选项]控制是否自动关画框）",
                        )
                        .clicked()
                    {
                        self.deploy_current_script();
                    }

                    ui.separator();

                    let stream_btn = if fb_enabled {
                        egui::Button::new("仅看日志")
                    } else {
                        egui::Button::new(
                            egui::RichText::new("▶ 恢复图传").color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_gray(67))
                    };
                    if ui
                        .add_enabled(connected, stream_btn)
                        .on_hover_text("暂停 USB 画面预览传输，在插着 USB 时查看接近脱机的真实高帧率")
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::SetFbEnabled(!fb_enabled));
                    }

                    if ui
                        .add_enabled(connected, egui::Button::new("板载文件"))
                        .on_hover_text("可视化浏览、打开、上传或删除 OpenMV 板载 Flash / SD 文件")
                        .clicked()
                    {
                        self.show_fs_window = !self.show_fs_window;
                        if self.show_fs_window {
                            self.trigger_fs_list(ctx.clone());
                        }
                    }

                    if dfu_busy {
                        ui.add_enabled(false, egui::Button::new("⏳ 固件更新中..."));
                    } else {
                        ui.menu_button("更新固件", |ui| {
                            if ui
                                .button("☁ 一键升级最新稳定版 (OPENMV4P / H7 Plus)")
                                .on_hover_text("使用 dfu-util 刷写 GitHub 最新稳定版固件，免跳线进 DFU 刷写并自动重连")
                                .clicked()
                            {
                                if let Err(e) = spawn_online_firmware_update(
                                    "OPENMV4P".to_owned(),
                                    "stable".to_owned(),
                                    self.shared.clone(),
                                    self.cmd_tx.clone(),
                                    Some(ctx.clone()),
                                ) {
                                    if let Ok(mut st) = self.shared.write() {
                                        st.push_system_log(format!("[固件更新] {e}"));
                                    }
                                }
                                ui.close_menu();
                            }
                            if ui
                                .button("☁ 一键升级最新稳定版 (OPENMV4 / H7)")
                                .clicked()
                            {
                                if let Err(e) = spawn_online_firmware_update(
                                    "OPENMV4".to_owned(),
                                    "stable".to_owned(),
                                    self.shared.clone(),
                                    self.cmd_tx.clone(),
                                    Some(ctx.clone()),
                                ) {
                                    if let Ok(mut st) = self.shared.write() {
                                        st.push_system_log(format!("[固件更新] {e}"));
                                    }
                                }
                                ui.close_menu();
                            }
                            if ui
                                .button("⚡ 一键升级开发版 (OPENMV4P，仅约 4MB)")
                                .on_hover_text("单板独立包，下载极快，自动免跳线刷写")
                                .clicked()
                            {
                                if let Err(e) = spawn_online_firmware_update(
                                    "OPENMV4P".to_owned(),
                                    "development".to_owned(),
                                    self.shared.clone(),
                                    self.cmd_tx.clone(),
                                    Some(ctx.clone()),
                                ) {
                                    if let Ok(mut st) = self.shared.write() {
                                        st.push_system_log(format!("[固件更新] {e}"));
                                    }
                                }
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui
                                .button("选择本地 .dfu / .bin 刷写...")
                                .on_hover_text("Windows 自动下载缺失的 dfu-util，其他系统请预装，免跳线进 DFU 刷写")
                                .clicked()
                            {
                                if let Some(path) = rfd::FileDialog::new()
                                    .set_title("选择 OpenMV 固件文件 (.dfu 推荐 / .bin)")
                                    .add_filter("OpenMV Firmware", &["dfu", "bin"])
                                    .pick_file()
                                {
                                    if let Err(e) = spawn_firmware_update(
                                        path,
                                        None,
                                        self.shared.clone(),
                                        self.cmd_tx.clone(),
                                        Some(ctx.clone()),
                                    ) {
                                        if let Ok(mut st) = self.shared.write() {
                                            st.push_system_log(format!("[固件更新] {e}"));
                                        }
                                    }
                                }
                                ui.close_menu();
                            }
                            if ui
                                .add_enabled(connected, egui::Button::new("仅进入 DFU 模式 (SYS_BOOT)"))
                                .clicked()
                            {
                                let _ = self.cmd_tx.send(WorkerCommand::EnterBootloader);
                                ui.close_menu();
                            }
                        });
                    }
                    }
                });
            });

        // --- 2. Bottom Log & Dataset Panel ---
        egui::TopBottomPanel::bottom("bottom_logs")
            .resizable(true)
            .default_height(148.0)
            .min_height(100.0)
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(10.0, 6.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(!self.bottom_tab_plotter, format!("运行日志  {}", logs.len()))
                        .clicked()
                    {
                        self.bottom_tab_plotter = false;
                    }
                    let plot_ch_cnt = self
                        .shared
                        .read()
                        .map(|st| st.plot_series.len())
                        .unwrap_or(0);
                    if ui
                        .selectable_label(
                            self.bottom_tab_plotter,
                            format!("波形图 ({plot_ch_cnt})"),
                        )
                        .on_hover_text("自动解析 print('err:', x, 'out:', y) 或逗号数字列，60fps 实时绘制多通道波形")
                        .clicked()
                    {
                        self.bottom_tab_plotter = true;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(display_frame.is_some(), egui::Button::new("保存当前帧"))
                            .clicked()
                        {
                            self.save_current_frame_dialog(display_frame.as_ref());
                        }

                        let rec_btn = if let Some(ref rec) = self.recorder {
                            egui::Button::new(
                                egui::RichText::new(format!("■ 停止录像 ({})", rec.frame_count()))
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(egui::Color32::from_rgb(200, 45, 45))
                        } else {
                            egui::Button::new("录像")
                        };
                        if ui
                            .add_enabled(display_frame.is_some() || self.recorder.is_some(), rec_btn)
                            .on_hover_text("纯 Rust 录制标准 AVI-MJPEG 视频到 recordings/ 目录")
                            .clicked()
                        {
                            self.toggle_recording(display_frame.as_ref(), fps);
                        }

                        let ds_btn = if dataset_active {
                            egui::Button::new(
                                egui::RichText::new(format!("■ 停止采集 ({dataset_count})"))
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(egui::Color32::from_rgb(185, 65, 65))
                        } else {
                            egui::Button::new("采集数据集")
                        };
                        if ui
                            .add_enabled(display_frame.is_some() || dataset_active, ds_btn)
                            .on_hover_text("定时连拍保存到同目录 dataset/ 文件夹，供模型训练或复盘")
                            .clicked()
                        {
                            self.toggle_dataset_capture();
                        }

                        let mut iv_changed = false;
                        egui::ComboBox::from_id_salt("dataset_interval_combo")
                            .width(72.0)
                            .selected_text(format!("{}ms", self.dataset_interval_ms))
                            .show_ui(ui, |ui| {
                                for ms in [100u64, 200, 300, 500, 1000] {
                                    if ui
                                        .selectable_value(
                                            &mut self.dataset_interval_ms,
                                            ms,
                                            format!("{ms}ms"),
                                        )
                                        .changed()
                                    {
                                        iv_changed = true;
                                    }
                                }
                            });
                        if iv_changed {
                            self.save_config();
                        }

                        ui.separator();

                        if self.bottom_tab_plotter {
                            let is_paused = self
                                .shared
                                .read()
                                .map(|st| st.plot_paused)
                                .unwrap_or(false);
                            if ui.button(if is_paused { "▶ 继续" } else { "暂停" }).clicked() {
                                if let Ok(mut st) = self.shared.write() {
                                    st.plot_paused = !st.plot_paused;
                                }
                            }
                            if ui.button("清空波形").clicked() {
                                if let Ok(mut st) = self.shared.write() {
                                    st.clear_plot();
                                }
                            }
                        } else {
                            let log_rec_btn = if log_recording {
                                egui::Button::new(
                                    egui::RichText::new("■ 停录日志").color(egui::Color32::WHITE),
                                )
                                .fill(egui::Color32::from_rgb(185, 65, 65))
                            } else {
                                egui::Button::new("录日志")
                            };
                            if ui
                                .add(log_rec_btn)
                                .on_hover_text("将带毫秒时间戳的串口日志实时落盘到 logs/ 目录")
                                .clicked()
                            {
                                if let Ok(mut st) = self.shared.write() {
                                    if st.log_record_path.is_some() {
                                        let c = st.log_record_lines;
                                        st.log_record_path = None;
                                        st.push_system_log(format!("[日志录盘] 已停止，共写入 {c} 行"));
                                    } else {
                                        let dir = exe_dir().join("logs");
                                        let _ = std::fs::create_dir_all(&dir);
                                        let ts = SystemTime::now()
                                            .duration_since(UNIX_EPOCH)
                                            .map(|d| d.as_secs())
                                            .unwrap_or(0);
                                        let p = dir.join(format!("openmv_{ts}.log"));
                                        let ps = clean_abs_path(p.clone());
                                        st.log_record_path = Some(p);
                                        st.log_record_lines = 0;
                                        st.push_system_log(format!("[日志录盘] 开始记录 -> {ps}"));
                                    }
                                }
                            }
                            if ui.button("清空").clicked() {
                                if let Ok(mut st) = self.shared.write() {
                                    st.clear_logs();
                                }
                            }
                        }
                    });
                });

                ui.separator();

                if self.bottom_tab_plotter {
                    let series_snapshot: Vec<(String, Vec<f32>)> = self
                        .shared
                        .read()
                        .map(|st| {
                            st.plot_series
                                .iter()
                                .map(|(k, dq)| (k.clone(), dq.iter().copied().collect()))
                                .collect()
                        })
                        .unwrap_or_default();
                    draw_serial_plotter(ui, &series_snapshot);
                } else {
                    let replay_log_cursor = self.frozen_frame.as_ref().map(|f| f.log_cursor);
                    egui::ScrollArea::vertical()
                        .id_salt("log_scroll_area")
                        .auto_shrink([false, false])
                        .stick_to_bottom(replay_log_cursor.is_none())
                        .show(ui, |ui| {
                            for entry in &log_entries {
                                let line = &entry.text;
                                let is_err = line.contains("Traceback")
                                    || line.contains("Error:")
                                    || line.starts_with("[错误]");
                                let is_ok = line.contains("[DEPLOY_OK]");
                                let is_replay_hit = replay_log_cursor
                                    .map(|c| {
                                        c > 0
                                            && entry.cursor >= c.saturating_sub(2)
                                            && entry.cursor <= c.saturating_add(1)
                                    })
                                    .unwrap_or(false);
                                let display = if is_replay_hit {
                                    format!("[{}] {}  ◀ 回放时刻", entry.ts, line)
                                } else {
                                    format!("[{}] {}", entry.ts, line)
                                };
                                let mut rt = egui::RichText::new(display).monospace().size(12.2);
                                if is_replay_hit {
                                    rt = rt
                                        .strong()
                                        .color(egui::Color32::from_rgb(255, 225, 95))
                                        .background_color(egui::Color32::from_rgb(58, 48, 22));
                                } else if is_err {
                                    rt = rt.color(egui::Color32::from_rgb(255, 110, 110));
                                } else if is_ok {
                                    rt = rt.color(egui::Color32::from_rgb(90, 235, 160));
                                }
                                ui.label(rt);
                            }
                        });
                }
            });

        // --- 3. Left Collapsible Built-in Python Code Editor ---
        if self.show_editor {
            egui::SidePanel::left("code_editor_panel")
                .resizable(true)
                .default_width(436.0)
                .min_width(260.0)
                .frame(
                    egui::Frame::side_top_panel(&ctx.style())
                        .fill(egui::Color32::from_gray(30)).inner_margin(egui::Margin::symmetric(8.0, 6.0)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("PYTHON").monospace().color(egui::Color32::from_gray(183)));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("另存为").clicked() {
                                self.save_script_to_disk(true, connected);
                            }
                            if ui
                                .button("保存")
                                .on_hover_text("快捷键: Ctrl+S")
                                .clicked()
                            {
                                self.save_script_to_disk(false, connected);
                            }
                            if ui
                                .button("新建")
                                .on_hover_text("重置为 OpenMV 示例模板")
                                .clicked()
                            {
                                self.script_path = None;
                                self.code_buffer = board.template().to_owned();
                                self.code_dirty = false;
                                self.sync_editor_to_shared();
                                self.save_config();
                            }
                            ui.menu_button("模板", |ui| {
                                if !usb && ui.button(format!("{} · 示例",board.name())).clicked() {
                                    self.script_path=None;
                                    self.code_buffer=board.template().into();
                                    self.code_dirty=true;
                                    self.sync_editor_to_shared();
                                    ui.close_menu();
                                }
                                if !usb {return;}
                                for &(title, tmpl) in OPENMV_TEMPLATES {
                                    if ui.button(title).clicked() {
                                        self.code_buffer = tmpl.to_owned();
                                        self.code_dirty = true;
                                        self.sync_editor_to_shared();
                                        ui.close_menu();
                                    }
                                }
                            });
                        });
                    });
                    ui.separator();

                    if ui.push_id(board.name(), |ui| show_python_editor(ui, &mut self.code_buffer)).inner {
                        self.code_dirty = true;
                        self.sync_editor_to_shared();
                    }
                });
        }

        // --- 4. Central Video + LAB Picker + Freeze + Hover Microscope ---
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                let is_frozen = self.frozen_frame.is_some();
                ui.label(egui::RichText::new("PREVIEW").monospace().color(egui::Color32::from_gray(183)));
                ui.toggle_value(&mut self.lighting_panel.open,"多场地 LAB");
                if usb {ui.toggle_value(&mut self.inputs.open, "图像源");}
                let freeze_btn = if is_frozen {
                    egui::Button::new(
                        egui::RichText::new("▶ 继续画面").color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_gray(67))
                } else {
                    egui::Button::new("暂停帧")
                };
                if ui
                    .add_enabled(display_frame.is_some(), freeze_btn)
                    .on_hover_text("快捷键: 空格键 (冻结并开启黑匣子 最多 240 帧时光机回放)")
                    .clicked()
                {
                    self.toggle_freeze(display_frame.as_ref());
                }

                // Black-Box Time Machine rewind slider when frozen
                if is_frozen && self.replay_frames.len() > 1 {
                    let max_idx = self.replay_frames.len() - 1;
                    if ui.small_button("◀").clicked() && self.replay_idx > 0 {
                        self.replay_idx -= 1;
                        self.frozen_frame = Some(Arc::clone(&self.replay_frames[self.replay_idx]));
                    }
                    let mut idx_disp = self.replay_idx + 1;
                    if ui
                        .add(
                            egui::Slider::new(&mut idx_disp, 1..=(max_idx + 1))
                                .text(format!("/{}", max_idx + 1))
                                .show_value(true),
                        )
                        .changed()
                    {
                        self.replay_idx = (idx_disp - 1).min(max_idx);
                        self.frozen_frame = Some(Arc::clone(&self.replay_frames[self.replay_idx]));
                    }
                    if ui.small_button("▶").clicked() && self.replay_idx < max_idx {
                        self.replay_idx += 1;
                        self.frozen_frame = Some(Arc::clone(&self.replay_frames[self.replay_idx]));
                    }
                }

                ui.separator();

                if let Some(lab) = self.roi_lab {
                    let tuple = lab.to_openmv_tuple();
                    ui.label("LAB:");
                    ui.label(
                        egui::RichText::new(&tuple)
                            .monospace()
                            .strong()
                            .color(egui::Color32::from_rgb(100, 235, 170)),
                    );
                    if ui.button("复制").clicked() {
                        ctx.copy_text(tuple.clone());
                        self.copy_feedback_until = Some(Instant::now() + Duration::from_secs(2));
                    }
                    if ui
                        .button("填入代码")
                        .on_hover_text("自动替换或插入编辑器中的 thresholds = [...]")
                        .clicked()
                    {
                        replace_or_insert_lab_threshold(&mut self.code_buffer, &tuple);
                        self.code_dirty = true;
                        self.show_editor = true;
                        self.sync_editor_to_shared();
                    }
                    let mode_txt = if self.robust_lab_mode { "抗噪" } else { "极值" };
                    if ui
                        .button(mode_txt)
                        .on_hover_text("切换 5%-95% 抗噪阈值 / 原始极值阈值")
                        .clicked()
                    {
                        self.robust_lab_mode = !self.robust_lab_mode;
                        self.manual_lab_override = false;
                        if let Some(ref f) = display_frame {
                            self.update_roi_lab(f);
                        }
                    }
                    if !self.bg_rois.is_empty() {
                        let auto_btn = egui::Button::new(
                            egui::RichText::new(format!("Auto LAB (剔除{}背景)", self.bg_rois.len()))
                                .color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_gray(64));
                        if ui.add(auto_btn).clicked() {
                            if let Some(ref f) = display_frame {
                                self.run_gui_auto_lab(f);
                            }
                        }
                    }
                    if let (Some(roi), Some(frame)) = (self.roi, &self.frozen_frame) {
                        let busy = self.history_job.is_some();
                        let label = if busy { "分析中…" } else { "历史 LAB" };
                        if ui.add_enabled(!busy && self.replay_frames.len() >= 2, egui::Button::new(label))
                            .on_hover_text("固定机位和目标，隔帧验证。至少需要两帧，建议框选背景。").clicked() {
                            let region = |r| Self::norm_roi_to_region(r, frame.width, frame.height);
                            let target = region(roi);
                            let bg: Vec<_> = self.bg_rois.iter().copied().map(region).collect();
                            let frames = self.replay_frames.clone();
                            self.history_report = None;
                            let ctx = ctx.clone();
                            self.history_job = Some(std::thread::spawn(move || {
                                let result = crate::history_lab::optimize(&frames, &target, &bg, 0.85, Some(lab));
                                ctx.request_repaint();
                                result
                            }));
                        }
                    }
                    ui.checkbox(&mut self.mask_preview, "掩码预览");
                    if self.mask_preview {
                        let mode_lbl = if self.mask_overlay { "叠加" } else { "二值" };
                        if ui.button(mode_lbl).clicked() {
                            self.mask_overlay = !self.mask_overlay;
                        }
                        ui.checkbox(&mut self.blob_sim_preview, "仿真画框");
                        let stat_txt = if self.blob_sim_preview {
                            format!(
                                "命中 {:.1}% · {}块 / {}噪点",
                                self.mask_hit_ratio * 100.0,
                                self.mask_blob_count,
                                self.mask_noise_count
                            )
                        } else {
                            format!("命中 {:.1}%", self.mask_hit_ratio * 100.0)
                        };
                        ui.label(
                            egui::RichText::new(stat_txt)
                                .monospace()
                                .color(egui::Color32::from_rgb(120, 220, 255)),
                        );
                    }
                    if ui.button("清除").clicked() {
                        self.clear_roi();
                    }
                    if let Some(until) = self.copy_feedback_until {
                        if Instant::now() < until {
                            ui.label(
                                egui::RichText::new("已复制!")
                                    .color(egui::Color32::from_rgb(120, 220, 120)),
                            );
                            ctx.request_repaint_after(Duration::from_millis(200));
                        } else {
                            self.copy_feedback_until = None;
                        }
                    }
                } else {
                    ui.label(
                        egui::RichText::new("拖动选目标    Shift + 拖动选背景    空格回放")
                            .color(egui::Color32::from_gray(172)),
                    );
                }

                if let Some((tx, ty)) = self.target_px {
                    let dx = tx as i32 - (frame_w as i32 / 2);
                    let dy = ty as i32 - (frame_h as i32 / 2);
                    ui.separator();
                    ui.label(
                        egui::RichText::new(format!("({tx},{ty}) 偏({dx:+},{dy:+})"))
                            .monospace()
                            .color(egui::Color32::from_rgb(70, 230, 255)),
                    );
                    if ui.small_button("复制 TARGET_PX").clicked() {
                        ctx.copy_text(format!("TARGET_PX = ({tx}, {ty})"));
                        self.copy_feedback_until = Some(Instant::now() + Duration::from_secs(2));
                    }
                }

                if let Some(hp) = self.hover_pixel {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "({},{}) RGB({},{},{}) LAB({},{},{})",
                                hp.x, hp.y, hp.r, hp.g, hp.b, hp.l, hp.a, hp.bv
                            ))
                            .monospace()
                            .small()
                            .color(egui::Color32::from_rgb(210, 220, 240)),
                        );
                    });
                }
            });

            // Interactive 6-slider LAB fine-tuning bar with color-coded channels
            if self.mask_preview {
                if let Some(mut thr) = self.roi_lab {
                    let mut edited = false;
                    egui::Frame::none()
                        .fill(egui::Color32::from_gray(30))
                        .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_gray(54)))
                        .rounding(6.0)
                        .inner_margin(egui::Margin::symmetric(8.0, 4.0))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new("LAB 微调")
                                        .small()
                                        .strong()
                                        .color(egui::Color32::from_gray(172)),
                                );
                                ui.label(egui::RichText::new("● L").strong().color(egui::Color32::from_rgb(70, 215, 255)));
                                edited |= ui.add(egui::DragValue::new(&mut thr.l_min).range(0..=100)).changed();
                                ui.label("~");
                                edited |= ui.add(egui::DragValue::new(&mut thr.l_max).range(0..=100)).changed();
                                ui.separator();
                                ui.label(egui::RichText::new("● A").strong().color(egui::Color32::from_rgb(153, 210, 173)));
                                edited |= ui.add(egui::DragValue::new(&mut thr.a_min).range(-128..=127)).changed();
                                ui.label("~");
                                edited |= ui.add(egui::DragValue::new(&mut thr.a_max).range(-128..=127)).changed();
                                ui.separator();
                                ui.label(egui::RichText::new("● B").strong().color(egui::Color32::from_rgb(255, 200, 75)));
                                edited |= ui.add(egui::DragValue::new(&mut thr.b_min).range(-128..=127)).changed();
                                ui.label("~");
                                edited |= ui.add(egui::DragValue::new(&mut thr.b_max).range(-128..=127)).changed();
                            });
                        });
                    if edited {
                        if thr.l_min > thr.l_max {
                            std::mem::swap(&mut thr.l_min, &mut thr.l_max);
                        }
                        if thr.a_min > thr.a_max {
                            std::mem::swap(&mut thr.a_min, &mut thr.a_max);
                        }
                        if thr.b_min > thr.b_max {
                            std::mem::swap(&mut thr.b_min, &mut thr.b_max);
                        }
                        self.roi_lab = Some(thr);
                        self.manual_lab_override = true;
                        if let Ok(mut st) = self.shared.write() {
                            st.roi_lab = Some(thr);
                        }
                    }
                }
            }

            ui.separator();

            let avail = ui.available_size();
            let (viewport_rect, _) = ui.allocate_exact_size(avail, egui::Sense::hover());
            let painter = ui.painter_at(viewport_rect);
            painter.rect_filled(viewport_rect, 4.0, egui::Color32::from_gray(10));

            self.hover_pixel = None;

            let tex_id = self.texture.as_ref().map(|t| t.id());
            if let (Some(tex_id), Some(frame_data)) = (tex_id, &display_frame) {
                let img_w = frame_data.width.max(1) as f32;
                let img_h = frame_data.height.max(1) as f32;
                let scale = (viewport_rect.width() / img_w)
                    .min(viewport_rect.height() / img_h)
                    .max(0.01);
                let disp_size = egui::vec2(img_w * scale, img_h * scale);
                let img_rect = egui::Rect::from_center_size(viewport_rect.center(), disp_size);

                painter.image(
                    tex_id,
                    img_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );

                let response = ui.interact(
                    img_rect,
                    egui::Id::new("openmv_video_canvas"),
                    egui::Sense::click_and_drag(),
                );

                let to_norm = |pos: egui::Pos2| -> (f32, f32) {
                    let nx = ((pos.x - img_rect.min.x) / img_rect.width()).clamp(0.0, 1.0);
                    let ny = ((pos.y - img_rect.min.y) / img_rect.height()).clamp(0.0, 1.0);
                    (nx, ny)
                };

                if let Some(pos) = response.hover_pos() {
                    let (nx, ny) = to_norm(pos);
                    let px = ((nx * frame_data.width as f32).floor() as u32)
                        .min(frame_data.width.saturating_sub(1));
                    let py = ((ny * frame_data.height as f32).floor() as u32)
                        .min(frame_data.height.saturating_sub(1));
                    let idx = (py as usize * frame_data.width as usize + px as usize) * 3;
                    if idx + 2 < frame_data.rgb.len() {
                        let (r, g, b) = (
                            frame_data.rgb[idx],
                            frame_data.rgb[idx + 1],
                            frame_data.rgb[idx + 2],
                        );
                        let (l, a, bv) = rgb_to_openmv_lab_fast(r, g, b);
                        self.hover_pixel = Some(HoverPixelInfo {
                            x: px,
                            y: py,
                            r,
                            g,
                            b,
                            l,
                            a,
                            bv,
                        });
                    }
                }

                let shift_held = ctx.input(|i| i.modifiers.shift);
                if response.secondary_clicked() {
                    self.clear_roi();
                } else if response.clicked_by(egui::PointerButton::Primary) {
                    if let Some(pos) = response.interact_pointer_pos() {
                        let (nx, ny) = to_norm(pos);
                        let px = ((nx * frame_data.width as f32).floor() as u32)
                            .min(frame_data.width.saturating_sub(1));
                        let py = ((ny * frame_data.height as f32).floor() as u32)
                            .min(frame_data.height.saturating_sub(1));
                        self.target_px = Some((px, py));
                    }
                } else if response.drag_started_by(egui::PointerButton::Primary) {
                    if let Some(pos) = response.interact_pointer_pos() {
                        let (nx, ny) = to_norm(pos);
                        self.reset_history_report();
                        let new_box = NormalizedRoi {
                            x0: nx,
                            y0: ny,
                            x1: nx,
                            y1: ny,
                        };
                        if shift_held && self.roi.is_some() {
                            self.bg_rois.push(new_box);
                            self.dragging_bg_roi = true;
                        } else {
                            self.roi = Some(new_box);
                            self.manual_lab_override = false;
                            self.dragging_roi = true;
                            self.update_roi_lab(frame_data);
                        }
                    }
                } else if self.dragging_bg_roi && response.dragged_by(egui::PointerButton::Primary) {
                    if let Some(pos) = response.interact_pointer_pos() {
                        let (nx, ny) = to_norm(pos);
                        if let Some(last) = self.bg_rois.last_mut() {
                            last.x1 = nx;
                            last.y1 = ny;
                        }
                    }
                } else if self.dragging_roi && response.dragged_by(egui::PointerButton::Primary) {
                    if let Some(pos) = response.interact_pointer_pos() {
                        let (nx, ny) = to_norm(pos);
                        if let Some(ref mut r) = self.roi {
                            r.x1 = nx;
                            r.y1 = ny;
                        }
                        self.update_roi_lab(frame_data);
                    }
                } else if response.drag_stopped() {
                    self.dragging_roi = false;
                    self.dragging_bg_roi = false;
                }

                // Draw background distractor ROIs (red boxes)
                for bg in &self.bg_rois {
                    let p0 = egui::pos2(
                        img_rect.min.x + bg.x0.min(bg.x1) * img_rect.width(),
                        img_rect.min.y + bg.y0.min(bg.y1) * img_rect.height(),
                    );
                    let p1 = egui::pos2(
                        img_rect.min.x + bg.x0.max(bg.x1) * img_rect.width(),
                        img_rect.min.y + bg.y0.max(bg.y1) * img_rect.height(),
                    );
                    let bg_rect = egui::Rect::from_min_max(p0, p1);
                    painter.rect_filled(
                        bg_rect,
                        0.0,
                        egui::Color32::from_rgba_unmultiplied(240, 70, 70, 35),
                    );
                    painter.rect_stroke(
                        bg_rect,
                        0.0,
                        egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(245, 85, 85)),
                    );
                }

                if let Some(r) = self.roi {
                    let p0 = egui::pos2(
                        img_rect.min.x + r.x0.min(r.x1) * img_rect.width(),
                        img_rect.min.y + r.y0.min(r.y1) * img_rect.height(),
                    );
                    let p1 = egui::pos2(
                        img_rect.min.x + r.x0.max(r.x1) * img_rect.width(),
                        img_rect.min.y + r.y0.max(r.y1) * img_rect.height(),
                    );
                    let sel_rect = egui::Rect::from_min_max(p0, p1);
                    if !self.mask_preview {
                        painter.rect_filled(
                            sel_rect,
                            0.0,
                            egui::Color32::from_rgba_unmultiplied(80, 230, 160, 35),
                        );
                    }
                    painter.rect_stroke(
                        sel_rect,
                        0.0,
                        egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(80, 235, 160)),
                    );
                }

                // Draw calibrated TARGET_PX crosshair if placed via single click
                if let Some((tx, ty)) = self.target_px {
                    let cx = img_rect.min.x
                        + ((tx as f32 + 0.5) / frame_data.width.max(1) as f32) * img_rect.width();
                    let cy = img_rect.min.y
                        + ((ty as f32 + 0.5) / frame_data.height.max(1) as f32) * img_rect.height();
                    let ch_stroke = egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(65, 230, 255));
                    painter.line_segment(
                        [egui::pos2(cx - 14.0, cy), egui::pos2(cx + 14.0, cy)],
                        ch_stroke,
                    );
                    painter.line_segment(
                        [egui::pos2(cx, cy - 14.0), egui::pos2(cx, cy + 14.0)],
                        ch_stroke,
                    );
                    painter.circle_stroke(egui::pos2(cx, cy), 6.0, ch_stroke);
                }

                if self.frozen_frame.is_some() {
                    let hud_text = "已冻结  ·  ← / → 逐帧回放并联动高亮日志  ·  空格恢复";
                    let galley = painter.layout_no_wrap(
                        hud_text.to_owned(),
                        egui::FontId::proportional(12.5),
                        egui::Color32::from_rgb(255, 210, 95),
                    );
                    let pill_size = galley.size() + egui::vec2(18.0, 10.0);
                    let pill_rect = egui::Rect::from_min_size(
                        img_rect.min + egui::vec2(10.0, 10.0),
                        pill_size,
                    );
                    painter.rect_filled(
                        pill_rect,
                        6.0,
                        egui::Color32::from_rgba_unmultiplied(15, 20, 30, 215),
                    );
                    painter.rect_stroke(
                        pill_rect,
                        6.0,
                        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(230, 170, 60)),
                    );
                    painter.galley(
                        pill_rect.min + egui::vec2(9.0, 5.0),
                        galley,
                        egui::Color32::from_rgb(255, 210, 95),
                    );
                }
            } else {
                if crate::workspace::empty(ui,viewport_rect,board,connected||self.maix.ready()){
                    if board==Board::Maix {self.maix.open=true;}else{self.inputs.open=true;}
                }
            }
        });

        // --- 5. Onboard Flash / SD File Manager Floating Window ---
        if self.show_fs_window {
            let mut open = self.show_fs_window;
            egui::Window::new("OpenMV 板载文件管理器 (/)")
                .open(&mut open)
                .default_width(380.0)
                .default_height(320.0)
                .resizable(true)
                .show(ctx, |ui| {
                    let (busy, status, space, entries) = self
                        .fs_state
                        .lock()
                        .map(|fs| {
                            (
                                fs.busy,
                                fs.status.clone(),
                                fs.space_info.clone(),
                                fs.entries.clone(),
                            )
                        })
                        .unwrap_or((false, String::new(), String::new(), Vec::new()));

                    ui.horizontal(|ui| {
                        if ui.add_enabled(!busy && connected, egui::Button::new("🔄 刷新")).clicked() {
                            self.trigger_fs_list(ctx.clone());
                        }
                        if ui
                            .add_enabled(!busy && connected, egui::Button::new("上传文件到板子"))
                            .clicked()
                        {
                            if let Some(path) = rfd::FileDialog::new()
                                .set_title("选择要上传到 OpenMV 板载存储的文件")
                                .pick_file()
                            {
                                self.trigger_fs_upload(path, ctx.clone());
                            }
                        }
                        if !space.is_empty() {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(egui::RichText::new(space).small().color(egui::Color32::from_gray(160)));
                            });
                        }
                    });
                    if !status.is_empty() {
                        ui.label(egui::RichText::new(status).small().color(egui::Color32::from_rgb(130, 195, 255)));
                    }
                    ui.separator();

                    egui::ScrollArea::vertical()
                        .id_salt("fs_entries_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for entry in &entries {
                                ui.horizontal(|ui| {
                                    let icon = if entry.is_dir { "📂" } else { "📄" };
                                    ui.label(egui::RichText::new(format!("{icon} {}", entry.name)).monospace());
                                    if !entry.is_dir {
                                        ui.label(
                                            egui::RichText::new(format!("{} B", entry.size))
                                                .small()
                                                .color(egui::Color32::from_gray(145)),
                                        );
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if !entry.is_dir {
                                            if ui.add_enabled(!busy && connected, egui::Button::new("删除")).clicked() {
                                                self.trigger_fs_delete(entry.name.clone(), ctx.clone());
                                            }
                                            if ui
                                                .add_enabled(!busy && connected, egui::Button::new("编辑"))
                                                .clicked()
                                            {
                                                self.trigger_fs_read_to_editor(entry.name.clone(), ctx.clone());
                                            }
                                        }
                                    });
                                });
                            }
                        });
                });
            self.show_fs_window = open;
        }
    }
}

/// Pure-egui 60fps multi-channel serial plotter (zero external dependencies).
fn draw_serial_plotter(ui: &mut egui::Ui, series: &[(String, Vec<f32>)]) {
    const COLORS: &[egui::Color32] = &[
        egui::Color32::from_rgb(80, 235, 165),
        egui::Color32::from_rgb(90, 180, 255),
        egui::Color32::from_rgb(255, 195, 70),
        egui::Color32::from_rgb(255, 105, 120),
        egui::Color32::from_rgb(195, 130, 255),
        egui::Color32::from_rgb(245, 245, 140),
    ];

    let avail = ui.available_size();
    let (rect, _) = ui.allocate_exact_size(avail, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, egui::Color32::from_gray(10));

    if series.is_empty() {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "等待串口数值输出（例如 print('err:', err_x, 'out:', pid_out) 或逗号分隔数字）...",
            egui::FontId::proportional(13.0),
            egui::Color32::from_gray(166),
        );
        return;
    }

    let mut min_v = f32::INFINITY;
    let mut max_v = f32::NEG_INFINITY;
    let mut max_len = 2usize;
    for (_, pts) in series {
        max_len = max_len.max(pts.len());
        for &v in pts {
            if v < min_v {
                min_v = v;
            }
            if v > max_v {
                max_v = v;
            }
        }
    }
    if !min_v.is_finite() || !max_v.is_finite() {
        return;
    }
    if (max_v - min_v).abs() < 1e-3 {
        min_v -= 1.0;
        max_v += 1.0;
    }
    let pad_y = (max_v - min_v) * 0.1;
    let y_lo = min_v - pad_y;
    let y_hi = max_v + pad_y;

    let plot_rect = rect.shrink2(egui::vec2(48.0, 14.0));
    if plot_rect.width() <= 10.0 || plot_rect.height() <= 10.0 {
        return;
    }

    // Horizontal grid lines + Y-axis labels
    let grid_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_gray(38));
    for i in 0..=4 {
        let t = i as f32 / 4.0;
        let y = plot_rect.min.y + t * plot_rect.height();
        painter.line_segment(
            [egui::pos2(plot_rect.min.x, y), egui::pos2(plot_rect.max.x, y)],
            grid_stroke,
        );
        let val = y_hi - t * (y_hi - y_lo);
        painter.text(
            egui::pos2(rect.min.x + 4.0, y),
            egui::Align2::LEFT_CENTER,
            format!("{val:.1}"),
            egui::FontId::monospace(10.5),
            egui::Color32::from_gray(140),
        );
    }

    // Draw each channel polyline
    for (ci, (_, pts)) in series.iter().enumerate() {
        if pts.len() < 2 {
            continue;
        }
        let color = COLORS[ci % COLORS.len()];
        let stroke = egui::Stroke::new(1.8_f32, color);
        let step_x = plot_rect.width() / (max_len.saturating_sub(1).max(1) as f32);
        let x_offset = (max_len - pts.len()) as f32 * step_x;
        let mut prev: Option<egui::Pos2> = None;
        for (i, &v) in pts.iter().enumerate() {
            let x = plot_rect.min.x + x_offset + i as f32 * step_x;
            let norm_y = ((v - y_lo) / (y_hi - y_lo)).clamp(0.0, 1.0);
            let y = plot_rect.max.y - norm_y * plot_rect.height();
            let cur = egui::pos2(x, y);
            if let Some(p) = prev {
                painter.line_segment([p, cur], stroke);
            }
            prev = Some(cur);
        }
    }

    // Legend strip along top-right
    let mut lx = plot_rect.min.x + 6.0;
    for (ci, (name, pts)) in series.iter().enumerate() {
        let color = COLORS[ci % COLORS.len()];
        let last_val = pts.last().copied().unwrap_or(0.0);
        let label = format!("■ {name}: {last_val:.2}");
        let galley = painter.layout_no_wrap(label, egui::FontId::monospace(11.5), color);
        let w = galley.size().x;
        painter.galley(egui::pos2(lx, rect.min.y + 2.0), galley, color);
        lx += w + 14.0;
        if lx > rect.max.x - 40.0 {
            break;
        }
    }
}

/// Render a compact pill-style status/telemetry badge.
fn draw_status_pill(
    ui: &mut egui::Ui,
    text: &str,
    fg: egui::Color32,
    bg: egui::Color32,
) -> egui::Response {
    egui::Frame::none()
        .fill(bg)
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_white_alpha(18),
        ))
        .rounding(6.0)
        .inner_margin(egui::Margin::symmetric(8.0, 3.0))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).monospace().size(12.0).color(fg));
        })
        .response
}

/// Neutral dark chrome. Reserve color for code, data and device feedback.
pub(crate) fn apply_modern_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = egui::Color32::from_gray(23);
    visuals.window_fill = egui::Color32::from_gray(23);
    visuals.extreme_bg_color = egui::Color32::from_gray(30);
    visuals.faint_bg_color = egui::Color32::from_gray(38);
    visuals.window_rounding = egui::Rounding::same(8.0);
    visuals.menu_rounding = egui::Rounding::same(8.0);
    visuals.window_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_gray(53));

    let border = egui::Stroke::new(1.0_f32, egui::Color32::from_gray(48));
    let hover_border = egui::Stroke::new(1.0_f32, egui::Color32::from_gray(83));

    visuals.widgets.noninteractive.bg_fill = egui::Color32::from_gray(23);
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_gray(48));
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_gray(240));
    visuals.widgets.noninteractive.rounding = egui::Rounding::same(6.0);

    visuals.widgets.inactive.bg_fill = egui::Color32::from_gray(38);
    visuals.widgets.inactive.weak_bg_fill = egui::Color32::from_gray(38);
    visuals.widgets.inactive.bg_stroke = border;
    visuals.widgets.open = visuals.widgets.inactive;
    visuals.hyperlink_color=egui::Color32::from_gray(220);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_gray(223));
    visuals.widgets.inactive.rounding = egui::Rounding::same(6.0);

    visuals.widgets.hovered.bg_fill = egui::Color32::from_gray(52);
    visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_gray(52);
    visuals.widgets.hovered.bg_stroke = hover_border;
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
    visuals.widgets.hovered.rounding = egui::Rounding::same(6.0);

    visuals.widgets.active.bg_fill = egui::Color32::from_gray(64);
    visuals.widgets.active.weak_bg_fill = egui::Color32::from_gray(64);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_gray(115));
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
    visuals.widgets.active.rounding = egui::Rounding::same(6.0);

    visuals.selection.bg_fill = egui::Color32::from_gray(64);
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_gray(240));

    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(7.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.interact_size.y=27.;
    style.text_styles.insert(egui::TextStyle::Button,egui::FontId::proportional(14.));
    style.text_styles.insert(egui::TextStyle::Body,egui::FontId::proportional(14.));
    style.spacing.window_margin = egui::Margin::same(10.0);
    ctx.set_style(style);
}

/// Load a system CJK font for Chinese labels.
pub(crate) fn configure_chinese_fonts(ctx: &egui::Context) {
    let candidates = [
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/Supplemental/Hiragino Sans GB.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-sans-cjk-fonts/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
    ];

    for path in candidates {
        if let Ok(font_bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("system-cjk".to_owned(), egui::FontData::from_owned(font_bytes));

            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "system-cjk".to_owned());

            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("system-cjk".to_owned());

            ctx.set_fonts(fonts);
            return;
        }
    }
}
