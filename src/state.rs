use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

pub const MAX_LOG_LINES: usize = 300;

/// OpenMV LAB threshold range:
/// L: 0..=100, A: -128..=127, B: -128..=127
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabThreshold {
    pub l_min: i32,
    pub l_max: i32,
    pub a_min: i32,
    pub a_max: i32,
    pub b_min: i32,
    pub b_max: i32,
}

impl LabThreshold {
    pub fn to_openmv_tuple(&self) -> String {
        format!(
            "({}, {}, {}, {}, {}, {})",
            self.l_min, self.l_max, self.a_min, self.a_max, self.b_min, self.b_max
        )
    }
}

/// Decoded video frame shared between the USBDBG thread, UI thread, and HTTP server.
#[derive(Clone, Debug)]
pub struct FrameData {
    pub width: u32,
    pub height: u32,
    /// Raw RGB888 pixel buffer (`width * height * 3` bytes) for egui display & LAB sampling.
    pub rgb: Vec<u8>,
    /// Original JPEG bytes if the camera streamed JPEG directly (avoids re-encoding).
    pub jpeg: Option<Vec<u8>>,
    /// Monotonically increasing frame sequence number.
    pub seq: u64,
}

impl FrameData {
    /// Returns cached JPEG bytes if available, otherwise encodes `self.rgb` as JPEG on demand.
    pub fn to_jpeg_bytes(&self) -> Result<Vec<u8>, String> {
        if let Some(ref bytes) = self.jpeg {
            return Ok(bytes.clone());
        }
        let mut out = Vec::with_capacity((self.width * self.height / 4).max(4096) as usize);
        let mut encoder = JpegEncoder::new_with_quality(&mut out, 85);
        encoder
            .encode(&self.rgb, self.width, self.height, ExtendedColorType::Rgb8)
            .map_err(|e| format!("JPEG encode failed: {e}"))?;
        Ok(out)
    }
}

/// Commands sent from UI or HTTP server to the USBDBG background worker thread.
#[derive(Debug)]
pub enum WorkerCommand {
    Connect { port_name: String, baud_rate: u32 },
    Disconnect,
    ExecScript { script: String },
    DeployScript { script: String, reset: bool },
    StopScript,
    ResetDevice,
    SetAutoReconnect(bool),
}

/// Shared state protected by `Arc<RwLock<SharedState>>`.
pub struct SharedState {
    pub connected: bool,
    pub port_name: Option<String>,
    pub status_message: String,
    pub fps: f32,
    pub frame: Option<Arc<FrameData>>,
    pub logs: VecDeque<String>,
    pub log_version: u64,
    pub total_logs_pushed: u64,
    pub roi_lab: Option<LabThreshold>,
    /// Vision dataset capture state (shared between UI and HTTP API).
    pub dataset_active: bool,
    pub dataset_dir: Option<PathBuf>,
    pub dataset_count: u64,
    pub dataset_interval_ms: u64,
    /// Accumulates partial log text until a newline arrives.
    pending_log_line: String,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            connected: false,
            port_name: None,
            status_message: "未连接".to_owned(),
            fps: 0.0,
            frame: None,
            logs: VecDeque::with_capacity(MAX_LOG_LINES),
            log_version: 0,
            total_logs_pushed: 0,
            roi_lab: None,
            dataset_active: false,
            dataset_dir: None,
            dataset_count: 0,
            dataset_interval_ms: 300,
            pending_log_line: String::new(),
        }
    }
}

impl SharedState {
    /// Push a single complete system/status log line.
    pub fn push_system_log(&mut self, msg: impl Into<String>) {
        self.push_line_internal(msg.into());
    }

    /// Append raw text received from OpenMV `USBDBG_TX_BUF` (may contain partial or multiple lines).
    pub fn append_device_log(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        for ch in chunk.chars() {
            match ch {
                '\r' => {}
                '\n' => {
                    let line = std::mem::take(&mut self.pending_log_line);
                    self.push_line_internal(line);
                }
                _ => {
                    self.pending_log_line.push(ch);
                    if self.pending_log_line.len() > 2048 {
                        let line = std::mem::take(&mut self.pending_log_line);
                        self.push_line_internal(line);
                    }
                }
            }
        }
        // If there is non-empty partial output without a trailing newline, keep it visible
        // by bumping log_version when complete lines arrive; flush partial lines if needed.
    }

    /// Flush any pending partial device line into the ring buffer.
    pub fn flush_pending_log(&mut self) {
        if !self.pending_log_line.is_empty() {
            let line = std::mem::take(&mut self.pending_log_line);
            self.push_line_internal(line);
        }
    }

    pub fn clear_logs(&mut self) {
        self.logs.clear();
        self.pending_log_line.clear();
        self.log_version = self.log_version.wrapping_add(1);
    }

    pub fn recent_logs(&self, count: usize) -> Vec<String> {
        let len = self.logs.len();
        let start = len.saturating_sub(count);
        self.logs.iter().skip(start).cloned().collect()
    }

    /// Returns only the log lines pushed strictly after `since_cursor`.
    pub fn logs_since(&self, since_cursor: u64) -> Vec<String> {
        let added = self.total_logs_pushed.saturating_sub(since_cursor) as usize;
        let take_n = added.min(self.logs.len());
        let start = self.logs.len().saturating_sub(take_n);
        self.logs.iter().skip(start).cloned().collect()
    }

    fn push_line_internal(&mut self, line: String) {
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
        self.total_logs_pushed = self.total_logs_pushed.saturating_add(1);
        self.log_version = self.log_version.wrapping_add(1);
    }
}

pub type AppShared = Arc<RwLock<SharedState>>;
