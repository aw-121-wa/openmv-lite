#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod config;
mod dfu;
mod editor;
mod history_lab;
mod inputs;
mod lab;
mod lighting;
mod maix;
mod mcp;
mod protocol_v2;
mod recorder;
mod server;
mod state;
mod usbdbg;
mod util;
mod vision;

mod workspace;
use crate::config::CliOptions;
use eframe::egui;

fn main() -> eframe::Result<()> {
    let cli = CliOptions::parse();
    if cli.mcp_stdio {
        mcp::run_mcp_stdio_bridge(cli.http_port);
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("VisionLink")
            .with_inner_size([1240., 810.])
            .with_min_inner_size([940., 620.]),
        ..Default::default()
    };
    eframe::run_native(
        "VisionLink",
        options,
        Box::new(move |cc| {
            Ok(Box::new(workspace::Workspace::new(
                &cc.egui_ctx,
                cli.board,
                cli.http_port,
            )))
        }),
    )
}
