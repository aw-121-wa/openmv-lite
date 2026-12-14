#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod lab;
mod protocol_v2;
mod server;
mod state;
mod usbdbg;
mod vision;

use crate::app::OpenMvApp;
use crate::state::SharedState;
use eframe::egui;
use std::sync::{mpsc, Arc, RwLock};

fn main() -> eframe::Result<()> {
    let shared = Arc::new(RwLock::new(SharedState::default()));
    let (cmd_tx, cmd_rx) = mpsc::channel();

    // Thread 3: Local HTTP server (127.0.0.1:18080) for AI Agents
    server::spawn_http_server(Arc::clone(&shared), cmd_tx.clone());

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("OpenMV Lite")
            .with_inner_size([1120.0, 760.0])
            .with_min_inner_size([820.0, 540.0]),
        ..Default::default()
    };

    // Thread 1: egui UI main thread
    eframe::run_native(
        "OpenMV Lite",
        native_options,
        Box::new(move |cc| {
            // Thread 2: USBDBG serial communication worker thread
            usbdbg::spawn_usbdbg_worker(Arc::clone(&shared), cmd_rx, cc.egui_ctx.clone());
            Ok(Box::new(OpenMvApp::new(cc, shared, cmd_tx)))
        }),
    )
}
