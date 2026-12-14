use crate::config::AppConfig;
use crate::editor::{show_python_editor, DEFAULT_OPENMV_SCRIPT};
use crate::lab::{compute_lab_mask, compute_roi_lab, rgb_to_openmv_lab};
use crate::server::{clean_abs_path, create_dataset_session_dir};
use crate::state::{AppShared, FrameData, LabThreshold, WorkerCommand};
use eframe::egui;
use serialport::SerialPortType;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// Common OpenMV USB Vendor IDs (OpenMV / OpenMV LLC / STMicroelectronics)
const OPENMV_VIDS: &[u16] = &[0x1209, 0x37C5, 0x0483];
const DEFAULT_BAUD_RATE: u32 = 921_600;
const FILE_POLL_INTERVAL: Duration = Duration::from_millis(250);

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
    shared: AppShared,
    cmd_tx: Sender<WorkerCommand>,
    http_port: u16,
    config: AppConfig,

    // Serial port selection
    ports: Vec<PortItem>,
    selected_port: String,
    auto_reconnect: bool,
    auto_connect_on_start: bool,

    // Built-in Python code editor & file watcher
    show_editor: bool,
    script_path: Option<PathBuf>,
    code_buffer: String,
    code_dirty: bool,
    watch_auto_push: bool,
    last_script_mtime: Option<SystemTime>,
    last_poll_instant: Instant,

    // Frame texture cache + freeze + LAB mask preview
    texture: Option<egui::TextureHandle>,
    last_rendered_key: (u64, bool, bool, Option<LabThreshold>),
    frozen_frame: Option<Arc<FrameData>>,
    mask_preview: bool,
    mask_overlay: bool,
    mask_hit_ratio: f32,

    // Mouse ROI drag, LAB picker & hover pixel microscope
    roi: Option<NormalizedRoi>,
    dragging_roi: bool,
    roi_lab: Option<LabThreshold>,
    copy_feedback_until: Option<Instant>,
    hover_pixel: Option<HoverPixelInfo>,

    // Dataset capture pacing
    dataset_interval_ms: u64,
    last_dataset_save: Instant,
    last_dataset_seq: u64,
}

impl OpenMvApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        shared: AppShared,
        cmd_tx: Sender<WorkerCommand>,
        http_port: u16,
    ) -> Self {
        configure_chinese_fonts(&cc.egui_ctx);
        cc.egui_ctx.set_visuals(egui::Visuals::dark());

        let cfg = AppConfig::load(http_port);
        let (initial_code, initial_mtime) = match cfg.last_script.as_ref() {
            Some(path) => match std::fs::read_to_string(path) {
                Ok(text) => (
                    text,
                    std::fs::metadata(path)
                        .ok()
                        .and_then(|m| m.modified().ok()),
                ),
                Err(_) => (DEFAULT_OPENMV_SCRIPT.to_owned(), None),
            },
            None => (DEFAULT_OPENMV_SCRIPT.to_owned(), None),
        };

        let mut app = Self {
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
            watch_auto_push: cfg.watch_auto_push,
            dataset_interval_ms: cfg.dataset_interval_ms.clamp(50, 10_000),
            config: cfg,
            ports: Vec::new(),
            last_script_mtime: initial_mtime,
            last_poll_instant: Instant::now(),
            texture: None,
            last_rendered_key: (0, false, false, None),
            frozen_frame: None,
            mask_preview: false,
            mask_overlay: true,
            mask_hit_ratio: 0.0,
            roi: None,
            dragging_roi: false,
            roi_lab: None,
            copy_feedback_until: None,
            hover_pixel: None,
            last_dataset_save: Instant::now(),
            last_dataset_seq: 0,
        };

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

    fn refresh_ports(&mut self) {
        let mut items = Vec::new();
        if let Ok(ports) = serialport::available_ports() {
            for p in ports {
                let (is_openmv, extra) = match &p.port_type {
                    SerialPortType::UsbPort(info) => {
                        let matched = OPENMV_VIDS.contains(&info.vid);
                        let desc = info
                            .product
                            .as_deref()
                            .or(info.manufacturer.as_deref())
                            .unwrap_or("USB Serial");
                        (
                            matched,
                            format!("{desc} (VID:{:04X} PID:{:04X})", info.vid, info.pid),
                        )
                    }
                    _ => (false, "Serial".to_owned()),
                };

                let label = if is_openmv {
                    format!("★ {} [OpenMV] - {}", p.port_name, extra)
                } else {
                    format!("{} - {}", p.port_name, extra)
                };

                items.push(PortItem {
                    port_name: p.port_name,
                    label,
                    is_openmv,
                });
            }
        }

        items.sort_by(|a, b| {
            b.is_openmv
                .cmp(&a.is_openmv)
                .then_with(|| a.port_name.cmp(&b.port_name))
        });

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
        let _ = self.cmd_tx.send(WorkerCommand::DeployScript {
            script: self.code_buffer.clone(),
            reset: true,
        });
    }

    fn poll_script_watcher(&mut self, connected: bool) {
        if !self.watch_auto_push {
            return;
        }
        let Some(ref path) = self.script_path else {
            return;
        };
        if self.last_poll_instant.elapsed() < FILE_POLL_INTERVAL {
            return;
        }
        self.last_poll_instant = Instant::now();

        if let Ok(meta) = std::fs::metadata(path) {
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
                    let mut content = std::fs::read_to_string(path);
                    if content.is_err() {
                        std::thread::sleep(Duration::from_millis(40));
                        content = std::fs::read_to_string(path);
                    }
                    if let Ok(script) = content {
                        self.code_buffer = script;
                        self.code_dirty = false;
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

    fn update_roi_lab(&mut self, frame: &FrameData) {
        let new_lab = self.roi.and_then(|r| {
            compute_roi_lab(&frame.rgb, frame.width, frame.height, r.x0, r.y0, r.x1, r.y1)
        });
        if new_lab != self.roi_lab {
            self.roi_lab = new_lab;
            if let Ok(mut st) = self.shared.write() {
                st.roi_lab = new_lab;
            }
        }
    }

    fn clear_roi(&mut self) {
        self.roi = None;
        self.dragging_roi = false;
        self.roi_lab = None;
        self.mask_preview = false;
        if let Ok(mut st) = self.shared.write() {
            st.roi_lab = None;
        }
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

impl eframe::App for OpenMvApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let (
            connected,
            active_port,
            fps,
            status_msg,
            live_frame,
            logs,
            dataset_active,
            dataset_count,
        ) = match self.shared.read() {
            Ok(st) => (
                st.connected,
                st.port_name.clone(),
                st.fps,
                st.status_message.clone(),
                st.frame.clone(),
                st.logs.clone(),
                st.dataset_active,
                st.dataset_count,
            ),
            Err(_) => (
                false,
                None,
                0.0,
                "状态锁异常".to_owned(),
                None,
                Default::default(),
                false,
                0,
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

        // Spacebar toggles freeze-frame when not typing in the editor
        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(egui::Key::Space)) {
            if self.frozen_frame.is_some() {
                self.frozen_frame = None;
            } else if let Some(ref f) = live_frame {
                self.frozen_frame = Some(Arc::clone(f));
            }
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

        if let Some(ref frame_data) = display_frame {
            if frame_data.seq != self.last_rendered_key.0 && self.roi.is_some() {
                self.update_roi_lab(frame_data);
            }

            let active_mask_lab = if self.mask_preview { self.roi_lab } else { None };
            let render_key = (
                frame_data.seq,
                self.mask_preview,
                self.mask_overlay,
                active_mask_lab,
            );

            if render_key != self.last_rendered_key {
                self.last_rendered_key = render_key;
                let color_image = if let Some(thr) = active_mask_lab {
                    let (mask_rgb, _hits, ratio) = compute_lab_mask(
                        &frame_data.rgb,
                        frame_data.width,
                        frame_data.height,
                        thr,
                        self.mask_overlay,
                    );
                    self.mask_hit_ratio = ratio;
                    egui::ColorImage::from_rgb(
                        [frame_data.width as usize, frame_data.height as usize],
                        &mask_rgb,
                    )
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

        // --- 1. Top Toolbar ---
        egui::TopBottomPanel::top("top_toolbar")
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(10.0, 8.0)),
            )
            .show(ctx, |ui| {
                // Row 1: Serial port connection & live telemetry
                ui.horizontal(|ui| {
                    ui.label("串口:");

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
                        .width(250.0)
                        .selected_text(selected_label)
                        .show_ui(ui, |ui| {
                            for item in &self.ports {
                                let text = if item.is_openmv {
                                    egui::RichText::new(&item.label)
                                        .color(egui::Color32::from_rgb(80, 220, 140))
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

                    if ui.button("刷新").clicked() {
                        self.refresh_ports();
                    }

                    if connected {
                        let btn = egui::Button::new(
                            egui::RichText::new("断开").color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(180, 55, 55));
                        if ui.add(btn).clicked() {
                            let _ = self.cmd_tx.send(WorkerCommand::Disconnect);
                        }
                    } else {
                        let btn = egui::Button::new(
                            egui::RichText::new("连接").color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(40, 130, 80));
                        if ui
                            .add_enabled(!self.selected_port.is_empty(), btn)
                            .clicked()
                        {
                            self.save_config();
                            let _ = self.cmd_tx.send(WorkerCommand::Connect {
                                port_name: self.selected_port.clone(),
                                baud_rate: DEFAULT_BAUD_RATE,
                            });
                        }
                    }

                    ui.separator();

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!("API: 127.0.0.1:{}", self.http_port))
                                .monospace()
                                .color(egui::Color32::from_rgb(130, 190, 255)),
                        )
                        .on_hover_text("同时支持 HTTP API 与 MCP (POST /mcp)");
                        ui.separator();
                        ui.label(
                            egui::RichText::new(format!("分辨率: {frame_w}x{frame_h}")).monospace(),
                        );
                        ui.separator();
                        ui.label(egui::RichText::new(format!("FPS: {fps:.1}")).monospace());
                        ui.separator();
                        let status_color = if connected {
                            egui::Color32::from_rgb(80, 220, 140)
                        } else {
                            egui::Color32::from_rgb(200, 160, 90)
                        };
                        ui.add(
                            egui::Label::new(egui::RichText::new(&status_msg).color(status_color))
                                .truncate(),
                        );
                    });
                });

                ui.add_space(4.0);

                // Row 2: Editor toggle, Script file, Run/Stop/Reset/Deploy, Watch & Auto-reconnect
                ui.horizontal(|ui| {
                    let ed_btn = if self.show_editor {
                        egui::Button::new(
                            egui::RichText::new("代码编辑器").color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(46, 95, 155))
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
                    let lbl = ui.label(
                        egui::RichText::new(file_label)
                            .monospace()
                            .color(egui::Color32::from_rgb(230, 220, 150)),
                    );
                    if let Some(ref p) = self.script_path {
                        lbl.on_hover_text(p.display().to_string());
                    }

                    ui.separator();

                    if ui
                        .add_enabled(connected, egui::Button::new("▶ 运行"))
                        .on_hover_text("推送当前编辑器中的 Python 代码到 OpenMV 运行")
                        .clicked()
                    {
                        self.push_current_script();
                    }

                    if ui
                        .add_enabled(connected, egui::Button::new("■ 停止"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::StopScript);
                    }

                    if ui
                        .add_enabled(connected, egui::Button::new("↻ 复位"))
                        .on_hover_text("发送 SYS_RESET 软重启 OpenMV")
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::ResetDevice);
                    }

                    if ui
                        .add_enabled(connected, egui::Button::new("写入 main.py"))
                        .on_hover_text("将当前代码永久写入板载 Flash /main.py 并软复位（脱机上电即跑）")
                        .clicked()
                    {
                        self.deploy_current_script();
                    }

                    ui.separator();

                    if ui
                        .checkbox(&mut self.watch_auto_push, "保存自动推")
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

                    if ui
                        .checkbox(&mut self.auto_reconnect, "断线重连")
                        .changed()
                    {
                        let _ = self
                            .cmd_tx
                            .send(WorkerCommand::SetAutoReconnect(self.auto_reconnect));
                        self.save_config();
                    }

                    if ui
                        .checkbox(&mut self.auto_connect_on_start, "启动秒连")
                        .changed()
                    {
                        self.save_config();
                    }
                });
            });

        // --- 2. Bottom Log & Dataset Panel ---
        egui::TopBottomPanel::bottom("bottom_logs")
            .resizable(true)
            .default_height(175.0)
            .min_height(100.0)
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(10.0, 6.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("串口日志 (print 输出)");
                    ui.label(
                        egui::RichText::new(format!("({} 行)", logs.len()))
                            .small()
                            .color(egui::Color32::from_gray(140)),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(display_frame.is_some(), egui::Button::new("保存当前帧"))
                            .clicked()
                        {
                            self.save_current_frame_dialog(display_frame.as_ref());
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
                            .add_enabled(connected || dataset_active, ds_btn)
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

                        if ui.button("清空").clicked() {
                            if let Ok(mut st) = self.shared.write() {
                                st.clear_logs();
                            }
                        }
                    });
                });

                ui.separator();

                egui::ScrollArea::vertical()
                    .id_salt("log_scroll_area")
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in &logs {
                            let is_err = line.contains("Traceback")
                                || line.contains("Error:")
                                || line.starts_with("[错误]");
                            let is_ok = line.contains("[DEPLOY_OK]");
                            let mut rt = egui::RichText::new(line).monospace().size(12.5);
                            if is_err {
                                rt = rt.color(egui::Color32::from_rgb(255, 110, 110));
                            } else if is_ok {
                                rt = rt.color(egui::Color32::from_rgb(90, 235, 160));
                            }
                            ui.label(rt);
                        }
                    });
            });

        // --- 3. Left Collapsible Built-in Python Code Editor ---
        if self.show_editor {
            egui::SidePanel::left("code_editor_panel")
                .resizable(true)
                .default_width(420.0)
                .min_width(260.0)
                .frame(
                    egui::Frame::side_top_panel(&ctx.style())
                        .inner_margin(egui::Margin::symmetric(8.0, 6.0)),
                )
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong("Python 代码编辑器");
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
                                self.code_buffer = DEFAULT_OPENMV_SCRIPT.to_owned();
                                self.code_dirty = false;
                                self.save_config();
                            }
                        });
                    });
                    ui.separator();

                    if show_python_editor(ui, &mut self.code_buffer) {
                        self.code_dirty = true;
                    }
                });
        }

        // --- 4. Central Video + LAB Picker + Freeze + Hover Microscope ---
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                let is_frozen = self.frozen_frame.is_some();
                let freeze_btn = if is_frozen {
                    egui::Button::new(
                        egui::RichText::new("▶ 继续画面").color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(190, 125, 35))
                } else {
                    egui::Button::new("⏸ 暂停帧")
                };
                if ui
                    .add_enabled(display_frame.is_some(), freeze_btn)
                    .on_hover_text("快捷键: 空格键 (冻住当前画面方便框选取色)")
                    .clicked()
                {
                    if is_frozen {
                        self.frozen_frame = None;
                    } else if let Some(ref f) = display_frame {
                        self.frozen_frame = Some(Arc::clone(f));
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
                        ctx.copy_text(tuple);
                        self.copy_feedback_until = Some(Instant::now() + Duration::from_secs(2));
                    }
                    ui.checkbox(&mut self.mask_preview, "掩码预览");
                    if self.mask_preview {
                        let mode_lbl = if self.mask_overlay { "叠加" } else { "二值" };
                        if ui.button(mode_lbl).clicked() {
                            self.mask_overlay = !self.mask_overlay;
                        }
                        ui.label(
                            egui::RichText::new(format!("命中 {:.1}%", self.mask_hit_ratio * 100.0))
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
                        egui::RichText::new("左键拖拽框选计算 LAB 阈值（右键清除 · 空格冻结画面）")
                            .color(egui::Color32::from_gray(150)),
                    );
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

            ui.separator();

            let avail = ui.available_size();
            let (viewport_rect, _) = ui.allocate_exact_size(avail, egui::Sense::hover());
            let painter = ui.painter_at(viewport_rect);
            painter.rect_filled(viewport_rect, 4.0, egui::Color32::from_rgb(18, 20, 24));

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
                        let (l, a, bv) = rgb_to_openmv_lab(r, g, b);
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

                if response.secondary_clicked() {
                    self.clear_roi();
                } else if response.drag_started_by(egui::PointerButton::Primary) {
                    if let Some(pos) = response.interact_pointer_pos() {
                        let (nx, ny) = to_norm(pos);
                        self.roi = Some(NormalizedRoi {
                            x0: nx,
                            y0: ny,
                            x1: nx,
                            y1: ny,
                        });
                        self.dragging_roi = true;
                        self.update_roi_lab(frame_data);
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

                if self.frozen_frame.is_some() {
                    painter.text(
                        img_rect.min + egui::vec2(8.0, 6.0),
                        egui::Align2::LEFT_TOP,
                        "⏸ 已冻结 (按空格恢复)",
                        egui::FontId::proportional(13.0),
                        egui::Color32::from_rgb(255, 200, 80),
                    );
                }
            } else {
                let placeholder = if connected {
                    "已连接 OpenMV，等待帧缓冲画面..."
                } else {
                    "请选择 OpenMV 串口并点击 [连接]"
                };
                painter.text(
                    viewport_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    placeholder,
                    egui::FontId::proportional(16.0),
                    egui::Color32::from_gray(130),
                );
            }
        });
    }
}

/// Load Windows Microsoft YaHei (`msyh.ttc`) so Chinese text renders cleanly without tofu boxes.
fn configure_chinese_fonts(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
    ];

    for path in candidates {
        if let Ok(font_bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("msyh".to_owned(), egui::FontData::from_owned(font_bytes));

            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "msyh".to_owned());

            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("msyh".to_owned());

            ctx.set_fonts(fonts);
            return;
        }
    }
}
