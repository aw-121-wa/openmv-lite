use crate::lab::compute_roi_lab;
use crate::server::HTTP_BIND_ADDR;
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

pub struct OpenMvApp {
    shared: AppShared,
    cmd_tx: Sender<WorkerCommand>,

    // Serial port selection
    ports: Vec<PortItem>,
    selected_port: String,
    auto_reconnect: bool,

    // Script & file-watch auto-push
    script_path: Option<PathBuf>,
    watch_auto_push: bool,
    last_script_mtime: Option<SystemTime>,
    last_poll_instant: Instant,

    // Frame texture cache
    texture: Option<egui::TextureHandle>,
    last_frame_seq: u64,

    // Mouse ROI drag & LAB picker
    roi: Option<NormalizedRoi>,
    dragging_roi: bool,
    roi_lab: Option<LabThreshold>,
    copy_feedback_until: Option<Instant>,
}

impl OpenMvApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        shared: AppShared,
        cmd_tx: Sender<WorkerCommand>,
    ) -> Self {
        configure_chinese_fonts(&cc.egui_ctx);
        cc.egui_ctx.set_visuals(egui::Visuals::dark());

        let mut app = Self {
            shared,
            cmd_tx,
            ports: Vec::new(),
            selected_port: String::new(),
            auto_reconnect: true,
            script_path: None,
            watch_auto_push: false,
            last_script_mtime: None,
            last_poll_instant: Instant::now(),
            texture: None,
            last_frame_seq: 0,
            roi: None,
            dragging_roi: false,
            roi_lab: None,
            copy_feedback_until: None,
        };
        app.refresh_ports();
        app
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

        // Prioritize OpenMV VIDs first, then sort alphabetically by COM port name
        items.sort_by(|a, b| {
            b.is_openmv
                .cmp(&a.is_openmv)
                .then_with(|| a.port_name.cmp(&b.port_name))
        });

        // Preserve current selection if still present, otherwise auto-select first OpenMV/port
        let still_exists = items.iter().any(|i| i.port_name == self.selected_port);
        if !still_exists {
            self.selected_port = items
                .first()
                .map(|i| i.port_name.clone())
                .unwrap_or_default();
        }
        self.ports = items;
    }

    fn push_selected_script(&self) {
        let Some(ref path) = self.script_path else {
            if let Ok(mut st) = self.shared.write() {
                st.push_system_log("[提示] 请先选择一个 .py 脚本文件");
            }
            return;
        };

        // Brief retry handles atomic-save rename races in editors like Zed/VS Code
        let mut content = std::fs::read_to_string(path);
        if content.is_err() {
            std::thread::sleep(Duration::from_millis(40));
            content = std::fs::read_to_string(path);
        }

        match content {
            Ok(script) => {
                let _ = self.cmd_tx.send(WorkerCommand::ExecScript { script });
            }
            Err(e) => {
                if let Ok(mut st) = self.shared.write() {
                    st.push_system_log(format!("[错误] 读取脚本失败 ({}): {e}", path.display()));
                }
            }
        }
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
                    if connected {
                        if let Ok(mut st) = self.shared.write() {
                            st.push_system_log(format!(
                                "[监听] 检测到文件保存，自动推送: {}",
                                path.file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("script.py")
                            ));
                        }
                        self.push_selected_script();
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
        // Snapshot shared state quickly without holding the lock during UI rendering
        let (connected, active_port, fps, status_msg, latest_frame, logs) = match self.shared.read()
        {
            Ok(st) => (
                st.connected,
                st.port_name.clone(),
                st.fps,
                st.status_message.clone(),
                st.frame.clone(),
                st.logs.clone(),
            ),
            Err(_) => (
                false,
                None,
                0.0,
                "状态锁异常".to_owned(),
                None,
                Default::default(),
            ),
        };

        // Sync UI selected port if auto-reconnect picked up a reassigned COM port
        if let Some(ref p) = active_port {
            if self.selected_port != *p {
                self.selected_port = p.clone();
                self.refresh_ports();
            }
        }

        // Poll watched script file for saves (keeps repainting lightly only while watching)
        if self.watch_auto_push && self.script_path.is_some() {
            self.poll_script_watcher(connected);
            ctx.request_repaint_after(FILE_POLL_INTERVAL);
        }

        // Upload new frame to GPU texture only when sequence number advances
        if let Some(ref frame_data) = latest_frame {
            if frame_data.seq != self.last_frame_seq {
                self.last_frame_seq = frame_data.seq;
                let color_image = egui::ColorImage::from_rgb(
                    [frame_data.width as usize, frame_data.height as usize],
                    &frame_data.rgb,
                );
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
                if self.roi.is_some() {
                    self.update_roi_lab(frame_data);
                }
            }
        }

        let (frame_w, frame_h) = latest_frame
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

                    egui::ComboBox::from_id_salt("com_port_selector")
                        .width(260.0)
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
                                ui.selectable_value(
                                    &mut self.selected_port,
                                    item.port_name.clone(),
                                    text,
                                );
                            }
                        });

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
                            let _ = self.cmd_tx.send(WorkerCommand::Connect {
                                port_name: self.selected_port.clone(),
                                baud_rate: DEFAULT_BAUD_RATE,
                            });
                        }
                    }

                    ui.separator();

                    // Right-aligned live status
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!("API: {HTTP_BIND_ADDR}"))
                                .monospace()
                                .color(egui::Color32::from_rgb(130, 190, 255)),
                        );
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

                // Row 2: Script selection, Run/Stop, Watch auto-push
                ui.horizontal(|ui| {
                    if ui.button("选择 .py 脚本").clicked() {
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("Python Script", &["py"])
                            .pick_file()
                        {
                            self.last_script_mtime = std::fs::metadata(&path)
                                .ok()
                                .and_then(|m| m.modified().ok());
                            self.script_path = Some(path);
                        }
                    }

                    if let Some(ref path) = self.script_path {
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("script.py");
                        ui.label(
                            egui::RichText::new(name)
                                .monospace()
                                .color(egui::Color32::from_rgb(230, 220, 150)),
                        )
                        .on_hover_text(path.display().to_string());
                    } else {
                        ui.label(
                            egui::RichText::new("未选择脚本")
                                .color(egui::Color32::from_gray(140)),
                        );
                    }

                    ui.separator();

                    let can_run = connected && self.script_path.is_some();
                    if ui.add_enabled(can_run, egui::Button::new("▶ 运行")).clicked() {
                        self.push_selected_script();
                    }

                    if ui
                        .add_enabled(connected, egui::Button::new("■ 停止"))
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::StopScript);
                    }

                    if ui
                        .add_enabled(connected, egui::Button::new("↻ 复位"))
                        .on_hover_text("发送 SYS_RESET 软重启 OpenMV（开启自动重连后会自动重新连接）")
                        .clicked()
                    {
                        let _ = self.cmd_tx.send(WorkerCommand::ResetDevice);
                    }

                    ui.separator();

                    if ui
                        .checkbox(&mut self.watch_auto_push, "监听文件保存自动推送")
                        .changed()
                        && self.watch_auto_push
                    {
                        // Sync current mtime so enabling the checkbox doesn't immediately double-push
                        if let Some(ref path) = self.script_path {
                            self.last_script_mtime = std::fs::metadata(path)
                                .ok()
                                .and_then(|m| m.modified().ok());
                        }
                    }

                    ui.separator();

                    if ui
                        .checkbox(&mut self.auto_reconnect, "断线自动重连")
                        .changed()
                    {
                        let _ = self
                            .cmd_tx
                            .send(WorkerCommand::SetAutoReconnect(self.auto_reconnect));
                    }
                });
            });

        // --- 2. Bottom Log Area ---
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
                            .add_enabled(latest_frame.is_some(), egui::Button::new("保存当前帧"))
                            .clicked()
                        {
                            self.save_current_frame_dialog(latest_frame.as_ref());
                        }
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
                            ui.label(egui::RichText::new(line).monospace().size(12.5));
                        }
                    });
            });

        // --- 3. Central Video + LAB Picker Area ---
        egui::CentralPanel::default().show(ctx, |ui| {
            // LAB Picker Bar
            ui.horizontal(|ui| {
                if let Some(lab) = self.roi_lab {
                    let tuple = lab.to_openmv_tuple();
                    ui.label("LAB 阈值 (L_min, L_max, A_min, A_max, B_min, B_max):");
                    ui.label(
                        egui::RichText::new(&tuple)
                            .monospace()
                            .strong()
                            .color(egui::Color32::from_rgb(100, 235, 170)),
                    );
                    if ui.button("一键复制 LAB 阈值").clicked() {
                        ctx.copy_text(tuple);
                        self.copy_feedback_until = Some(Instant::now() + Duration::from_secs(2));
                    }
                    if ui.button("清除框选").clicked() {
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
                        egui::RichText::new(
                            "提示：在画面上按住鼠标左键拖拽框选区域，即可实时计算 OpenMV LAB 阈值（右键清除）",
                        )
                        .color(egui::Color32::from_gray(150)),
                    );
                }
            });

            ui.separator();

            // Aspect-ratio video viewport
            let avail = ui.available_size();
            let (viewport_rect, _) = ui.allocate_exact_size(avail, egui::Sense::hover());
            let painter = ui.painter_at(viewport_rect);
            painter.rect_filled(viewport_rect, 4.0, egui::Color32::from_rgb(18, 20, 24));

            let tex_id = self.texture.as_ref().map(|t| t.id());
            if let (Some(tex_id), Some(frame_data)) = (tex_id, &latest_frame) {
                let img_w = frame_data.width.max(1) as f32;
                let img_h = frame_data.height.max(1) as f32;
                let scale = (viewport_rect.width() / img_w)
                    .min(viewport_rect.height() / img_h)
                    .max(0.01);
                let disp_size = egui::vec2(img_w * scale, img_h * scale);
                let img_rect = egui::Rect::from_center_size(viewport_rect.center(), disp_size);

                // Render texture
                painter.image(
                    tex_id,
                    img_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );

                // Handle ROI mouse interaction inside image rect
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

                // Draw ROI overlay rectangle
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
                    painter.rect_filled(
                        sel_rect,
                        0.0,
                        egui::Color32::from_rgba_unmultiplied(80, 230, 160, 35),
                    );
                    painter.rect_stroke(
                        sel_rect,
                        0.0,
                        egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(80, 235, 160)),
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

            // Keep default monospace first for crisp ASCII/numbers, fallback to YaHei for CJK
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
