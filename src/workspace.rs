use crate::{app::OpenMvApp, config, lighting, server, state::SharedState, usbdbg};
use eframe::egui::*;
use std::sync::{mpsc, Arc, RwLock};

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum Board {
    #[default]
    OpenMv,
    K230,
    Maix,
}
impl Board {
    pub const ALL: [Self; 3] = [Self::OpenMv, Self::K230, Self::Maix];
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenMv => "OpenMV",
            Self::K230 => "K230",
            Self::Maix => "MaixCam",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|b| b.name().eq_ignore_ascii_case(s))
    }
    pub fn port(self) -> u16 {
        config::DEFAULT_HTTP_PORT + self as u16
    }
    pub fn supports(self, tool: &str) -> bool {
        match tool {
            "openmv_maixcam" => self == Self::Maix,
            "openmv_ports"
            | "openmv_connect"
            | "openmv_device_info"
            | "openmv_run_and_snap"
            | "openmv_run_file"
            | "openmv_test_script"
            | "openmv_control"
            | "openmv_deploy"
            | "openmv_fs" => self == Self::OpenMv,
            _ => true,
        }
    }
    pub fn route(self, path: &str) -> bool {
        self == Self::OpenMv
            || !matches!(
                path,
                "/ports"
                    | "/connect"
                    | "/reconnect"
                    | "/stream"
                    | "/run"
                    | "/run_file"
                    | "/deploy"
                    | "/stop"
                    | "/reset"
                    | "/bootloader"
                    | "/firmware/update"
                    | "/run_and_snap"
                    | "/test_script"
                    | "/device"
            ) && !path.starts_with("/fs/")
    }
    pub fn template(self) -> &'static str {
        match self{
    Self::OpenMv=>crate::editor::DEFAULT_OPENMV_SCRIPT,
    Self::Maix=>crate::maix::LIVE,
    Self::K230=>"# CanMV K230 · 在 CanMV IDE 中运行\n# 插入现有 RGB565 采集循环\n\nimg = sensor.snapshot()\n\n# 在多场地 LAB 中复制阈值后替换示例值\nthresholds = [(25, 75, 30, 85, 10, 70)]\nblobs = img.find_blobs(thresholds,\n    pixels_threshold=20, area_threshold=20)\nfor b in blobs:\n    img.draw_rectangle(b.rect())\n"
 }
    }
}

pub struct Workspace {
    active: Board,
    pages: [Option<OpenMvApp>; 3],
    ports: [u16; 3],
}
impl Workspace {
    pub fn new(ctx: &Context, board: Board, port: u16) -> Self {
        crate::app::configure_chinese_fonts(ctx);
        crate::app::apply_modern_theme(ctx);
        let mut ports = Board::ALL.map(Board::port);
        if let Some(i) = ports.iter().position(|p| *p == port) {
            ports.swap(i, board as usize)
        }
        ports[board as usize] = port;
        Self {
            active: board,
            pages: Default::default(),
            ports,
        }
    }
    fn page(ctx: &Context, board: Board, port: u16) -> OpenMvApp {
        let mut state = SharedState::default();
        state.board = board;
        let path = config::exe_dir().join(format!("lighting-{port}.json"));
        *state.lighting.lock().unwrap() = lighting::Library::load(path);
        let shared = Arc::new(RwLock::new(state));
        let (tx, rx) = mpsc::channel();
        server::spawn_http_server(shared.clone(), tx.clone(), port);
        if board == Board::OpenMv {
            usbdbg::spawn_usbdbg_worker(shared.clone(), rx, ctx.clone());
            server::spawn_port_scanner(shared.clone(), ctx.clone());
        }
        OpenMvApp::new(board, shared, tx, port)
    }
}

fn mark(p: &Painter, c: Pos2, r: f32, accent: Color32) {
    for i in 0..6 {
        let dir = |n: f32| Vec2::angled((i as f32 + n) * std::f32::consts::TAU / 6.);
        let points = vec![
            c + dir(0.) * r,
            c + dir(0.92) * r,
            c + dir(1.56) * r * 0.47,
            c + dir(0.7) * r * 0.47,
        ];
        p.add(Shape::convex_polygon(
            points,
            accent.gamma_multiply(0.56 + i as f32 * 0.085),
            Stroke::NONE,
        ));
    }
}

impl eframe::App for Workspace {
    fn update(&mut self, ctx: &Context, frame: &mut eframe::Frame) {
        TopBottomPanel::top("visionlink_nav")
            .exact_height(52.)
            .frame(
                Frame::none()
                    .fill(Color32::from_gray(10))
                    .inner_margin(Margin::symmetric(20., 0.)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let (icon, _) = ui.allocate_exact_size(vec2(34., 34.), Sense::hover());
                    mark(ui.painter(), icon.center(), 17., Color32::WHITE);
                    ui.label(
                        RichText::new("VisionLink")
                            .size(19.)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.add_space(30.);
                    for board in Board::ALL {
                        let selected = board == self.active;
                        let (rect, response) =
                            ui.allocate_exact_size(vec2(100., 32.), Sense::click());
                        let a = Color32::from_gray(229);
                        if selected || response.hovered() {
                            ui.painter().rect_filled(
                                rect,
                                8.,
                                if selected {
                                    Color32::from_gray(45)
                                } else {
                                    Color32::from_gray(38)
                                },
                            );
                        }
                        ui.painter().text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            board.name(),
                            FontId::proportional(15.),
                            if selected { a } else { Color32::from_gray(181) },
                        );
                        if response.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                            self.active = board;
                            ctx.request_repaint();
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "MCP  /  localhost:{}",
                                self.ports[self.active as usize]
                            ))
                            .monospace()
                            .color(Color32::from_gray(172)),
                        );
                    });
                });
            });
        let board = self.active;
        let id = board as usize;
        if self.pages[id].is_none() {
            self.pages[id] = Some(Self::page(ctx, board, self.ports[id]));
        }
        for (i, page) in self.pages.iter_mut().enumerate() {
            if let Some(page) = page {
                if i == id {
                    page.update(ctx, frame)
                } else {
                    page.background(ctx)
                }
            }
        }
    }
}

pub fn empty(ui: &mut Ui, rect: Rect, board: Board, online: bool) -> bool {
    if rect.width() < 100. || rect.height() < 84. {
        return false;
    }
    let p = ui.painter_at(rect);
    let a = Color32::from_gray(229);
    let c = rect.center();
    for y in 0..(rect.height() / 24.) as usize {
        for x in 0..(rect.width() / 24.) as usize {
            p.circle_filled(
                rect.min + vec2(12. + 24. * x as f32, 12. + 24. * y as f32),
                0.85,
                Color32::from_gray(28),
            );
        }
    }
    let big = rect.height() > 260.;
    if big {
        let lens = c - vec2(0., 49.);
        mark(&p, lens, 26., Color32::from_gray(176));
    }
    let (title, help, cta) = match board {
        Board::OpenMv if online => (
            "等待相机画面",
            "运行编辑器中的采集脚本，或导入本地图片",
            "导入图片",
        ),
        Board::OpenMv => (
            "连接 OpenMV",
            "从上方选择 USB 串口，或导入本地样本",
            "导入图片",
        ),
        Board::K230 => (
            "接入 K230 画面",
            "使用 CanMV 的 MJPEG 地址，或批量导入样本",
            "选择图像源",
        ),
        Board::Maix if online => (
            "MaixCam 已连接",
            "打开设备面板启动预览，或运行 MaixPy 模板",
            "打开设备面板",
        ),
        Board::Maix => (
            "连接 MaixCam",
            "通过 USB 虚拟网卡或 Wi-Fi 登录 SSH",
            "配置 SSH",
        ),
    };
    let y = if big { c.y + 7. } else { c.y - 30. };
    p.text(
        pos2(c.x, y),
        Align2::CENTER_CENTER,
        title,
        FontId::proportional(21.),
        Color32::from_gray(240),
    );
    if rect.width() > 360. && rect.height() > 145. {
        p.text(
            pos2(c.x, y + 31.),
            Align2::CENTER_CENTER,
            help,
            FontId::proportional(14.),
            Color32::from_gray(172),
        );
    }
    let button = Rect::from_center_size(
        pos2(c.x, y + if rect.height() > 145. { 77. } else { 42. }),
        vec2(135., 34.),
    );
    let response = ui.interact(button, Id::new("empty_action"), Sense::click());
    p.rect_filled(
        button,
        8.,
        if response.hovered() {
            a
        } else {
            Color32::from_gray(229)
        },
    );
    p.text(
        button.center(),
        Align2::CENTER_CENTER,
        cta,
        FontId::proportional(14.),
        Color32::from_gray(23),
    );
    response.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_controls() {
        assert_eq!(Board::ALL.map(Board::port), [18080, 18081, 18082]);
        for b in Board::ALL {
            assert_eq!(b.route("/firmware/update"), b == Board::OpenMv);
            assert_eq!(b.supports("openmv_maixcam"), b == Board::Maix);
            assert_eq!(b.supports("openmv_deploy"), b == Board::OpenMv);
            assert!(b.supports("openmv_lighting_lab"));
        }
    }
}
