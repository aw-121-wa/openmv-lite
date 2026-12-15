use crate::protocol_v2::ProtocolV2Client;
use crate::state::{now_ts_ms, AppShared, FrameData, WorkerCommand};
use crate::util::build_flash_deploy_script;
use eframe::egui;
use image::ImageFormat;
use serialport::{ClearBuffer, SerialPort, SerialPortType};
use std::io::{ErrorKind, Read, Write};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

// OpenMV USBDBG protocol constants (per openmv/tools/pyopenmv.py)
pub const USBDBG_CMD_HEADER: u8 = 0x30;
pub const USBDBG_SCRIPT_EXEC: u8 = 0x05;
pub const USBDBG_SCRIPT_STOP: u8 = 0x06;
pub const USBDBG_SYS_RESET: u8 = 0x0C;
pub const USBDBG_FB_ENABLE: u8 = 0x0D;
pub const USBDBG_FRAME_SIZE: u8 = 0x81;
pub const USBDBG_FRAME_DUMP: u8 = 0x82;
pub const USBDBG_TX_BUF_LEN: u8 = 0x8E;
pub const USBDBG_TX_BUF: u8 = 0x8F;

const SERIAL_TIMEOUT: Duration = Duration::from_millis(300);
const RECONNECT_INTERVAL: Duration = Duration::from_millis(400);
const OPENMV_VIDS: &[u16] = &[0x1209, 0x37C5, 0x0483];
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_TX_BUF_BYTES: usize = 64 * 1024;
const MAX_CONSECUTIVE_TIMEOUTS: u32 = 5;

#[derive(Debug)]
pub enum UsbDbgError {
    Timeout,
    Io(std::io::Error),
    Protocol(String),
}

impl std::fmt::Display for UsbDbgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UsbDbgError::Timeout => write!(f, "串口读写超时"),
            UsbDbgError::Io(e) => write!(f, "串口 I/O 错误: {e}"),
            UsbDbgError::Protocol(msg) => write!(f, "协议错误: {msg}"),
        }
    }
}

impl From<std::io::Error> for UsbDbgError {
    fn from(err: std::io::Error) -> Self {
        if err.kind() == ErrorKind::TimedOut {
            UsbDbgError::Timeout
        } else {
            UsbDbgError::Io(err)
        }
    }
}

/// Low-level OpenMV USBDBG binary protocol wrapper over a single serial port.
pub struct UsbDbgClient {
    port: Box<dyn SerialPort>,
}

impl UsbDbgClient {
    pub fn from_port(mut port: Box<dyn SerialPort>) -> Self {
        let _ = port.set_timeout(SERIAL_TIMEOUT);
        let _ = port.clear(ClearBuffer::All);
        Self { port }
    }

    #[allow(dead_code)]
    pub fn open(port_name: &str, baud_rate: u32) -> Result<Self, String> {
        let mut port = serialport::new(port_name, baud_rate)
            .timeout(SERIAL_TIMEOUT)
            .open()
            .map_err(|e| format!("无法打开串口 {port_name}: {e}"))?;

        // Pull DTR high so OpenMV USB VCP recognizes the host connection.
        let _ = port.write_data_terminal_ready(true);
        let _ = port.clear(ClearBuffer::All);

        Ok(Self { port })
    }

    fn write_header(&mut self, cmd: u8, xfer_length: u32) -> Result<(), UsbDbgError> {
        let len = xfer_length.to_le_bytes();
        let header = [USBDBG_CMD_HEADER, cmd, len[0], len[1], len[2], len[3]];
        self.port.write_all(&header)?;
        Ok(())
    }

    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), UsbDbgError> {
        let mut offset = 0;
        while offset < buf.len() {
            match self.port.read(&mut buf[offset..]) {
                Ok(0) => {
                    return Err(UsbDbgError::Io(std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "serial port returned EOF",
                    )));
                }
                Ok(n) => offset += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(UsbDbgError::from(e)),
            }
        }
        Ok(())
    }

    /// `USBDBG_FB_ENABLE = 0x0D` (`xfer_length = 4`, payload = LE `u32` 1 or 0)
    pub fn fb_enable(&mut self, enable: bool) -> Result<(), UsbDbgError> {
        let val: u32 = if enable { 1 } else { 0 };
        self.write_header(USBDBG_FB_ENABLE, 4)?;
        self.port.write_all(&val.to_le_bytes())?;
        self.port.flush()?;
        Ok(())
    }

    /// `USBDBG_SCRIPT_STOP = 0x06` (`xfer_length = 0`)
    pub fn script_stop(&mut self) -> Result<(), UsbDbgError> {
        self.write_header(USBDBG_SCRIPT_STOP, 0)?;
        self.port.flush()?;
        Ok(())
    }

    /// `USBDBG_SYS_RESET = 0x0C` (`xfer_length = 0`)
    pub fn sys_reset(&mut self) -> Result<(), UsbDbgError> {
        self.write_header(USBDBG_SYS_RESET, 0)?;
        self.port.flush()?;
        Ok(())
    }

    /// `USBDBG_SCRIPT_EXEC = 0x05` (`xfer_length = script.len()`, followed by UTF-8 bytes)
    pub fn script_exec(&mut self, script: &str) -> Result<(), UsbDbgError> {
        let bytes = script.as_bytes();
        let len = u32::try_from(bytes.len())
            .map_err(|_| UsbDbgError::Protocol("脚本长度超出 u32 范围".to_owned()))?;
        self.write_header(USBDBG_SCRIPT_EXEC, len)?;
        self.port.write_all(bytes)?;
        self.port.flush()?;
        Ok(())
    }

    /// `USBDBG_FRAME_SIZE = 0x81` (`xfer_length = 12` -> `(w, h, bpp)`)
    pub fn frame_size(&mut self) -> Result<(u32, u32, u32), UsbDbgError> {
        self.write_header(USBDBG_FRAME_SIZE, 12)?;
        self.port.flush()?;
        let mut buf = [0u8; 12];
        self.read_exact_bytes(&mut buf)?;
        let w = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let h = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let bpp = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        Ok((w, h, bpp))
    }

    /// `USBDBG_FRAME_DUMP = 0x82`
    pub fn frame_dump(
        &mut self,
        w: u32,
        h: u32,
        bpp: u32,
        seq: u64,
    ) -> Result<Option<FrameData>, UsbDbgError> {
        if w == 0 || h == 0 || bpp == 0 {
            return Ok(None);
        }
        if w > 4096 || h > 4096 {
            return Err(UsbDbgError::Protocol(format!(
                "异常分辨率: {w}x{h} (bpp={bpp})"
            )));
        }

        let size: usize = if bpp > 3 {
            // JPEG compressed stream: length equals bpp
            bpp as usize
        } else {
            let pixels = (w as usize).saturating_mul(h as usize);
            match bpp {
                1 => pixels,     // Grayscale
                2 => pixels * 2, // RGB565
                3 => pixels * 3, // RGB888 fallback
                _ => return Ok(None),
            }
        };

        if size == 0 || size > MAX_FRAME_BYTES {
            return Err(UsbDbgError::Protocol(format!("异常帧大小: {size} bytes")));
        }

        self.write_header(USBDBG_FRAME_DUMP, size as u32)?;
        self.port.flush()?;

        let mut raw = vec![0u8; size];
        self.read_exact_bytes(&mut raw)?;

        if bpp > 3 {
            // JPEG stream: cache original bytes and decode for egui display
            match image::load_from_memory_with_format(&raw, ImageFormat::Jpeg) {
                Ok(img) => {
                    let rgb_img = img.to_rgb8();
                    let (dw, dh) = rgb_img.dimensions();
                    Ok(Some(FrameData {
                        width: dw,
                        height: dh,
                        rgb: rgb_img.into_raw(),
                        jpeg: Some(raw),
                        seq,
                        ts_ms: now_ts_ms(),
                        log_cursor: 0,
                    }))
                }
                Err(_) => {
                    // Gracefully skip a malformed JPEG frame without dropping connection
                    Ok(None)
                }
            }
        } else if bpp == 1 {
            // Grayscale -> RGB888
            let mut rgb = Vec::with_capacity(size * 3);
            for g in raw {
                rgb.push(g);
                rgb.push(g);
                rgb.push(g);
            }
            Ok(Some(FrameData {
                width: w,
                height: h,
                rgb,
                jpeg: None,
                seq,
                ts_ms: now_ts_ms(),
                log_cursor: 0,
            }))
        } else if bpp == 2 {
            // OpenMV RGB565 (big-endian in framebuffer) -> RGB888
            let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
            for chunk in raw.chunks_exact(2) {
                let pixel = u16::from_be_bytes([chunk[0], chunk[1]]);
                let r5 = ((pixel >> 11) & 0x1F) as u8;
                let g6 = ((pixel >> 5) & 0x3F) as u8;
                let b5 = (pixel & 0x1F) as u8;
                rgb.push((r5 << 3) | (r5 >> 2));
                rgb.push((g6 << 2) | (g6 >> 4));
                rgb.push((b5 << 3) | (b5 >> 2));
            }
            Ok(Some(FrameData {
                width: w,
                height: h,
                rgb,
                jpeg: None,
                seq,
                ts_ms: now_ts_ms(),
                log_cursor: 0,
            }))
        } else {
            // bpp == 3: already RGB888
            Ok(Some(FrameData {
                width: w,
                height: h,
                rgb: raw,
                jpeg: None,
                seq,
                ts_ms: now_ts_ms(),
                log_cursor: 0,
            }))
        }
    }

    /// `USBDBG_TX_BUF_LEN = 0x8E` (`xfer_length = 4` -> readable log length)
    pub fn tx_buf_len(&mut self) -> Result<u32, UsbDbgError> {
        self.write_header(USBDBG_TX_BUF_LEN, 4)?;
        self.port.flush()?;
        let mut buf = [0u8; 4];
        self.read_exact_bytes(&mut buf)?;
        Ok(u32::from_le_bytes(buf))
    }

    /// `USBDBG_TX_BUF = 0x8F` (`xfer_length = len` -> UTF-8 log text)
    pub fn tx_buf(&mut self, len: u32) -> Result<String, UsbDbgError> {
        if len == 0 {
            return Ok(String::new());
        }
        let read_len = (len as usize).min(MAX_TX_BUF_BYTES);
        self.write_header(USBDBG_TX_BUF, read_len as u32)?;
        self.port.flush()?;
        let mut buf = vec![0u8; read_len];
        self.read_exact_bytes(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }
}

/// Unified OpenMV device handle supporting both:
/// - OpenMV Protocol V2 (`0xD5AA`, firmware v5.0+)
/// - Legacy USBDBG v1 (`0x30`, firmware v4.x)
enum OpenMvDevice {
    V2(ProtocolV2Client),
    LegacyV1(UsbDbgClient),
}

impl OpenMvDevice {
    fn open_auto(port_name: &str, baud_rate: u32) -> Result<Self, String> {
        let mut port = serialport::new(port_name, baud_rate)
            .timeout(SERIAL_TIMEOUT)
            .open()
            .map_err(|e| format!("无法打开串口 {port_name}: {e}"))?;

        let _ = port.write_data_terminal_ready(true);
        let _ = port.clear(ClearBuffer::All);

        // Try OpenMV Protocol V2 (v5.0+) first; fall back to Legacy USBDBG v1 (v4.x)
        match ProtocolV2Client::try_handshake(port) {
            Ok(v2) => Ok(OpenMvDevice::V2(v2)),
            Err((port, _)) => Ok(OpenMvDevice::LegacyV1(UsbDbgClient::from_port(port))),
        }
    }

    /// Used by auto-reconnect: verifies the device actually responds to either
    /// Protocol V2 or Legacy USBDBG v1 so a still-booting board doesn't flap.
    fn open_auto_verified(port_name: &str, baud_rate: u32) -> Result<Self, String> {
        let mut port = serialport::new(port_name, baud_rate)
            .timeout(SERIAL_TIMEOUT)
            .open()
            .map_err(|e| format!("无法打开串口 {port_name}: {e}"))?;

        let _ = port.write_data_terminal_ready(true);
        let _ = port.clear(ClearBuffer::All);

        match ProtocolV2Client::try_handshake(port) {
            Ok(v2) => Ok(OpenMvDevice::V2(v2)),
            Err((port, _)) => {
                let mut v1 = UsbDbgClient::from_port(port);
                if v1.tx_buf_len().is_ok() {
                    Ok(OpenMvDevice::LegacyV1(v1))
                } else {
                    Err(format!("串口 {port_name} 尚未就绪"))
                }
            }
        }
    }

    fn protocol_label(&self) -> String {
        match self {
            OpenMvDevice::V2(v2) => format!("Protocol V2 / FW {}", v2.firmware_version),
            OpenMvDevice::LegacyV1(_) => "USBDBG v1 (Legacy)".to_owned(),
        }
    }

    fn protocol_and_fw(&self) -> (String, Option<String>) {
        match self {
            OpenMvDevice::V2(v2) => ("v2".to_owned(), Some(v2.firmware_version.clone())),
            OpenMvDevice::LegacyV1(_) => ("v1".to_owned(), None),
        }
    }

    fn fb_enable(&mut self, enable: bool) -> Result<(), UsbDbgError> {
        match self {
            OpenMvDevice::V2(v2) => v2.fb_enable(enable),
            OpenMvDevice::LegacyV1(v1) => v1.fb_enable(enable),
        }
    }

    fn sys_reset(&mut self) -> Result<(), UsbDbgError> {
        match self {
            OpenMvDevice::V2(v2) => v2.sys_reset(),
            OpenMvDevice::LegacyV1(v1) => v1.sys_reset(),
        }
    }

    fn sys_boot(&mut self) -> Result<(), UsbDbgError> {
        match self {
            OpenMvDevice::V2(v2) => v2.sys_boot(),
            OpenMvDevice::LegacyV1(v1) => v1.script_exec("import machine\nmachine.bootloader()\n"),
        }
    }

    fn script_stop(&mut self) -> Result<(), UsbDbgError> {
        match self {
            OpenMvDevice::V2(v2) => v2.script_stop(),
            OpenMvDevice::LegacyV1(v1) => v1.script_stop(),
        }
    }

    fn script_exec(&mut self, script: &str) -> Result<(), UsbDbgError> {
        match self {
            OpenMvDevice::V2(v2) => {
                v2.fb_enable(true)?;
                v2.script_exec(script)
            }
            OpenMvDevice::LegacyV1(v1) => {
                v1.script_stop()?;
                std::thread::sleep(Duration::from_millis(20));
                v1.fb_enable(true)?;
                v1.script_exec(script)
            }
        }
    }

    fn poll_logs(&mut self) -> Result<String, UsbDbgError> {
        match self {
            OpenMvDevice::V2(v2) => v2.poll_logs(),
            OpenMvDevice::LegacyV1(v1) => {
                let len = v1.tx_buf_len()?;
                if len > 0 {
                    v1.tx_buf(len)
                } else {
                    Ok(String::new())
                }
            }
        }
    }

    fn poll_frame(&mut self, seq: u64) -> Result<Option<FrameData>, UsbDbgError> {
        match self {
            OpenMvDevice::V2(v2) => v2.poll_frame(seq),
            OpenMvDevice::LegacyV1(v1) => {
                let (w, h, bpp) = v1.frame_size()?;
                if w > 0 && h > 0 && bpp > 0 {
                    v1.frame_dump(w, h, bpp, seq)
                } else {
                    Ok(None)
                }
            }
        }
    }
}

/// Spawns the dedicated USBDBG background communication thread.
/// Never blocks the egui UI thread; notifies UI via `egui::Context::request_repaint()`.
pub fn spawn_usbdbg_worker(
    shared: AppShared,
    cmd_rx: Receiver<WorkerCommand>,
    egui_ctx: egui::Context,
) {
    std::thread::Builder::new()
        .name("usbdbg-worker".to_owned())
        .spawn(move || {
            worker_loop(shared, cmd_rx, egui_ctx);
        })
        .expect("failed to spawn usbdbg-worker thread");
}

struct WorkerCtx {
    auto_reconnect: bool,
    want_connected: bool,
    fb_enabled: bool,
    last_port_name: Option<String>,
    last_baud_rate: u32,
    last_reconnect_attempt: Instant,
    consecutive_timeouts: u32,
    fps_frames: u32,
    fps_window_start: Instant,
}

fn find_reconnect_port(preferred: Option<&str>) -> Option<String> {
    let ports = serialport::available_ports().ok()?;
    if let Some(pref) = preferred {
        if ports.iter().any(|p| p.port_name == pref) {
            return Some(pref.to_owned());
        }
    }
    // Fallback: if Windows reassigned a different COM number on replug, match OpenMV VID
    for p in ports {
        if let SerialPortType::UsbPort(info) = p.port_type {
            if OPENMV_VIDS.contains(&info.vid) {
                return Some(p.port_name);
            }
        }
    }
    None
}

fn disconnect_and_reset(
    client: &mut Option<OpenMvDevice>,
    shared: &AppShared,
    reason: String,
    waiting_reconnect: bool,
    egui_ctx: &egui::Context,
) {
    *client = None;
    if let Ok(mut st) = shared.write() {
        st.connected = false;
        st.port_name = None;
        st.protocol_version = None;
        st.firmware_version = None;
        st.fps = 0.0;
        st.status_message = if waiting_reconnect {
            "等待重连...".to_owned()
        } else {
            "未连接".to_owned()
        };
        st.flush_pending_log();
        if waiting_reconnect {
            st.push_system_log(format!("[系统] {reason}，正在等待设备重新插入..."));
        } else {
            st.push_system_log(format!("[系统] {reason}"));
        }
    }
    egui_ctx.request_repaint();
}

fn worker_loop(shared: AppShared, cmd_rx: Receiver<WorkerCommand>, egui_ctx: egui::Context) {
    let mut client: Option<OpenMvDevice> = None;
    let mut frame_seq: u64 = 0;
    let mut ctx = WorkerCtx {
        auto_reconnect: true,
        want_connected: false,
        fb_enabled: true,
        last_port_name: None,
        last_baud_rate: 921_600,
        last_reconnect_attempt: Instant::now() - RECONNECT_INTERVAL,
        consecutive_timeouts: 0,
        fps_frames: 0,
        fps_window_start: Instant::now(),
    };

    loop {
        // 1. Drain pending commands (block briefly when disconnected to keep CPU low)
        if client.is_none() {
            match cmd_rx.recv_timeout(Duration::from_millis(120)) {
                Ok(cmd) => {
                    handle_command(cmd, &mut client, &shared, &egui_ctx, &mut ctx);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }

            // 1b. Auto-reconnect if unexpectedly disconnected and enabled
            if client.is_none()
                && ctx.want_connected
                && ctx.auto_reconnect
                && ctx.last_reconnect_attempt.elapsed() >= RECONNECT_INTERVAL
            {
                ctx.last_reconnect_attempt = Instant::now();
                if let Some(target_port) = find_reconnect_port(ctx.last_port_name.as_deref()) {
                    if let Ok(mut dev) =
                        OpenMvDevice::open_auto_verified(&target_port, ctx.last_baud_rate)
                    {
                        let proto_label = dev.protocol_label();
                        let (proto_ver, fw_ver) = dev.protocol_and_fw();
                        let fb_res = dev.fb_enable(ctx.fb_enabled);
                        ctx.last_port_name = Some(target_port.clone());
                        ctx.consecutive_timeouts = 0;
                        ctx.fps_frames = 0;
                        ctx.fps_window_start = Instant::now();
                        client = Some(dev);

                        if let Ok(mut st) = shared.write() {
                            st.connected = true;
                            st.port_name = Some(target_port.clone());
                            st.protocol_version = Some(proto_ver);
                            st.firmware_version = fw_ver;
                            st.fps = 0.0;
                            st.status_message = format!("已连接 {target_port}");
                            st.push_system_log(format!(
                                "[系统] 已自动重连到 {target_port} [{proto_label}]"
                            ));
                            if let Err(e) = fb_res {
                                st.push_system_log(format!("[警告] 开启帧缓冲回传失败: {e}"));
                            }
                        }
                        egui_ctx.request_repaint();
                    }
                }
            }
            if client.is_none() {
                continue;
            }
        } else {
            while let Ok(cmd) = cmd_rx.try_recv() {
                handle_command(cmd, &mut client, &shared, &egui_ctx, &mut ctx);
            }
        }

        // 2. If connected, poll framebuffer & tx log buffer
        let Some(dev) = client.as_mut() else {
            continue;
        };

        let mut need_repaint = false;
        let mut fatal_err: Option<String> = None;

        // 2a. Pull TX logs
        match dev.poll_logs() {
            Ok(text) => {
                ctx.consecutive_timeouts = 0;
                if !text.is_empty() {
                    if let Ok(mut st) = shared.write() {
                        st.append_device_log(&text);
                    }
                    need_repaint = true;
                }
            }
            Err(UsbDbgError::Timeout) => {
                ctx.consecutive_timeouts += 1;
            }
            Err(e) => {
                fatal_err = Some(format!("日志读取失败，已断开连接 ({e})"));
            }
        }

        // 2b. Pull latest framebuffer if still healthy and preview stream is enabled
        if ctx.fb_enabled && fatal_err.is_none() && ctx.consecutive_timeouts < MAX_CONSECUTIVE_TIMEOUTS {
            let next_seq = frame_seq.wrapping_add(1);
            match dev.poll_frame(next_seq) {
                Ok(Some(mut frame)) => {
                    ctx.consecutive_timeouts = 0;
                    frame_seq = next_seq;
                    ctx.fps_frames += 1;
                    let elapsed = ctx.fps_window_start.elapsed().as_secs_f32();
                    let updated_fps = if elapsed >= 0.5 {
                        let f = ctx.fps_frames as f32 / elapsed;
                        ctx.fps_frames = 0;
                        ctx.fps_window_start = Instant::now();
                        Some(f)
                    } else {
                        None
                    };

                    if let Ok(mut st) = shared.write() {
                        frame.log_cursor = st.total_logs_pushed;
                        let arc_frame = Arc::new(frame);
                        st.prev_frame = st.frame.take();
                        st.frame = Some(Arc::clone(&arc_frame));
                        if st.frame_history.len() >= crate::state::MAX_HISTORY_FRAMES {
                            st.frame_history.pop_front();
                        }
                        st.frame_history.push_back(arc_frame);
                        if let Some(f) = updated_fps {
                            st.fps = f;
                        }
                    }
                    need_repaint = true;
                }
                Ok(None) => {
                    ctx.consecutive_timeouts = 0;
                    // No new frame ready; decay FPS to 0 if idle > 1.5s
                    if ctx.fps_window_start.elapsed() >= Duration::from_millis(1500) {
                        if let Ok(mut st) = shared.write() {
                            if st.fps > 0.0 {
                                st.fps = 0.0;
                                need_repaint = true;
                            }
                        }
                        ctx.fps_frames = 0;
                        ctx.fps_window_start = Instant::now();
                    }
                }
                Err(UsbDbgError::Timeout) => {
                    ctx.consecutive_timeouts += 1;
                }
                Err(e) => {
                    fatal_err = Some(format!("帧数据读取失败，已断开连接 ({e})"));
                }
            }
        }

        if let Some(reason) = fatal_err {
            ctx.last_reconnect_attempt = Instant::now();
            disconnect_and_reset(
                &mut client,
                &shared,
                reason,
                ctx.want_connected && ctx.auto_reconnect,
                &egui_ctx,
            );
            continue;
        }

        if ctx.consecutive_timeouts >= MAX_CONSECUTIVE_TIMEOUTS {
            ctx.last_reconnect_attempt = Instant::now();
            disconnect_and_reset(
                &mut client,
                &shared,
                "设备连续超时无响应，已自动断开".to_owned(),
                ctx.want_connected && ctx.auto_reconnect,
                &egui_ctx,
            );
            continue;
        }

        if need_repaint {
            egui_ctx.request_repaint();
        }

        // Short pacing sleep to avoid spinning 100% CPU when OpenMV has no new frame
        std::thread::sleep(Duration::from_millis(8));
    }
}

fn handle_command(
    cmd: WorkerCommand,
    client: &mut Option<OpenMvDevice>,
    shared: &AppShared,
    egui_ctx: &egui::Context,
    ctx: &mut WorkerCtx,
) {
    match cmd {
        WorkerCommand::SetAutoReconnect(enabled) => {
            ctx.auto_reconnect = enabled;
            if !enabled && client.is_none() {
                ctx.want_connected = false;
                if let Ok(mut st) = shared.write() {
                    if st.status_message == "等待重连..." {
                        st.status_message = "未连接".to_owned();
                    }
                }
                egui_ctx.request_repaint();
            }
        }
        WorkerCommand::SetFbEnabled(enabled) => {
            ctx.fb_enabled = enabled;
            if let Ok(mut st) = shared.write() {
                st.fb_enabled = enabled;
                if !enabled {
                    st.fps = 0.0;
                }
            }
            if let Some(dev) = client.as_mut() {
                let _ = dev.fb_enable(enabled);
                if let Ok(mut st) = shared.write() {
                    st.push_system_log(if enabled {
                        "[系统] 已恢复 USB 画面预览传输"
                    } else {
                        "[系统] 已暂停 USB 图传（仅看日志模式，板子可跑出接近脱机的真实帧率）"
                    });
                }
            }
            egui_ctx.request_repaint();
        }
        WorkerCommand::Reconnect { rerun_last } => {
            *client = None;
            ctx.want_connected = true;
            let target_port = find_reconnect_port(ctx.last_port_name.as_deref());
            if let Some(port_name) = target_port {
                match OpenMvDevice::open_auto(&port_name, ctx.last_baud_rate) {
                    Ok(mut dev) => {
                        let proto_label = dev.protocol_label();
                        let (proto_ver, fw_ver) = dev.protocol_and_fw();
                        let _ = dev.fb_enable(ctx.fb_enabled);
                        let last_script = shared
                            .read()
                            .ok()
                            .and_then(|st| st.last_exec_script.clone());
                        let mut reran = false;
                        if rerun_last {
                            if let Some(ref s) = last_script {
                                if dev.script_exec(s).is_ok() {
                                    reran = true;
                                }
                            }
                        }
                        ctx.last_port_name = Some(port_name.clone());
                        ctx.consecutive_timeouts = 0;
                        ctx.fps_frames = 0;
                        ctx.fps_window_start = Instant::now();
                        *client = Some(dev);
                        if let Ok(mut st) = shared.write() {
                            st.connected = true;
                            st.port_name = Some(port_name.clone());
                            st.protocol_version = Some(proto_ver);
                            st.firmware_version = fw_ver;
                            st.fps = 0.0;
                            st.status_message = format!("已连接 {port_name}");
                            st.push_system_log(format!(
                                "[系统] 已重新连接到 {port_name} [{proto_label}]{}",
                                if reran { "（已自动重跑上次脚本）" } else { "" }
                            ));
                        }
                    }
                    Err(err) => {
                        disconnect_and_reset(
                            client,
                            shared,
                            format!("重连 {port_name} 失败 ({err})"),
                            ctx.auto_reconnect,
                            egui_ctx,
                        );
                    }
                }
            } else {
                disconnect_and_reset(
                    client,
                    shared,
                    "未检测到 OpenMV 串口，等待设备插入".to_owned(),
                    ctx.auto_reconnect,
                    egui_ctx,
                );
            }
            egui_ctx.request_repaint();
        }
        WorkerCommand::Connect {
            port_name,
            baud_rate,
        } => {
            *client = None;
            ctx.want_connected = true;
            ctx.last_port_name = Some(port_name.clone());
            ctx.last_baud_rate = baud_rate;
            match OpenMvDevice::open_auto(&port_name, baud_rate) {
                Ok(mut dev) => {
                    let proto_label = dev.protocol_label();
                    let (proto_ver, fw_ver) = dev.protocol_and_fw();
                    // Apply current framebuffer streaming preference on connect
                    let fb_res = dev.fb_enable(ctx.fb_enabled);
                    ctx.consecutive_timeouts = 0;
                    ctx.fps_frames = 0;
                    ctx.fps_window_start = Instant::now();
                    *client = Some(dev);

                    if let Ok(mut st) = shared.write() {
                        st.connected = true;
                        st.port_name = Some(port_name.clone());
                        st.protocol_version = Some(proto_ver);
                        st.firmware_version = fw_ver;
                        st.fps = 0.0;
                        st.status_message = format!("已连接 {port_name}");
                        st.push_system_log(format!(
                            "[系统] 已连接到 {port_name} [{proto_label}]"
                        ));
                        if let Err(e) = fb_res {
                            st.push_system_log(format!("[警告] 开启帧缓冲回传失败: {e}"));
                        }
                    }
                }
                Err(err) => {
                    ctx.last_reconnect_attempt = Instant::now();
                    if let Ok(mut st) = shared.write() {
                        st.connected = false;
                        st.port_name = None;
                        st.fps = 0.0;
                        st.status_message = if ctx.auto_reconnect {
                            "等待重连...".to_owned()
                        } else {
                            "连接失败".to_owned()
                        };
                        st.push_system_log(format!("[错误] {err}"));
                    }
                }
            }
            egui_ctx.request_repaint();
        }
        WorkerCommand::Disconnect => {
            ctx.want_connected = false;
            if let Some(dev) = client.as_mut() {
                let _ = dev.fb_enable(false);
            }
            disconnect_and_reset(client, shared, "已主动断开连接".to_owned(), false, egui_ctx);
        }
        WorkerCommand::ResetDevice => {
            if let Some(dev) = client.as_mut() {
                let _ = dev.sys_reset();
                ctx.last_reconnect_attempt = Instant::now();
                disconnect_and_reset(
                    client,
                    shared,
                    "已发送软重启指令 (SYS_RESET)，设备正在重启".to_owned(),
                    ctx.want_connected && ctx.auto_reconnect,
                    egui_ctx,
                );
            } else if let Ok(mut st) = shared.write() {
                st.push_system_log("[提示] 未连接设备，无法执行软重启");
                egui_ctx.request_repaint();
            }
        }
        WorkerCommand::EnterBootloader => {
            if let Some(dev) = client.as_mut() {
                let _ = dev.sys_boot();
                ctx.last_reconnect_attempt = Instant::now();
                disconnect_and_reset(
                    client,
                    shared,
                    "已发送 SYS_BOOT 指令，设备正在进入 DFU 固件更新模式（免跳线）".to_owned(),
                    ctx.want_connected && ctx.auto_reconnect,
                    egui_ctx,
                );
            } else if let Ok(mut st) = shared.write() {
                st.push_system_log("[提示] 当前未连接串口，将直接检测已处于 DFU 模式的设备");
                egui_ctx.request_repaint();
            }
        }
        WorkerCommand::StopScript => {
            if let Some(dev) = client.as_mut() {
                match dev.script_stop() {
                    Ok(()) => {
                        if let Ok(mut st) = shared.write() {
                            st.push_system_log("[系统] 已发送停止脚本指令");
                        }
                    }
                    Err(e) => {
                        ctx.last_reconnect_attempt = Instant::now();
                        disconnect_and_reset(
                            client,
                            shared,
                            format!("停止脚本失败，已断开连接 ({e})"),
                            ctx.want_connected && ctx.auto_reconnect,
                            egui_ctx,
                        );
                    }
                }
            } else if let Ok(mut st) = shared.write() {
                st.push_system_log("[提示] 未连接设备，无法停止脚本");
            }
            egui_ctx.request_repaint();
        }
        WorkerCommand::DeployScript { script, reset } => {
            if let Some(dev) = client.as_mut() {
                let deployer = build_flash_deploy_script(&script, reset);
                match dev.script_exec(&deployer) {
                    Ok(()) => {
                        ctx.consecutive_timeouts = 0;
                        if let Ok(mut st) = shared.write() {
                            st.push_system_log(format!(
                                "[系统] 正在将脚本写入板载 Flash /main.py ({} 字节{})...",
                                script.len(),
                                if reset { ", 写入后自动复位" } else { "" }
                            ));
                        }
                    }
                    Err(e) => {
                        ctx.last_reconnect_attempt = Instant::now();
                        disconnect_and_reset(
                            client,
                            shared,
                            format!("烧录 main.py 失败，已断开连接 ({e})"),
                            ctx.want_connected && ctx.auto_reconnect,
                            egui_ctx,
                        );
                    }
                }
            } else if let Ok(mut st) = shared.write() {
                st.push_system_log("[提示] 未连接设备，无法写入板载 main.py");
            }
            egui_ctx.request_repaint();
        }
        WorkerCommand::ExecScript { script } => {
            if let Ok(mut st) = shared.write() {
                st.last_exec_script = Some(script.clone());
            }
            if let Some(dev) = client.as_mut() {
                match dev.script_exec(&script) {
                    Ok(()) => {
                        ctx.consecutive_timeouts = 0;
                        if let Ok(mut st) = shared.write() {
                            st.push_system_log(format!(
                                "[系统] 已推送并运行脚本 ({} 字节)",
                                script.len()
                            ));
                        }
                    }
                    Err(e) => {
                        ctx.last_reconnect_attempt = Instant::now();
                        disconnect_and_reset(
                            client,
                            shared,
                            format!("推送脚本失败，已断开连接 ({e})"),
                            ctx.want_connected && ctx.auto_reconnect,
                            egui_ctx,
                        );
                    }
                }
            } else if let Ok(mut st) = shared.write() {
                st.push_system_log("[提示] 未连接设备，无法推送脚本");
            }
            egui_ctx.request_repaint();
        }
    }
}
