use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

pub const MAX_LOG_LINES: usize = 300;
pub const MAX_HISTORY_FRAMES: usize = 120;
pub const MAX_PLOT_POINTS: usize = 300;
pub const MAX_PLOT_CHANNELS: usize = 6;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedPortInfo {
    pub port_name: String,
    pub label: String,
    pub is_openmv: bool,
    pub vid: Option<String>,
    pub pid: Option<String>,
    pub description: String,
}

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
    EnterBootloader,
    SetAutoReconnect(bool),
}

/// Shared state protected by `Arc<RwLock<SharedState>>`.
pub struct SharedState {
    pub connected: bool,
    pub port_name: Option<String>,
    pub protocol_version: Option<String>,
    pub firmware_version: Option<String>,
    pub status_message: String,
    pub fps: f32,
    pub frame: Option<Arc<FrameData>>,
    pub prev_frame: Option<Arc<FrameData>>,
    /// Rolling 120-frame ring buffer ("Black-Box Time Machine") for instant rewind & frame-by-frame LAB tuning.
    pub frame_history: VecDeque<Arc<FrameData>>,
    pub anchor_frame: Option<Arc<FrameData>>,
    pub anchor_label: Option<String>,
    /// Cached serial ports enumerated asynchronously off the UI thread.
    pub cached_ports: Vec<CachedPortInfo>,
    pub ports_version: u64,
    /// Real-time serial plotter channels parsed from device `print()` lines.
    pub plot_series: Vec<(String, VecDeque<f32>)>,
    pub plot_paused: bool,
    pub logs: VecDeque<String>,
    pub log_version: u64,
    pub total_logs_pushed: u64,
    pub roi_lab: Option<LabThreshold>,
    /// Shared built-in Python editor buffer for bidirectional human + AI editing.
    pub editor_code: String,
    pub editor_file: Option<String>,
    pub editor_revision: u64,
    /// Vision dataset capture state (shared between UI and HTTP API).
    pub dataset_active: bool,
    pub dataset_dir: Option<PathBuf>,
    pub dataset_count: u64,
    pub dataset_interval_ms: u64,
    /// True while a background DFU firmware update is in progress.
    pub dfu_busy: bool,
    /// Accumulates partial log text until a newline arrives.
    pending_log_line: String,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            connected: false,
            port_name: None,
            protocol_version: None,
            firmware_version: None,
            status_message: "未连接".to_owned(),
            fps: 0.0,
            frame: None,
            prev_frame: None,
            frame_history: VecDeque::with_capacity(MAX_HISTORY_FRAMES),
            anchor_frame: None,
            anchor_label: None,
            cached_ports: Vec::new(),
            ports_version: 0,
            plot_series: Vec::new(),
            plot_paused: false,
            logs: VecDeque::with_capacity(MAX_LOG_LINES),
            log_version: 0,
            total_logs_pushed: 0,
            roi_lab: None,
            editor_code: String::new(),
            editor_file: None,
            editor_revision: 0,
            dataset_active: false,
            dataset_dir: None,
            dataset_count: 0,
            dataset_interval_ms: 300,
            dfu_busy: false,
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

    pub fn clear_plot(&mut self) {
        self.plot_series.clear();
    }

    fn ingest_plot_line(&mut self, line: &str) {
        if self.plot_paused {
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('[')
            || trimmed.starts_with(">>>")
            || trimmed.starts_with("Traceback")
            || trimmed.starts_with("File ")
            || trimmed.contains("<<OMVFS_")
        {
            return;
        }
        let pairs = parse_plot_samples(trimmed);
        if pairs.is_empty() {
            return;
        }
        for (name, val) in pairs {
            if !val.is_finite() {
                continue;
            }
            if let Some((_, series)) = self.plot_series.iter_mut().find(|(k, _)| k == &name) {
                if series.len() >= MAX_PLOT_POINTS {
                    series.pop_front();
                }
                series.push_back(val);
            } else if self.plot_series.len() < MAX_PLOT_CHANNELS {
                let mut dq = VecDeque::with_capacity(MAX_PLOT_POINTS);
                dq.push_back(val);
                self.plot_series.push((name, dq));
            }
        }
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
        self.ingest_plot_line(&line);
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
        self.total_logs_pushed = self.total_logs_pushed.saturating_add(1);
        self.log_version = self.log_version.wrapping_add(1);
    }
}

/// Parse `key: val`, `key=val`, or pure numeric columns (CSV/whitespace) for the serial plotter.
pub fn parse_plot_samples(line: &str) -> Vec<(String, f32)> {
    let mut named = Vec::new();
    let tokens: Vec<&str> = line
        .split(|c: char| c == ',' || c == ';' || c == '\t' || c == ' ')
        .filter(|s| !s.is_empty())
        .collect();

    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if let Some(pos) = tok.find('=').or_else(|| tok.find(':')) {
            let k = tok[..pos].trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-');
            let v_str = tok[pos + 1..].trim();
            if !k.is_empty() && k.chars().any(|c| c.is_alphabetic()) {
                if !v_str.is_empty() {
                    if let Ok(v) = v_str.parse::<f32>() {
                        named.push((k.to_owned(), v));
                        i += 1;
                        continue;
                    }
                } else if i + 1 < tokens.len() {
                    if let Ok(v) = tokens[i + 1].parse::<f32>() {
                        named.push((k.to_owned(), v));
                        i += 2;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    if !named.is_empty() {
        return named;
    }

    if !tokens.is_empty() && tokens.len() <= MAX_PLOT_CHANNELS {
        let mut nums = Vec::with_capacity(tokens.len());
        let mut all_num = true;
        for (idx, tok) in tokens.iter().enumerate() {
            if let Ok(v) = tok.parse::<f32>() {
                nums.push((format!("ch{}", idx + 1), v));
            } else {
                all_num = false;
                break;
            }
        }
        if all_num {
            return nums;
        }
    }
    Vec::new()
}

pub type AppShared = Arc<RwLock<SharedState>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_plot_samples() {
        let a = parse_plot_samples("err: -12.5, out: 30.25");
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].0, "err");
        assert!((a[0].1 - (-12.5)).abs() < 1e-4);
        assert_eq!(a[1].0, "out");
        assert!((a[1].1 - 30.25).abs() < 1e-4);

        let b = parse_plot_samples("x=120 y=80");
        assert_eq!(b, vec![("x".to_owned(), 120.0), ("y".to_owned(), 80.0)]);

        let c = parse_plot_samples("1.5, 2.5, -3.0");
        assert_eq!(
            c,
            vec![
                ("ch1".to_owned(), 1.5),
                ("ch2".to_owned(), 2.5),
                ("ch3".to_owned(), -3.0)
            ]
        );
    }
}
