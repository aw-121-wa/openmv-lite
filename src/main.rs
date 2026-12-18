#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod config;
mod dfu;
mod editor;
mod lab;
mod mcp;
mod protocol_v2;
mod recorder;
mod server;
mod state;
mod usbdbg;
mod util;
mod vision;

use crate::app::OpenMvApp;
use crate::config::CliOptions;
use crate::state::SharedState;
use eframe::egui;
use std::sync::{mpsc, Arc, RwLock};

fn main() -> eframe::Result<()> {
    let cli = CliOptions::parse();

    // Stdio MCP bridge mode (`openmv-lite.exe --mcp [--http-port 18080]`)
    if cli.mcp_stdio {
        mcp::run_mcp_stdio_bridge(cli.http_port);
        return Ok(());
    }

    let shared = Arc::new(RwLock::new(SharedState::default()));
    let (cmd_tx, cmd_rx) = mpsc::channel();

    // Thread 3: Local HTTP + MCP server (127.0.0.1:<port>) for AI Agents
    server::spawn_http_server(Arc::clone(&shared), cmd_tx.clone(), cli.http_port);

    let title = if cli.http_port == config::DEFAULT_HTTP_PORT {
        "OpenMV Lite".to_owned()
    } else {
        format!("OpenMV Lite (:{})", cli.http_port)
    };

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title.clone())
            .with_inner_size([1160.0, 790.0])
            .with_min_inner_size([860.0, 560.0]),
        ..Default::default()
    };

    // Thread 1: egui UI main thread
    eframe::run_native(
        &title,
        native_options,
        Box::new(move |cc| {
            // Thread 2: USBDBG / Protocol V2 serial communication worker thread
            usbdbg::spawn_usbdbg_worker(Arc::clone(&shared), cmd_rx, cc.egui_ctx.clone());
            // Background async serial port scanner (keeps UI thread 0ms non-blocking)
            server::spawn_port_scanner(Arc::clone(&shared), cc.egui_ctx.clone());
            Ok(Box::new(OpenMvApp::new(cc, shared, cmd_tx, cli.http_port)))
        }),
    )
}
