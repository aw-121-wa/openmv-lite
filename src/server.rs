use crate::config::exe_dir;
use crate::dfu::{spawn_firmware_update, spawn_online_firmware_update};
use crate::lab::{
    compute_auto_lab, compute_batch_lab_regions, compute_lab_mask, compute_pixel_roi_lab_stats,
    simulate_lab_blobs, LabBatchRegion, LabStats,
};
use crate::mcp::handle_mcp_jsonrpc;
use crate::state::{format_ts_hms_ms, AppShared, FrameData, LabThreshold, WorkerCommand};
use crate::util::{
    base64_decode, build_device_probe_script, build_fs_delete_script, build_fs_list_script,
    build_fs_read_script, build_fs_write_script, extract_fs_probe_json, matches_pipe_pattern,
};
use crate::vision::{
    compare_before_after_frames, compute_image_metrics, draw_grid_overlay, encode_rgb_to_jpeg,
    stitch_horizontal_burst,
};
use serde::{Deserialize, Serialize};
use serialport::SerialPortType;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

static FS_REQ_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn next_fs_req_id() -> u64 {
    FS_REQ_SEQ.fetch_add(1, Ordering::Relaxed)
}

const OPENMV_VIDS: &[u16] = &[0x1209, 0x37C5, 0x0483];
const DEFAULT_BAUD_RATE: u32 = 921_600;

#[derive(Serialize)]
struct StatusResponse {
    connected: bool,
    port: Option<String>,
    fps: f32,
    width: u32,
    height: u32,
    roi_lab: Option<LabThreshold>,
    dataset_active: bool,
    dataset_count: u64,
    log_cursor: u64,
    logs: Vec<String>,
}

#[derive(Serialize)]
struct OkResponse {
    ok: bool,
}

#[derive(Serialize)]
struct ErrorResponse {
    ok: bool,
    error: String,
}

#[derive(Serialize)]
struct RunAndSnapResponse {
    ok: bool,
    connected: bool,
    fps: f32,
    width: u32,
    height: u32,
    frame_updated: bool,
    grid: bool,
    path: Option<String>,
    log_cursor: u64,
    new_logs: Vec<String>,
    logs: Vec<String>,
}

#[derive(Serialize)]
struct LabQueryResponse {
    ok: bool,
    width: u32,
    height: u32,
    #[serde(flatten)]
    stats: LabStats,
}

#[derive(Serialize)]
struct MaskResponse {
    ok: bool,
    width: u32,
    height: u32,
    threshold: LabThreshold,
    tuple: String,
    hit_pixels: usize,
    total_pixels: usize,
    hit_ratio: f32,
    overlay: bool,
    grid: bool,
    path: String,
}

#[derive(Serialize)]
struct ClearLogsResponse {
    ok: bool,
    log_cursor: u64,
}

#[derive(Serialize)]
struct BurstResponse {
    ok: bool,
    count: usize,
    width: u32,
    height: u32,
    grid: bool,
    path: String,
}

#[derive(Serialize)]
pub struct PortInfoDto {
    pub port: String,
    pub is_openmv: bool,
    pub vid: Option<String>,
    pub pid: Option<String>,
    pub description: String,
}

#[derive(Serialize)]
struct PortsResponse {
    ok: bool,
    ports: Vec<PortInfoDto>,
}

#[derive(Serialize)]
struct ConnectResponse {
    ok: bool,
    connected: bool,
    port: String,
}

#[derive(Serialize)]
struct DatasetResponse {
    ok: bool,
    active: bool,
    dir: Option<String>,
    count: u64,
    interval_ms: u64,
}

/// Spawns the local HTTP + MCP server thread listening on `127.0.0.1:<http_port>`.
pub fn spawn_http_server(shared: AppShared, cmd_tx: Sender<WorkerCommand>, http_port: u16) {
    let bind_addr = format!("127.0.0.1:{http_port}");
    std::thread::Builder::new()
        .name("http-server".to_owned())
        .spawn(move || {
            let server = match Server::http(&bind_addr) {
                Ok(s) => s,
                Err(e) => {
                    if let Ok(mut st) = shared.write() {
                        st.push_system_log(format!(
                            "[警告] 本地 HTTP 服务启动失败 ({bind_addr}): {e}"
                        ));
                    }
                    return;
                }
            };

            if let Ok(mut st) = shared.write() {
                st.push_system_log(format!(
                    "[系统] 本地 HTTP / MCP API 已就绪: http://{bind_addr}"
                ));
            }

                for request in server.incoming_requests() {
                    let shared_cl = Arc::clone(&shared);
                    let cmd_cl = cmd_tx.clone();
                    let addr_cl = bind_addr.clone();
                    // Dispatch each request onto its own short-lived worker thread so long-running
                    // closed-loop calls (`/run_and_snap`, `/burst`, `/test_script`, `/fs`) never block
                    // concurrent `/status`, `/frame.jpg`, or `/logs` queries.
                    if std::thread::Builder::new()
                        .name("http-req".to_owned())
                        .spawn(move || {
                            handle_request(request, &shared_cl, &cmd_cl, &addr_cl);
                        })
                        .is_err()
                    {
                        // Fallback if OS thread limit is reached
                        // (note: `request` was moved into closure only on spawn attempt; safe via above)
                    }
                }
        })
        .expect("failed to spawn http-server thread");
}

fn json_header() -> Header {
    Header::from_bytes(&b"Content-Type"[..], &b"application/json; charset=utf-8"[..]).unwrap()
}

fn jpeg_header() -> Header {
    Header::from_bytes(&b"Content-Type"[..], &b"image/jpeg"[..]).unwrap()
}

fn cors_header() -> Header {
    Header::from_bytes(&b"Access-Control-Allow-Origin"[..], &b"*"[..]).unwrap()
}

fn send_json<T: Serialize>(request: Request, status: u16, payload: &T) {
    let body = serde_json::to_string(payload).unwrap_or_else(|_| "{\"ok\":false}".to_owned());
    let resp = Response::from_string(body)
        .with_status_code(StatusCode(status))
        .with_header(json_header())
        .with_header(cors_header());
    let _ = request.respond(resp);
}

fn send_error(request: Request, status: u16, msg: impl Into<String>) {
    send_json(
        request,
        status,
        &ErrorResponse {
            ok: false,
            error: msg.into(),
        },
    );
}

fn snapshot_target_path(filename: &str) -> PathBuf {
    exe_dir().join(filename)
}

pub fn clean_abs_path(path: PathBuf) -> String {
    let path = path.canonicalize().unwrap_or(path);
    let value = path.to_string_lossy();
    #[cfg(windows)]
    if let Some(rest) = value.strip_prefix(r"\\?\") {
        if let Some(network) = rest.strip_prefix(r"UNC\") {
            return format!(r"\\{network}");
        }
        return rest.to_owned();
    }
    value.into_owned()
}

pub fn frame_to_jpeg(
    frame: &FrameData,
    grid: bool,
    grid_step: Option<u32>,
) -> Result<Vec<u8>, String> {
    if grid {
        let gridded = draw_grid_overlay(&frame.rgb, frame.width, frame.height, grid_step);
        encode_rgb_to_jpeg(&gridded, frame.width, frame.height, 88)
    } else {
        frame.to_jpeg_bytes()
    }
}

pub fn save_frame_snapshot(
    frame: &FrameData,
    grid: bool,
    grid_step: Option<u32>,
) -> Result<String, String> {
    let jpeg = frame_to_jpeg(frame, grid, grid_step)?;
    let target = snapshot_target_path("openmv_latest.jpg");
    std::fs::write(&target, &jpeg).map_err(|e| format!("failed to save snapshot: {e}"))?;
    Ok(clean_abs_path(target))
}

pub fn save_mask_snapshot(jpeg: &[u8]) -> Result<String, String> {
    let target = snapshot_target_path("openmv_mask.jpg");
    std::fs::write(&target, jpeg).map_err(|e| format!("failed to save mask: {e}"))?;
    Ok(clean_abs_path(target))
}

pub fn save_blobs_snapshot(jpeg: &[u8]) -> Result<String, String> {
    let target = snapshot_target_path("openmv_blobs.jpg");
    std::fs::write(&target, jpeg).map_err(|e| format!("failed to save blobs image: {e}"))?;
    Ok(clean_abs_path(target))
}

/// Execute a script, optionally performing a soft reboot (`SYS_RESET`) first so imported
/// onboard modules (like `detect.py`) are cleanly reloaded from Flash.
pub fn exec_script_with_options(
    shared: &AppShared,
    cmd_tx: &Sender<WorkerCommand>,
    script: String,
    soft_reboot: bool,
) -> Result<(), String> {
    if soft_reboot {
        cmd_tx
            .send(WorkerCommand::ResetDevice)
            .map_err(|e| format!("worker channel closed: {e}"))?;
        // Wait briefly for disconnect + auto-reconnect (up to 3.0s)
        std::thread::sleep(Duration::from_millis(450));
        let deadline = Instant::now() + Duration::from_millis(2600);
        while Instant::now() < deadline {
            if shared.read().map(|st| st.connected).unwrap_or(false) {
                std::thread::sleep(Duration::from_millis(120));
                break;
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    }
    cmd_tx
        .send(WorkerCommand::ExecScript { script })
        .map_err(|e| format!("worker channel closed: {e}"))
}

pub fn save_trigger_snapshot(id: u64, jpeg: &[u8]) -> Result<String, String> {
    let target = snapshot_target_path(&format!("openmv_trigger_{id}.jpg"));
    std::fs::write(&target, jpeg).map_err(|e| format!("failed to save trigger frame: {e}"))?;
    Ok(clean_abs_path(target))
}

pub fn save_diff_snapshot(jpeg: &[u8]) -> Result<String, String> {
    let target = snapshot_target_path("openmv_diff.jpg");
    std::fs::write(&target, jpeg).map_err(|e| format!("failed to save diff image: {e}"))?;
    Ok(clean_abs_path(target))
}

pub fn build_device_info_json(
    shared: &AppShared,
    cmd_tx: &Sender<WorkerCommand>,
    probe: bool,
) -> Result<serde_json::Value, String> {
    let (connected, port, proto, fw) = shared
        .read()
        .map(|st| {
            (
                st.connected,
                st.port_name.clone(),
                st.protocol_version.clone(),
                st.firmware_version.clone(),
            )
        })
        .map_err(|_| "state lock poisoned".to_owned())?;

    let is_v5 = fw
        .as_deref()
        .map(|v| v.starts_with('5') || v.starts_with("v5"))
        .unwrap_or_else(|| proto.as_deref() == Some("v2"));
    let recommended_api = if is_v5 {
        "csi (OpenMV v5+)"
    } else {
        "sensor (OpenMV v4.x)"
    };
    let api_hint = if is_v5 {
        "Firmware v5+ detected: prefer `import csi` (or fallback `import sensor`), `csi0 = csi.CSI()`."
    } else {
        "Legacy v4.x protocol: use `import sensor; sensor.reset()`."
    };

    let probe_result = if probe && connected {
        let req_id = next_fs_req_id();
        let script = build_device_probe_script(req_id);
        match run_fs_probe(shared, cmd_tx, script, req_id, 3000) {
            Ok(v) => Some(v),
            Err(e) => Some(serde_json::json!({ "ok": false, "error": e })),
        }
    } else {
        None
    };

    Ok(serde_json::json!({
        "ok": true,
        "connected": connected,
        "port": port,
        "protocol_version": proto,
        "firmware_version": fw,
        "recommended_api": recommended_api,
        "hint": api_hint,
        "probe": probe_result,
    }))
}

#[derive(Clone, Debug, Serialize)]
pub struct TestScriptOutcome {
    pub ok: bool,
    pub passed: bool,
    pub reason: String,
    pub elapsed_ms: u64,
    pub matched_line: Option<String>,
    pub connected: bool,
    pub fps: f32,
    pub width: u32,
    pub height: u32,
    pub frame_updated: bool,
    pub path: Option<String>,
    pub new_logs: Vec<String>,
}

/// Push a Python script to OpenMV and wait with early-exit on `expect` or `fail` pipe patterns.
#[allow(clippy::too_many_arguments)]
pub fn run_test_script_closed_loop(
    shared: &AppShared,
    cmd_tx: &Sender<WorkerCommand>,
    script: String,
    expect_pattern: Option<&str>,
    fail_pattern: Option<&str>,
    timeout_ms: u64,
    capture_frame: bool,
    grid: bool,
    sync_editor: bool,
) -> Result<(TestScriptOutcome, Option<Vec<u8>>), String> {
    let timeout_ms = timeout_ms.clamp(100, 30_000);
    let fail_pat = fail_pattern.unwrap_or("Traceback|Error|SyntaxError|MemoryError");
    let expect_pat = expect_pattern.unwrap_or("").trim();

    if sync_editor {
        if let Ok(mut st) = shared.write() {
            st.editor_code = script.clone();
            st.editor_revision = st.editor_revision.wrapping_add(1);
        }
    }

    let (prev_seq, before_cursor) = shared
        .read()
        .ok()
        .map(|st| {
            (
                st.frame.as_ref().map(|f| f.seq).unwrap_or(0),
                st.total_logs_pushed,
            )
        })
        .unwrap_or((0, 0));

    cmd_tx
        .send(WorkerCommand::ExecScript { script })
        .map_err(|e| format!("worker channel closed: {e}"))?;

    let start = Instant::now();
    let deadline = start + Duration::from_millis(timeout_ms);
    let passed;
    let reason;
    let mut matched_line: Option<String> = None;

    loop {
        std::thread::sleep(Duration::from_millis(35));
        let new_logs = shared
            .read()
            .ok()
            .map(|st| st.logs_since(before_cursor))
            .unwrap_or_default();

        // Check fail pattern first (skip our own `[系统]` lines)
        if !fail_pat.is_empty() {
            if let Some(line) = new_logs
                .iter()
                .find(|l| !l.starts_with("[系统]") && matches_pipe_pattern(l, fail_pat))
            {
                // Give 120ms to collect full traceback lines after the first error line
                std::thread::sleep(Duration::from_millis(120));
                passed = false;
                reason = "fail_pattern_matched".to_owned();
                matched_line = Some(line.clone());
                break;
            }
        }

        if !expect_pat.is_empty() {
            if let Some(line) = new_logs
                .iter()
                .find(|l| !l.starts_with("[系统]") && matches_pipe_pattern(l, expect_pat))
            {
                passed = true;
                reason = "expect_pattern_matched".to_owned();
                matched_line = Some(line.clone());
                break;
            }
        }

        if Instant::now() >= deadline {
            if expect_pat.is_empty() {
                passed = true;
                reason = "completed_without_error".to_owned();
            } else {
                passed = false;
                reason = "expect_timeout".to_owned();
            }
            break;
        }
    }

    let elapsed_ms = start.elapsed().as_millis() as u64;
    let (connected, fps, frame_opt, new_logs) = shared
        .read()
        .map(|st| {
            (
                st.connected,
                (st.fps * 10.0).round() / 10.0,
                st.frame.clone(),
                st.logs_since(before_cursor),
            )
        })
        .map_err(|_| "state lock poisoned".to_owned())?;

    let mut jpeg_opt: Option<Vec<u8>> = None;
    let (width, height, frame_updated, path) = if let Some(ref f) = frame_opt {
        let saved = if capture_frame {
            jpeg_opt = frame_to_jpeg(f, grid, None).ok();
            save_frame_snapshot(f, grid, None).ok()
        } else {
            None
        };
        (f.width, f.height, f.seq != prev_seq, saved)
    } else {
        (0, 0, false, None)
    };

    Ok((
        TestScriptOutcome {
            ok: true,
            passed,
            reason,
            elapsed_ms,
            matched_line,
            connected,
            fps,
            width,
            height,
            frame_updated,
            path,
            new_logs,
        },
        jpeg_opt,
    ))
}

/// Run a short MicroPython filesystem probe script on OpenMV and wait for its tagged JSON response.
pub fn run_fs_probe(
    shared: &AppShared,
    cmd_tx: &Sender<WorkerCommand>,
    probe_script: String,
    req_id: u64,
    timeout_ms: u64,
) -> Result<serde_json::Value, String> {
    let (connected, before_cursor) = shared
        .read()
        .map(|st| (st.connected, st.total_logs_pushed))
        .map_err(|_| "state lock poisoned".to_owned())?;
    if !connected {
        return Err("OpenMV is not connected".to_owned());
    }

    cmd_tx
        .send(WorkerCommand::ExecScript {
            script: probe_script,
        })
        .map_err(|e| format!("worker channel closed: {e}"))?;

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(500, 15_000));
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(40));
        let logs = shared
            .read()
            .ok()
            .map(|st| st.logs_since(before_cursor))
            .unwrap_or_default();
        if let Some(raw_json) = extract_fs_probe_json(&logs, req_id) {
            return serde_json::from_str::<serde_json::Value>(&raw_json)
                .map_err(|e| format!("failed to parse device FS response: {e}"));
        }
    }
    Err("timeout waiting for OpenMV filesystem probe response".to_owned())
}

pub fn save_burst_capture(
    shared: &AppShared,
    count: usize,
    interval_ms: u64,
    grid: bool,
    grid_step: Option<u32>,
) -> Result<(usize, u32, u32, String, Vec<u8>), String> {
    let start = Instant::now();
    let mut captured: Vec<(Arc<FrameData>, u64)> = Vec::with_capacity(count);
    for i in 0..count {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(interval_ms));
        }
        if let Some(f) = shared.read().ok().and_then(|st| st.frame.clone()) {
            captured.push((f, start.elapsed().as_millis() as u64));
        }
    }
    if captured.is_empty() {
        return Err("no frames available for burst".to_owned());
    }
    let refs: Vec<(&FrameData, u64)> = captured.iter().map(|(f, t)| (f.as_ref(), *t)).collect();
    let (bw, bh, rgb) = stitch_horizontal_burst(&refs, grid, grid_step)?;
    let jpeg = encode_rgb_to_jpeg(&rgb, bw, bh, 85)?;
    let target = snapshot_target_path("openmv_burst.jpg");
    std::fs::write(&target, &jpeg).map_err(|e| format!("failed to save burst image: {e}"))?;
    Ok((captured.len(), bw, bh, clean_abs_path(target), jpeg))
}

pub fn create_dataset_session_dir() -> Result<PathBuf, String> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = exe_dir().join("dataset").join(format!("session_{ts}"));
    std::fs::create_dir_all(&dir).map_err(|e| format!("failed to create dataset dir: {e}"))?;
    Ok(dir)
}

fn query_bool(query: &HashMap<String, String>, key: &str) -> bool {
    matches!(
        query.get(key).map(|s| s.as_str()),
        Some("1" | "true" | "yes" | "on")
    )
}

pub fn refresh_cached_serial_ports(shared: &AppShared) -> Vec<PortInfoDto> {
    let mut list = Vec::new();
    let mut cached = Vec::new();
    if let Ok(ports) = serialport::available_ports() {
        for p in ports {
            let (is_openmv, vid, pid, desc, extra) = match p.port_type {
                SerialPortType::UsbPort(info) => {
                    let matched = OPENMV_VIDS.contains(&info.vid);
                    let d = info
                        .product
                        .or(info.manufacturer)
                        .unwrap_or_else(|| "USB Serial".to_owned());
                    let ex = format!("{d} (VID:{:04X} PID:{:04X})", info.vid, info.pid);
                    (
                        matched,
                        Some(format!("{:04X}", info.vid)),
                        Some(format!("{:04X}", info.pid)),
                        d,
                        ex,
                    )
                }
                _ => (false, None, None, "Serial".to_owned(), "Serial".to_owned()),
            };
            let label = if is_openmv {
                format!("★ {} [OpenMV] - {}", p.port_name, extra)
            } else {
                format!("{} - {}", p.port_name, extra)
            };
            cached.push(crate::state::CachedPortInfo {
                port_name: p.port_name.clone(),
                label,
                is_openmv,
                vid: vid.clone(),
                pid: pid.clone(),
                description: desc.clone(),
            });
            list.push(PortInfoDto {
                port: p.port_name,
                is_openmv,
                vid,
                pid,
                description: desc,
            });
        }
    }
    list.sort_by(|a, b| b.is_openmv.cmp(&a.is_openmv).then_with(|| a.port.cmp(&b.port)));
    cached.sort_by(|a, b| {
        b.is_openmv
            .cmp(&a.is_openmv)
            .then_with(|| a.port_name.cmp(&b.port_name))
    });
    if let Ok(mut st) = shared.write() {
        if st.cached_ports.len() != cached.len()
            || st
                .cached_ports
                .iter()
                .zip(cached.iter())
                .any(|(a, b)| a.port_name != b.port_name || a.label != b.label)
        {
            st.cached_ports = cached;
            st.ports_version = st.ports_version.wrapping_add(1);
        }
    }
    list
}

/// Spawns a lightweight background port scanner so Windows SetupAPI port enumeration
/// never blocks the 60fps egui UI thread.
pub fn spawn_port_scanner(shared: AppShared, egui_ctx: eframe::egui::Context) {
    std::thread::Builder::new()
        .name("port-scanner".to_owned())
        .spawn(move || {
            loop {
                let prev_ver = shared.read().map(|st| st.ports_version).unwrap_or(0);
                let _ = refresh_cached_serial_ports(&shared);
                let new_ver = shared.read().map(|st| st.ports_version).unwrap_or(0);
                if new_ver != prev_ver {
                    egui_ctx.request_repaint();
                }
                std::thread::sleep(Duration::from_millis(1800));
            }
        })
        .expect("failed to spawn port-scanner thread");
}

pub fn list_serial_ports_dto() -> Vec<PortInfoDto> {
    let mut list = Vec::new();
    if let Ok(ports) = serialport::available_ports() {
        for p in ports {
            let (is_openmv, vid, pid, desc) = match p.port_type {
                SerialPortType::UsbPort(info) => {
                    let matched = OPENMV_VIDS.contains(&info.vid);
                    let d = info
                        .product
                        .or(info.manufacturer)
                        .unwrap_or_else(|| "USB Serial".to_owned());
                    (
                        matched,
                        Some(format!("{:04X}", info.vid)),
                        Some(format!("{:04X}", info.pid)),
                        d,
                    )
                }
                _ => (false, None, None, "Serial".to_owned()),
            };
            list.push(PortInfoDto {
                port: p.port_name,
                is_openmv,
                vid,
                pid,
                description: desc,
            });
        }
    }
    list.sort_by(|a, b| b.is_openmv.cmp(&a.is_openmv).then_with(|| a.port.cmp(&b.port)));
    list
}

fn parse_query_params(url: &str) -> (&str, HashMap<String, String>) {
    let mut parts = url.splitn(2, '?');
    let path = parts.next().unwrap_or("/");
    let mut map = HashMap::new();
    if let Some(qs) = parts.next() {
        for pair in qs.split('&') {
            if pair.is_empty() {
                continue;
            }
            let mut kv = pair.splitn(2, '=');
            if let Some(k) = kv.next() {
                let v = kv.next().unwrap_or("");
                map.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    (path, map)
}

fn parse_threshold_from_query(
    query: &HashMap<String, String>,
    fallback: Option<LabThreshold>,
) -> Option<LabThreshold> {
    let get = |k: &str| query.get(k).and_then(|v| v.parse::<i32>().ok());
    if let (Some(l_min), Some(l_max), Some(a_min), Some(a_max), Some(b_min), Some(b_max)) = (
        get("l_min"),
        get("l_max"),
        get("a_min"),
        get("a_max"),
        get("b_min"),
        get("b_max"),
    ) {
        return Some(LabThreshold {
            l_min: l_min.clamp(0, 100),
            l_max: l_max.clamp(0, 100),
            a_min: a_min.clamp(-128, 127),
            a_max: a_max.clamp(-128, 127),
            b_min: b_min.clamp(-128, 127),
            b_max: b_max.clamp(-128, 127),
        });
    }
    fallback
}

fn api_manifest_json(bind_addr: &str) -> serde_json::Value {
    serde_json::json!({
        "name": "visionlink",
        "version": env!("CARGO_PKG_VERSION"),
        "base_url": format!("http://{bind_addr}"),
        "mcp_http_endpoint": format!("http://{bind_addr}/mcp"),
        "mcp_stdio_command": if cfg!(windows) { "visionlink.exe --mcp" } else { "visionlink --mcp" },
        "endpoints": [
            { "method": "GET",  "path": "/",               "desc": "Self-describing API manifest (also GET /api)" },
            { "method": "POST", "path": "/mcp",            "desc": "Native MCP JSON-RPC 2.0 endpoint (device-specific tools with inline image/jpeg)" },
            { "method": "GET",  "path": "/ports",          "desc": "List serial ports (OpenMV VIDs prioritized)" },
            { "method": "POST", "path": "/connect",        "query": "port=COM8, baud=921600", "desc": "Connect to OpenMV" },
            { "method": "POST", "path": "/reconnect",      "query": "rerun=0|1", "desc": "Self-heal reconnect OpenMV (optionally auto-rerun last script)" },
            { "method": "POST", "path": "/stream",         "query": "enable=0|1", "desc": "Toggle USB framebuffer preview (enable=0 for logs-only true offline FPS)" },
            { "method": "GET",  "path": "/device",         "query": "probe=0|1", "desc": "Device protocol/firmware version, recommended API (csi vs sensor), optional MicroPython RAM/hardware probe" },
            { "method": "GET",  "path": "/status",         "desc": "Return connected, port, fps, width, height, roi_lab, dataset, log_cursor, logs" },
            { "method": "GET",  "path": "/metrics",        "desc": "Image quality diagnostics: luma, over/underexposed ratio, Laplacian focus sharpness, motion diff, warnings" },
            { "method": "POST", "path": "/diff",           "body": "JSON {action:'anchor'|'compare', label, grid}", "desc": "Anchor baseline frame or compare Before/After side-by-side image + metric deltas" },
            { "method": "GET",  "path": "/diff.jpg",       "query": "grid=0", "desc": "Before/After side-by-side comparison JPEG against anchored frame" },
            { "method": "GET",  "path": "/logs",           "query": "since=<cursor>, tail=N, grep=pat1|pat2, timestamps=1", "desc": "Return incremental/filtered logs with host ms timestamps" },
            { "method": "POST", "path": "/logs/record",    "body": "JSON {action:'start'|'stop', path?}", "desc": "Start/stop recording timestamped logs to disk file" },
            { "method": "POST", "path": "/logs/clear",     "desc": "Clear log ring buffer" },
            { "method": "POST", "path": "/triggers/config","body": "JSON {pattern:'sent=NONE|no parts', clear?:false}", "desc": "Configure log-pattern event-triggered automatic frame capture (12-frame ring)" },
            { "method": "GET",  "path": "/triggers",       "desc": "List captured event-triggered frames (id, ts, matched_line, luma, recent_logs)" },
            { "method": "GET",  "path": "/triggers/image", "query": "id=<N>, grid=0", "desc": "Fetch JPEG of a specific event-triggered frame" },
            { "method": "GET",  "path": "/frame.jpg",      "query": "grid=1, step=40", "desc": "Latest frame JPEG" },
            { "method": "POST", "path": "/snapshot",       "query": "grid=1, step=40", "desc": "Save openmv_latest.jpg and return path + ts/fps/luma/recent_logs context" },
            { "method": "POST", "path": "/burst",          "query": "count=3, interval_ms=300, grid=1", "desc": "Multi-frame horizontal stitch openmv_burst.jpg" },
            { "method": "GET",  "path": "/lab",            "query": "x=..&y=..&w=..&h=.. OR x0..y1, trim=5", "desc": "Compute LAB minmax + 5%-95% robust_tuple + mean/median" },
            { "method": "POST", "path": "/lab/batch",      "body": "{\"regions\":[{\"name\",\"role\",\"x\",\"y\",\"w\",\"h\"}]}", "desc": "Multi-region LAB sampling + background overlap conflict ratio" },
            { "method": "POST", "path": "/lab/auto",       "body": "{\"target\":{x,y,w,h},\"backgrounds\":[...],\"min_recall\":0.85}", "desc": "Auto-shrink optimal LAB threshold maximizing target recall while suppressing backgrounds" },
            { "method": "GET",  "path": "/mask.jpg",       "query": "l_min..b_max, overlay=1, grid=1", "desc": "PC-side zero-rerun LAB mask JPEG (headers: X-Hit-Ratio)" },
            { "method": "POST", "path": "/mask",           "query": "l_min..b_max, overlay=1, grid=1", "desc": "Save openmv_mask.jpg + return hit_ratio & path" },
            { "method": "POST", "path": "/mask/blobs",     "body": "JSON or query l_min..b_max, min_pixels, min_area, overlay, boxes", "desc": "PC-side OpenMV find_blobs() simulator: returns blobs[], noise stats, openmv_blobs.jpg" },
            { "method": "GET",  "path": "/mask/blobs.jpg", "query": "l_min..b_max, min_pixels=20, overlay=1, boxes=1", "desc": "Annotated blob detection JPEG preview" },
            { "method": "POST", "path": "/run",            "query": "soft_reboot=0|1", "body": "UTF-8 Python OR JSON {code|script, soft_reboot?}", "desc": "Stop & execute Python script in RAM (auto-detects JSON or raw Python)" },
            { "method": "POST", "path": "/run_file",       "query": "path=E:\\main.py, soft_reboot=0|1", "body": "optional JSON {path, soft_reboot?}", "desc": "Read a local .py file and run it on OpenMV (avoids shell escaping)" },
            { "method": "POST", "path": "/run_and_snap",   "query": "wait_ms=1000, grid=1", "body": "UTF-8 Python", "desc": "One-shot closed loop: push -> wait -> snap -> new_logs + fps + path" },
            { "method": "POST", "path": "/test_script",    "body": "JSON {script,expect,fail,timeout_ms,capture_frame,grid,sync_editor}", "desc": "Smart early-exit closed-loop script test (stops immediately on match or Traceback)" },
            { "method": "POST", "path": "/deploy",         "query": "reset=1", "body": "UTF-8 Python", "desc": "Permanently flash script to onboard /main.py" },
            { "method": "POST", "path": "/stop",            "desc": "Stop running script" },
            { "method": "POST", "path": "/reset",           "desc": "Send SYS_RESET soft-reboot (auto-reconnects)" },
            { "method": "POST", "path": "/bootloader",      "desc": "Software-jump into DFU bootloader without physical jumper (SYS_BOOT 0x11)" },
            { "method": "POST", "path": "/firmware/update", "body": "JSON {path:'...openmv.dfu', address?:'0x08040000'}", "desc": "One-click jumperless DFU firmware update via dfu-util" },
            { "method": "GET",  "path": "/fs/list",        "query": "dir=/", "desc": "List onboard Flash/SD files & free space" },
            { "method": "GET",  "path": "/fs/read",        "query": "path=/main.py, max_bytes=65536", "desc": "Read onboard file (returns UTF-8 text + base64)" },
            { "method": "POST", "path": "/fs/write",       "query": "path=/thresholds.json", "body": "raw text or JSON {path,content,content_b64}", "desc": "Write file to onboard Flash/SD" },
            { "method": "POST", "path": "/fs/delete",      "query": "path=/old.py", "desc": "Delete file on onboard Flash/SD" },
            { "method": "GET",  "path": "/editor",         "desc": "Read built-in Python editor buffer (human + AI co-editing)" },
            { "method": "POST", "path": "/editor",         "query": "run=0", "body": "raw Python or JSON {code,run}", "desc": "Update built-in Python editor buffer (optionally run immediately)" },
            { "method": "POST", "path": "/dataset/start",  "query": "interval_ms=300", "desc": "Start automatic vision dataset image capture" },
            { "method": "POST", "path": "/dataset/stop",   "desc": "Stop dataset image capture" }
        ]
    })
}

fn handle_request(
    mut request: Request,
    shared: &AppShared,
    cmd_tx: &Sender<WorkerCommand>,
    bind_addr: &str,
) {
    let full_url = request.url().to_owned();
    let (path, query) = parse_query_params(&full_url);

    let board=shared.read().map(|s|s.board).unwrap_or_default();
    if !board.route(path){
        send_error(request,404,"Unavailable on this device page");
        return;
    }
    match (request.method(), path) {
        (&Method::Options, _) => {
            let resp = Response::empty(204)
                .with_header(cors_header())
                .with_header(
                    Header::from_bytes(
                        &b"Access-Control-Allow-Methods"[..],
                        &b"GET, POST, OPTIONS"[..],
                    )
                    .unwrap(),
                )
                .with_header(
                    Header::from_bytes(&b"Access-Control-Allow-Headers"[..], &b"Content-Type"[..])
                        .unwrap(),
                );
            let _ = request.respond(resp);
        }

        (&Method::Get, "/") | (&Method::Get, "/api") => {
            let mut api=api_manifest_json(bind_addr);
            api["device_page"]=serde_json::json!(board.name());
            api["endpoints"].as_array_mut().unwrap().retain(|v|board.route(v["path"].as_str().unwrap_or("")));
            send_json(request, 200, &api);
        }

        // Native Streamable HTTP MCP JSON-RPC 2.0 endpoint
        (&Method::Post, "/mcp") => {
            let mut body = String::new();
            if let Err(e) = request.as_reader().read_to_string(&mut body) {
                send_error(request, 400, format!("failed to read MCP body: {e}"));
                return;
            }
            match handle_mcp_jsonrpc(&body, shared, cmd_tx) {
                Some(resp_val) => send_json(request, 200, &resp_val),
                None => {
                    let resp = Response::empty(204).with_header(cors_header());
                    let _ = request.respond(resp);
                }
            }
        }

        (&Method::Get, "/ports") => {
            send_json(
                request,
                200,
                &PortsResponse {
                    ok: true,
                    ports: list_serial_ports_dto(),
                },
            );
        }

        (&Method::Post, "/connect") => {
            let baud_rate = query
                .get("baud")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(DEFAULT_BAUD_RATE);

            let port_name = if let Some(p) = query.get("port").filter(|s| !s.is_empty()) {
                p.clone()
            } else {
                let ports = list_serial_ports_dto();
                match ports.iter().find(|p| p.is_openmv).or_else(|| ports.first()) {
                    Some(p) => p.port.clone(),
                    None => {
                        send_error(request, 404, "no OpenMV serial port detected");
                        return;
                    }
                }
            };

            if let Err(e) = cmd_tx.send(WorkerCommand::Connect {
                port_name: port_name.clone(),
                baud_rate,
            }) {
                send_error(request, 500, format!("worker channel closed: {e}"));
                return;
            }

            let deadline = Instant::now() + Duration::from_millis(1500);
            let mut is_connected = false;
            while Instant::now() < deadline {
                if let Ok(st) = shared.read() {
                    if st.connected && st.port_name.as_deref() == Some(port_name.as_str()) {
                        is_connected = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }

            send_json(
                request,
                200,
                &ConnectResponse {
                    ok: is_connected,
                    connected: is_connected,
                    port: port_name,
                },
            );
        }

        (&Method::Get, "/frame.jpg") => {
            let frame_opt = shared.read().ok().and_then(|st| st.frame.clone());
            let Some(frame) = frame_opt else {
                send_error(request, 404, "no frame available");
                return;
            };
            let grid = query_bool(&query, "grid");
            let grid_step = query.get("step").and_then(|v| v.parse::<u32>().ok());
            match frame_to_jpeg(&frame, grid, grid_step) {
                Ok(jpeg) => {
                    let resp = Response::from_data(jpeg)
                        .with_status_code(StatusCode(200))
                        .with_header(jpeg_header())
                        .with_header(cors_header());
                    let _ = request.respond(resp);
                }
                Err(e) => send_error(request, 500, e),
            }
        }

        (&Method::Get, "/status") => {
            let status = if let Ok(st) = shared.read() {
                let (width, height) = st
                    .frame
                    .as_ref()
                    .map(|f| (f.width, f.height))
                    .unwrap_or((0, 0));
                StatusResponse {
                    connected: st.connected,
                    port: st.port_name.clone(),
                    fps: (st.fps * 10.0).round() / 10.0,
                    width,
                    height,
                    roi_lab: st.roi_lab,
                    dataset_active: st.dataset_active,
                    dataset_count: st.dataset_count,
                    log_cursor: st.total_logs_pushed,
                    logs: st.recent_logs(50),
                }
            } else {
                send_error(request, 500, "state lock poisoned");
                return;
            };
            send_json(request, 200, &status);
        }

        (&Method::Get, "/logs") => {
            let since = query
                .get("since")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let tail = query.get("tail").and_then(|v| v.parse::<usize>().ok());
            let grep = query.get("grep").map(|s| s.as_str()).unwrap_or("");
            let with_ts = query
                .get("timestamps")
                .map(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
                .unwrap_or(false);

            let Ok(st) = shared.read() else {
                send_error(request, 500, "state lock poisoned");
                return;
            };
            let mut entries = st.log_entries_since(since);
            if !grep.is_empty() {
                entries.retain(|e| matches_pipe_pattern(&e.text, grep));
            }
            if let Some(n) = tail {
                if entries.len() > n {
                    let start = entries.len() - n;
                    entries = entries.split_off(start);
                }
            }
            let logs: Vec<String> = entries
                .iter()
                .map(|e| {
                    if with_ts {
                        format!("[{}] {}", e.ts, e.text)
                    } else {
                        e.text.clone()
                    }
                })
                .collect();
            send_json(
                request,
                200,
                &serde_json::json!({
                    "ok": true,
                    "cursor": st.total_logs_pushed,
                    "recording": st.log_record_path.is_some(),
                    "record_path": st.log_record_path.as_ref().map(|p| clean_abs_path(p.clone())),
                    "logs": logs,
                    "entries": entries,
                }),
            );
        }

        (&Method::Post, "/logs/record") => {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let body_json = serde_json::from_str::<serde_json::Value>(&body).ok();
            let action = body_json
                .as_ref()
                .and_then(|v| v.get("action").and_then(|x| x.as_str()))
                .or_else(|| query.get("action").map(|s| s.as_str()))
                .unwrap_or("start");
            let custom_path = body_json
                .as_ref()
                .and_then(|v| v.get("path").and_then(|x| x.as_str()))
                .map(PathBuf::from)
                .or_else(|| query.get("path").map(PathBuf::from));

            if action == "stop" {
                let (path_str, lines) = match shared.write() {
                    Ok(mut st) => {
                        let p = st.log_record_path.take().map(clean_abs_path);
                        let c = st.log_record_lines;
                        st.push_system_log(format!("[日志录盘] 已停止落盘，共写入 {c} 行"));
                        (p, c)
                    }
                    Err(_) => {
                        send_error(request, 500, "state lock poisoned");
                        return;
                    }
                };
                send_json(
                    request,
                    200,
                    &serde_json::json!({ "ok": true, "recording": false, "path": path_str, "lines": lines }),
                );
            } else {
                let target = custom_path.unwrap_or_else(|| {
                    let dir = exe_dir().join("logs");
                    let _ = std::fs::create_dir_all(&dir);
                    let ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    dir.join(format!("openmv_{ts}.log"))
                });
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let path_str = clean_abs_path(target.clone());
                if let Ok(mut st) = shared.write() {
                    st.log_record_path = Some(target);
                    st.log_record_lines = 0;
                    st.push_system_log(format!("[日志录盘] 开始记录带毫秒时间戳日志 -> {path_str}"));
                }
                send_json(
                    request,
                    200,
                    &serde_json::json!({ "ok": true, "recording": true, "path": path_str }),
                );
            }
        }

        (&Method::Post, "/logs/clear") => {
            let cursor = if let Ok(mut st) = shared.write() {
                st.clear_logs();
                st.total_logs_pushed
            } else {
                send_error(request, 500, "state lock poisoned");
                return;
            };
            send_json(
                request,
                200,
                &ClearLogsResponse {
                    ok: true,
                    log_cursor: cursor,
                },
            );
        }

        (&Method::Post, "/reconnect") => {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let rerun = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("rerun").and_then(|x| x.as_bool()))
                .unwrap_or_else(|| query_bool(&query, "rerun"));
            if let Err(e) = cmd_tx.send(WorkerCommand::Reconnect { rerun_last: rerun }) {
                send_error(request, 500, format!("worker channel closed: {e}"));
                return;
            }
            let deadline = Instant::now() + Duration::from_millis(2000);
            let mut is_connected = false;
            let mut port = None;
            while Instant::now() < deadline {
                if let Ok(st) = shared.read() {
                    if st.connected {
                        is_connected = true;
                        port = st.port_name.clone();
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            send_json(
                request,
                200,
                &serde_json::json!({ "ok": is_connected, "connected": is_connected, "port": port, "rerun": rerun }),
            );
        }

        (&Method::Post, "/stream") => {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let enable = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("enable").and_then(|x| x.as_bool()))
                .or_else(|| {
                    query
                        .get("enable")
                        .map(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
                })
                .unwrap_or(true);
            if let Err(e) = cmd_tx.send(WorkerCommand::SetFbEnabled(enable)) {
                send_error(request, 500, format!("worker channel closed: {e}"));
                return;
            }
            send_json(request, 200, &serde_json::json!({ "ok": true, "fb_enabled": enable }));
        }

        (&Method::Post, "/triggers/config") => {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let body_json = serde_json::from_str::<serde_json::Value>(&body).ok();
            let pattern = body_json
                .as_ref()
                .and_then(|v| v.get("pattern").and_then(|x| x.as_str()))
                .map(|s| s.trim().to_owned())
                .or_else(|| query.get("pattern").map(|s| s.trim().to_owned()));
            let clear = body_json
                .as_ref()
                .and_then(|v| v.get("clear").and_then(|x| x.as_bool()))
                .unwrap_or_else(|| query_bool(&query, "clear"));

            let active_pat = match shared.write() {
                Ok(mut st) => {
                    if clear {
                        st.triggered_frames.clear();
                    }
                    if let Some(p) = pattern {
                        st.trigger_pattern = if p.is_empty() { None } else { Some(p) };
                    }
                    st.trigger_pattern.clone()
                }
                Err(_) => {
                    send_error(request, 500, "state lock poisoned");
                    return;
                }
            };
            send_json(
                request,
                200,
                &serde_json::json!({ "ok": true, "pattern": active_pat, "cleared": clear }),
            );
        }

        (&Method::Get, "/triggers") => {
            let Ok(st) = shared.read() else {
                send_error(request, 500, "state lock poisoned");
                return;
            };
            let items: Vec<serde_json::Value> = st
                .triggered_frames
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "id": t.id,
                        "ts_ms": t.ts_ms,
                        "ts": t.ts,
                        "matched_line": t.matched_line,
                        "width": t.frame.width,
                        "height": t.frame.height,
                        "luma": t.frame.mean_luma(),
                        "recent_logs": t.recent_logs,
                        "image_url": format!("/triggers/image?id={}", t.id),
                    })
                })
                .collect();
            send_json(
                request,
                200,
                &serde_json::json!({
                    "ok": true,
                    "pattern": st.trigger_pattern,
                    "count": items.len(),
                    "triggers": items,
                }),
            );
        }

        (&Method::Get, "/triggers/image") => {
            let id_opt = query.get("id").and_then(|s| s.parse::<u64>().ok());
            let grid = query_bool(&query, "grid");
            let cap_opt = shared.read().ok().and_then(|st| {
                if let Some(id) = id_opt {
                    st.triggered_frames.iter().find(|t| t.id == id).cloned()
                } else {
                    st.triggered_frames.back().cloned()
                }
            });
            let Some(cap) = cap_opt else {
                send_error(request, 404, "no matching triggered frame");
                return;
            };
            match frame_to_jpeg(&cap.frame, grid, None) {
                Ok(jpeg) => {
                    let resp = Response::from_data(jpeg)
                        .with_status_code(StatusCode(200))
                        .with_header(jpeg_header())
                        .with_header(cors_header());
                    let _ = request.respond(resp);
                }
                Err(e) => send_error(request, 500, e),
            }
        }

        (&Method::Post, "/run") => {
            let mut body = String::new();
            if let Err(e) = request.as_reader().read_to_string(&mut body) {
                send_error(request, 400, format!("failed to read request body: {e}"));
                return;
            }
            // Auto-detect JSON `{code|script, soft_reboot?}` vs raw Python source
            let (script, soft_reboot) = if body.trim_start().starts_with('{') {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                    if let Some(s) = v
                        .get("code")
                        .or_else(|| v.get("script"))
                        .and_then(|x| x.as_str())
                    {
                        let sr = v
                            .get("soft_reboot")
                            .and_then(|x| x.as_bool())
                            .unwrap_or_else(|| query_bool(&query, "soft_reboot"));
                        (s.to_owned(), sr)
                    } else {
                        (body, query_bool(&query, "soft_reboot"))
                    }
                } else {
                    (body, query_bool(&query, "soft_reboot"))
                }
            } else {
                (body, query_bool(&query, "soft_reboot"))
            };

            if let Err(e) = exec_script_with_options(shared, cmd_tx, script, soft_reboot) {
                send_error(request, 500, e);
                return;
            }
            send_json(
                request,
                200,
                &serde_json::json!({ "ok": true, "soft_reboot": soft_reboot }),
            );
        }

        (&Method::Post, "/run_file") => {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let body_json = serde_json::from_str::<serde_json::Value>(&body).ok();
            let path_str = body_json
                .as_ref()
                .and_then(|v| v.get("path").and_then(|x| x.as_str()))
                .map(|s| s.to_owned())
                .or_else(|| query.get("path").cloned());
            let soft_reboot = body_json
                .as_ref()
                .and_then(|v| v.get("soft_reboot").and_then(|x| x.as_bool()))
                .unwrap_or_else(|| query_bool(&query, "soft_reboot"));

            let Some(path_str) = path_str.filter(|s| !s.is_empty()) else {
                send_error(request, 400, "missing `path` parameter (e.g. E:\\main.py)");
                return;
            };
            let script = match std::fs::read_to_string(&path_str) {
                Ok(s) => s,
                Err(e) => {
                    send_error(request, 400, format!("failed to read `{path_str}`: {e}"));
                    return;
                }
            };
            let bytes = script.len();
            if let Err(e) = exec_script_with_options(shared, cmd_tx, script, soft_reboot) {
                send_error(request, 500, e);
                return;
            }
            send_json(
                request,
                200,
                &serde_json::json!({ "ok": true, "path": path_str, "bytes": bytes, "soft_reboot": soft_reboot }),
            );
        }

        (&Method::Post, "/deploy") => {
            let mut script = String::new();
            if let Err(e) = request.as_reader().read_to_string(&mut script) {
                send_error(request, 400, format!("failed to read request body: {e}"));
                return;
            }
            let reset = query
                .get("reset")
                .map(|v| matches!(v.as_str(), "1" | "true" | "yes" | "on"))
                .unwrap_or(true);
            if let Err(e) = cmd_tx.send(WorkerCommand::DeployScript { script, reset }) {
                send_error(request, 500, format!("worker channel closed: {e}"));
                return;
            }
            send_json(request, 200, &OkResponse { ok: true });
        }

        (&Method::Post, "/stop") => {
            if let Err(e) = cmd_tx.send(WorkerCommand::StopScript) {
                send_error(request, 500, format!("worker channel closed: {e}"));
                return;
            }
            send_json(request, 200, &OkResponse { ok: true });
        }

        (&Method::Post, "/reset") => {
            if let Err(e) = cmd_tx.send(WorkerCommand::ResetDevice) {
                send_error(request, 500, format!("worker channel closed: {e}"));
                return;
            }
            send_json(request, 200, &OkResponse { ok: true });
        }

        (&Method::Post, "/bootloader") => {
            if let Err(e) = cmd_tx.send(WorkerCommand::EnterBootloader) {
                send_error(request, 500, format!("worker channel closed: {e}"));
                return;
            }
            send_json(request, 200, &OkResponse { ok: true });
        }

        (&Method::Post, "/firmware/update") => {
            let mut body = String::new();
            if let Err(e) = request.as_reader().read_to_string(&mut body) {
                send_error(request, 400, format!("failed to read body: {e}"));
                return;
            }
            let body_json = serde_json::from_str::<serde_json::Value>(&body).ok();
            let online = body_json
                .as_ref()
                .and_then(|v| v.get("online").and_then(|x| x.as_bool()))
                .unwrap_or_else(|| query_bool(&query, "online"));

            if online {
                let board = body_json
                    .as_ref()
                    .and_then(|v| v.get("board").and_then(|x| x.as_str()))
                    .or_else(|| query.get("board").map(|s| s.as_str()))
                    .unwrap_or("OPENMV4P")
                    .to_owned();
                let channel = body_json
                    .as_ref()
                    .and_then(|v| v.get("channel").and_then(|x| x.as_str()))
                    .or_else(|| query.get("channel").map(|s| s.as_str()))
                    .unwrap_or("stable")
                    .to_owned();
                match spawn_online_firmware_update(
                    board.clone(),
                    channel.clone(),
                    shared.clone(),
                    cmd_tx.clone(),
                    None,
                ) {
                    Ok(()) => send_json(
                        request,
                        200,
                        &serde_json::json!({
                            "ok": true,
                            "online": true,
                            "board": board,
                            "channel": channel,
                            "message": "online firmware update started in background; monitor /logs for progress",
                        }),
                    ),
                    Err(e) => send_error(request, 400, e),
                }
                return;
            }

            let fw_path = body_json
                .as_ref()
                .and_then(|v| v.get("path").and_then(|x| x.as_str()))
                .map(PathBuf::from)
                .or_else(|| query.get("path").map(PathBuf::from));
            let addr = body_json
                .as_ref()
                .and_then(|v| v.get("address").and_then(|x| x.as_str()))
                .map(|s| s.to_owned())
                .or_else(|| query.get("address").cloned());

            let Some(fw_path) = fw_path else {
                send_error(
                    request,
                    400,
                    "provide `path` (.dfu/.bin) or set `online: true` with optional `board` (default OPENMV4P)",
                );
                return;
            };
            match spawn_firmware_update(fw_path, addr, shared.clone(), cmd_tx.clone(), None) {
                Ok(()) => send_json(
                    request,
                    200,
                    &serde_json::json!({
                        "ok": true,
                        "message": "firmware update started in background (auto-downloads dfu-util if missing); monitor /logs",
                    }),
                ),
                Err(e) => send_error(request, 400, e),
            }
        }

        (&Method::Post, "/snapshot") => {
            let (frame_opt, fps, recent_logs) = match shared.read() {
                Ok(st) => {
                    let logs: Vec<String> = st
                        .log_entries
                        .iter()
                        .rev()
                        .take(5)
                        .rev()
                        .map(|e| format!("[{}] {}", e.ts, e.text))
                        .collect();
                    (st.frame.clone(), (st.fps * 10.0).round() / 10.0, logs)
                }
                Err(_) => {
                    send_error(request, 500, "state lock poisoned");
                    return;
                }
            };
            let Some(frame) = frame_opt else {
                send_error(request, 404, "no frame available");
                return;
            };
            let grid = query_bool(&query, "grid");
            let grid_step = query.get("step").and_then(|v| v.parse::<u32>().ok());
            match save_frame_snapshot(&frame, grid, grid_step) {
                Ok(abs_path) => send_json(
                    request,
                    200,
                    &serde_json::json!({
                        "ok": true,
                        "path": abs_path,
                        "width": frame.width,
                        "height": frame.height,
                        "grid": grid,
                        "ts_ms": frame.ts_ms,
                        "ts": format_ts_hms_ms(frame.ts_ms),
                        "fps": fps,
                        "luma": frame.mean_luma(),
                        "recent_logs": recent_logs,
                    }),
                ),
                Err(e) => send_error(request, 500, e),
            }
        }

        (&Method::Post, "/burst") => {
            let count = query
                .get("count")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(3)
                .clamp(2, 6);
            let interval_ms = query
                .get("interval_ms")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(300)
                .clamp(50, 5000);
            let grid = query_bool(&query, "grid");
            let grid_step = query.get("step").and_then(|v| v.parse::<u32>().ok());

            match save_burst_capture(shared, count, interval_ms, grid, grid_step) {
                Ok((captured, bw, bh, path, _)) => send_json(
                    request,
                    200,
                    &BurstResponse {
                        ok: true,
                        count: captured,
                        width: bw,
                        height: bh,
                        grid,
                        path,
                    },
                ),
                Err(e) => send_error(request, 404, e),
            }
        }

        (&Method::Post, "/run_and_snap") => {
            let mut script = String::new();
            if let Err(e) = request.as_reader().read_to_string(&mut script) {
                send_error(request, 400, format!("failed to read request body: {e}"));
                return;
            }

            let wait_ms = query
                .get("wait_ms")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(1000)
                .clamp(100, 15_000);
            let grid = query_bool(&query, "grid");
            let grid_step = query.get("step").and_then(|v| v.parse::<u32>().ok());

            let (prev_seq, before_cursor) = shared
                .read()
                .ok()
                .map(|st| {
                    (
                        st.frame.as_ref().map(|f| f.seq).unwrap_or(0),
                        st.total_logs_pushed,
                    )
                })
                .unwrap_or((0, 0));

            if let Err(e) = cmd_tx.send(WorkerCommand::ExecScript { script }) {
                send_error(request, 500, format!("worker channel closed: {e}"));
                return;
            }

            std::thread::sleep(Duration::from_millis(wait_ms));

            let (connected, fps, frame_opt, log_cursor, new_logs, logs) = match shared.read() {
                Ok(st) => (
                    st.connected,
                    (st.fps * 10.0).round() / 10.0,
                    st.frame.clone(),
                    st.total_logs_pushed,
                    st.logs_since(before_cursor),
                    st.recent_logs(50),
                ),
                Err(_) => {
                    send_error(request, 500, "state lock poisoned");
                    return;
                }
            };

            let (width, height, frame_updated, path) = if let Some(ref f) = frame_opt {
                let saved = save_frame_snapshot(f, grid, grid_step).ok();
                (f.width, f.height, f.seq != prev_seq, saved)
            } else {
                (0, 0, false, None)
            };

            send_json(
                request,
                200,
                &RunAndSnapResponse {
                    ok: true,
                    connected,
                    fps,
                    width,
                    height,
                    frame_updated,
                    grid,
                    path,
                    log_cursor,
                    new_logs,
                    logs,
                },
            );
        }

        (&Method::Get, "/lab") => {
            let frame_opt = shared.read().ok().and_then(|st| st.frame.clone());
            let Some(frame) = frame_opt else {
                send_error(request, 404, "no frame available");
                return;
            };
            if frame.width == 0 || frame.height == 0 {
                send_error(request, 404, "empty frame");
                return;
            }

            let parse_u32 = |key: &str| -> Option<u32> {
                query.get(key).and_then(|v| v.parse::<u32>().ok())
            };

            let (x0, y0, x1, y1) = if let (Some(x), Some(y), Some(w), Some(h)) =
                (parse_u32("x"), parse_u32("y"), parse_u32("w"), parse_u32("h"))
            {
                (
                    x,
                    y,
                    x.saturating_add(w.saturating_sub(1)),
                    y.saturating_add(h.saturating_sub(1)),
                )
            } else {
                (
                    parse_u32("x0").unwrap_or(0),
                    parse_u32("y0").unwrap_or(0),
                    parse_u32("x1").unwrap_or(frame.width - 1),
                    parse_u32("y1").unwrap_or(frame.height - 1),
                )
            };

            let trim_pct = query
                .get("trim")
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);

            let Some(stats) = compute_pixel_roi_lab_stats(
                &frame.rgb,
                frame.width,
                frame.height,
                x0,
                y0,
                x1,
                y1,
                trim_pct,
            ) else {
                send_error(request, 400, "invalid ROI or frame buffer");
                return;
            };

            send_json(
                request,
                200,
                &LabQueryResponse {
                    ok: true,
                    width: frame.width,
                    height: frame.height,
                    stats,
                },
            );
        }

        // PC-side zero-rerun LAB mask preview (JPEG binary or JSON+saved file)
        (&Method::Get, "/mask.jpg") | (&Method::Post, "/mask") => {
            let (frame_opt, ui_lab) = match shared.read() {
                Ok(st) => (st.frame.clone(), st.roi_lab),
                Err(_) => {
                    send_error(request, 500, "state lock poisoned");
                    return;
                }
            };
            let Some(frame) = frame_opt else {
                send_error(request, 404, "no frame available");
                return;
            };
            let Some(thr) = parse_threshold_from_query(&query, ui_lab) else {
                send_error(
                    request,
                    400,
                    "provide l_min,l_max,a_min,a_max,b_min,b_max query params (or drag an ROI in UI)",
                );
                return;
            };

            let overlay = query_bool(&query, "overlay");
            let grid = query_bool(&query, "grid");
            let grid_step = query.get("step").and_then(|v| v.parse::<u32>().ok());
            let (mut mask_rgb, hit_pixels, hit_ratio) =
                compute_lab_mask(&frame.rgb, frame.width, frame.height, thr, overlay);
            if grid {
                mask_rgb = draw_grid_overlay(&mask_rgb, frame.width, frame.height, grid_step);
            }
            let jpeg = match encode_rgb_to_jpeg(&mask_rgb, frame.width, frame.height, 85) {
                Ok(b) => b,
                Err(e) => {
                    send_error(request, 500, e);
                    return;
                }
            };

            if *request.method() == Method::Get {
                let ratio_hdr = Header::from_bytes(
                    &b"X-Hit-Ratio"[..],
                    format!("{:.4}", hit_ratio).as_bytes(),
                )
                .unwrap();
                let pixels_hdr = Header::from_bytes(
                    &b"X-Hit-Pixels"[..],
                    hit_pixels.to_string().as_bytes(),
                )
                .unwrap();
                let resp = Response::from_data(jpeg)
                    .with_status_code(StatusCode(200))
                    .with_header(jpeg_header())
                    .with_header(cors_header())
                    .with_header(ratio_hdr)
                    .with_header(pixels_hdr);
                let _ = request.respond(resp);
            } else {
                let path = match save_mask_snapshot(&jpeg) {
                    Ok(p) => p,
                    Err(e) => {
                        send_error(request, 500, e);
                        return;
                    }
                };
                send_json(
                    request,
                    200,
                    &MaskResponse {
                        ok: true,
                        width: frame.width,
                        height: frame.height,
                        tuple: thr.to_openmv_tuple(),
                        threshold: thr,
                        hit_pixels,
                        total_pixels: frame.width as usize * frame.height as usize,
                        hit_ratio: (hit_ratio * 10000.0).round() / 10000.0,
                        overlay,
                        grid,
                        path,
                    },
                );
            }
        }

        // Vision dataset automatic capture control
        (&Method::Post, "/dataset/start") => {
            let interval_ms = query
                .get("interval_ms")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(300)
                .clamp(50, 10_000);
            let dir = match create_dataset_session_dir() {
                Ok(d) => d,
                Err(e) => {
                    send_error(request, 500, e);
                    return;
                }
            };
            let dir_str = clean_abs_path(dir.clone());
            if let Ok(mut st) = shared.write() {
                st.dataset_active = true;
                st.dataset_dir = Some(dir);
                st.dataset_count = 0;
                st.dataset_interval_ms = interval_ms;
                st.push_system_log(format!(
                    "[数据集] 开始自动采集 (每 {interval_ms}ms) -> {dir_str}"
                ));
            }
            send_json(
                request,
                200,
                &DatasetResponse {
                    ok: true,
                    active: true,
                    dir: Some(dir_str),
                    count: 0,
                    interval_ms,
                },
            );
        }

        (&Method::Post, "/dataset/stop") => {
            let (dir_str, count, interval_ms) = match shared.write() {
                Ok(mut st) => {
                    st.dataset_active = false;
                    let d = st.dataset_dir.clone().map(clean_abs_path);
                    let c = st.dataset_count;
                    let iv = st.dataset_interval_ms;
                    st.push_system_log(format!("[数据集] 已停止采集，共保存 {c} 张样本"));
                    (d, c, iv)
                }
                Err(_) => {
                    send_error(request, 500, "state lock poisoned");
                    return;
                }
            };
            send_json(
                request,
                200,
                &DatasetResponse {
                    ok: true,
                    active: false,
                    dir: dir_str,
                    count,
                    interval_ms,
                },
            );
        }

        // Image quality & exposure/focus diagnostics
        (&Method::Get, "/metrics") => {
            let (frame_opt, prev_opt) = match shared.read() {
                Ok(st) => (st.frame.clone(), st.prev_frame.clone()),
                Err(_) => {
                    send_error(request, 500, "state lock poisoned");
                    return;
                }
            };
            let Some(frame) = frame_opt else {
                send_error(request, 404, "no frame available");
                return;
            };
            let metrics = compute_image_metrics(&frame, prev_opt.as_deref());
            send_json(
                request,
                200,
                &serde_json::json!({
                    "ok": true,
                    "metrics": metrics,
                }),
            );
        }

        // Multi-region LAB sampling + background overlap conflict analysis
        (&Method::Post, "/lab/batch") => {
            let mut body = String::new();
            if let Err(e) = request.as_reader().read_to_string(&mut body) {
                send_error(request, 400, format!("failed to read body: {e}"));
                return;
            }
            #[derive(Deserialize)]
            struct BatchReq {
                regions: Vec<LabBatchRegion>,
            }
            let parsed: BatchReq = match serde_json::from_str(&body) {
                Ok(v) => v,
                Err(e) => {
                    send_error(request, 400, format!("invalid JSON body: {e}"));
                    return;
                }
            };
            let Some(frame) = shared.read().ok().and_then(|st| st.frame.clone()) else {
                send_error(request, 404, "no frame available");
                return;
            };
            let results = compute_batch_lab_regions(&frame.rgb, frame.width, frame.height, &parsed.regions);
            send_json(
                request,
                200,
                &serde_json::json!({
                    "ok": true,
                    "width": frame.width,
                    "height": frame.height,
                    "results": results,
                }),
            );
        }

        // PC-side OpenMV find_blobs() simulator (JSON + saved annotated JPEG, or raw JPEG)
        (&Method::Post, "/mask/blobs") | (&Method::Get, "/mask/blobs.jpg") => {
            let mut body = String::new();
            if *request.method() == Method::Post {
                let _ = request.as_reader().read_to_string(&mut body);
            }
            let body_json = serde_json::from_str::<serde_json::Value>(&body).ok();

            let (frame_opt, ui_lab) = match shared.read() {
                Ok(st) => (st.frame.clone(), st.roi_lab),
                Err(_) => {
                    send_error(request, 500, "state lock poisoned");
                    return;
                }
            };
            let Some(frame) = frame_opt else {
                send_error(request, 404, "no frame available");
                return;
            };

            let thr_from_body = body_json.as_ref().and_then(|v| {
                let gi = |k: &str| v.get(k).and_then(|x| x.as_i64()).map(|n| n as i32);
                Some(LabThreshold {
                    l_min: gi("l_min")?.clamp(0, 100),
                    l_max: gi("l_max")?.clamp(0, 100),
                    a_min: gi("a_min")?.clamp(-128, 127),
                    a_max: gi("a_max")?.clamp(-128, 127),
                    b_min: gi("b_min")?.clamp(-128, 127),
                    b_max: gi("b_max")?.clamp(-128, 127),
                })
            });
            let Some(thr) = thr_from_body.or_else(|| parse_threshold_from_query(&query, ui_lab)) else {
                send_error(
                    request,
                    400,
                    "provide l_min..b_max in JSON body or query params (or drag an ROI in UI)",
                );
                return;
            };

            let min_pixels = body_json
                .as_ref()
                .and_then(|v| v.get("min_pixels").and_then(|x| x.as_u64()))
                .or_else(|| query.get("min_pixels").and_then(|s| s.parse().ok()))
                .unwrap_or(20) as usize;
            let min_area = body_json
                .as_ref()
                .and_then(|v| v.get("min_area").and_then(|x| x.as_u64()))
                .or_else(|| query.get("min_area").and_then(|s| s.parse().ok()))
                .unwrap_or(20) as u32;
            let max_blobs = body_json
                .as_ref()
                .and_then(|v| v.get("max_blobs").and_then(|x| x.as_u64()))
                .or_else(|| query.get("max_blobs").and_then(|s| s.parse().ok()))
                .unwrap_or(16)
                .clamp(1, 100) as usize;
            let overlay = body_json
                .as_ref()
                .and_then(|v| v.get("overlay").and_then(|x| x.as_bool()))
                .unwrap_or_else(|| query.get("overlay").map(|v| matches!(v.as_str(), "1" | "true" | "yes")).unwrap_or(true));
            let boxes = body_json
                .as_ref()
                .and_then(|v| v.get("boxes").and_then(|x| x.as_bool()))
                .unwrap_or_else(|| query.get("boxes").map(|v| matches!(v.as_str(), "1" | "true" | "yes")).unwrap_or(true));
            let grid = body_json
                .as_ref()
                .and_then(|v| v.get("grid").and_then(|x| x.as_bool()))
                .unwrap_or_else(|| query_bool(&query, "grid"));

            let (summary, mut vis_rgb) = simulate_lab_blobs(
                &frame.rgb,
                frame.width,
                frame.height,
                thr,
                min_pixels,
                min_area,
                max_blobs,
                overlay,
                boxes,
            );
            if grid {
                vis_rgb = draw_grid_overlay(&vis_rgb, frame.width, frame.height, None);
            }
            let jpeg = match encode_rgb_to_jpeg(&vis_rgb, frame.width, frame.height, 86) {
                Ok(b) => b,
                Err(e) => {
                    send_error(request, 500, e);
                    return;
                }
            };

            if *request.method() == Method::Get {
                let blob_hdr = Header::from_bytes(
                    &b"X-Blob-Count"[..],
                    summary.blob_count.to_string().as_bytes(),
                )
                .unwrap();
                let ratio_hdr = Header::from_bytes(
                    &b"X-Hit-Ratio"[..],
                    format!("{:.4}", summary.hit_ratio).as_bytes(),
                )
                .unwrap();
                let resp = Response::from_data(jpeg)
                    .with_status_code(StatusCode(200))
                    .with_header(jpeg_header())
                    .with_header(cors_header())
                    .with_header(blob_hdr)
                    .with_header(ratio_hdr);
                let _ = request.respond(resp);
            } else {
                let path = match save_blobs_snapshot(&jpeg) {
                    Ok(p) => p,
                    Err(e) => {
                        send_error(request, 500, e);
                        return;
                    }
                };
                send_json(
                    request,
                    200,
                    &serde_json::json!({
                        "ok": true,
                        "path": path,
                        "summary": summary,
                    }),
                );
            }
        }

        // Smart early-exit closed-loop script testing
        (&Method::Post, "/test_script") => {
            let mut body = String::new();
            if let Err(e) = request.as_reader().read_to_string(&mut body) {
                send_error(request, 400, format!("failed to read body: {e}"));
                return;
            }
            let (script, expect_pat, fail_pat, timeout_ms, capture_frame, grid, sync_editor) =
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                    let s = v.get("script").and_then(|x| x.as_str()).unwrap_or("").to_owned();
                    let exp = v.get("expect").and_then(|x| x.as_str()).map(|x| x.to_owned());
                    let fail = v.get("fail").and_then(|x| x.as_str()).map(|x| x.to_owned());
                    let tms = v.get("timeout_ms").and_then(|x| x.as_u64()).unwrap_or(3000);
                    let cap = v.get("capture_frame").and_then(|x| x.as_bool()).unwrap_or(true);
                    let g = v.get("grid").and_then(|x| x.as_bool()).unwrap_or(true);
                    let se = v.get("sync_editor").and_then(|x| x.as_bool()).unwrap_or(false);
                    (s, exp, fail, tms, cap, g, se)
                } else {
                    let exp = query.get("expect").cloned();
                    let fail = query.get("fail").cloned();
                    let tms = query
                        .get("timeout_ms")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(3000);
                    let cap = query
                        .get("capture_frame")
                        .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
                        .unwrap_or(true);
                    let g = query_bool(&query, "grid");
                    let se = query_bool(&query, "sync_editor");
                    (body, exp, fail, tms, cap, g, se)
                };

            if script.trim().is_empty() {
                send_error(request, 400, "empty script");
                return;
            }
            match run_test_script_closed_loop(
                shared,
                cmd_tx,
                script,
                expect_pat.as_deref(),
                fail_pat.as_deref(),
                timeout_ms,
                capture_frame,
                grid,
                sync_editor,
            ) {
                Ok((outcome, _)) => send_json(request, 200, &outcome),
                Err(e) => send_error(request, 500, e),
            }
        }

        // Onboard Flash/SD filesystem operations via MicroPython probes
        (&Method::Get, "/fs/list") => {
            let dir = query.get("dir").map(|s| s.as_str()).unwrap_or("/");
            let req_id = next_fs_req_id();
            let probe = build_fs_list_script(dir, req_id);
            match run_fs_probe(shared, cmd_tx, probe, req_id, 3000) {
                Ok(val) => send_json(request, 200, &val),
                Err(e) => send_error(request, 500, e),
            }
        }

        (&Method::Get, "/fs/read") => {
            let Some(path) = query.get("path").filter(|s| !s.is_empty()) else {
                send_error(request, 400, "missing query param: path");
                return;
            };
            let max_bytes = query
                .get("max_bytes")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(65_536)
                .clamp(1, 262_144);
            let req_id = next_fs_req_id();
            let probe = build_fs_read_script(path, max_bytes, req_id);
            match run_fs_probe(shared, cmd_tx, probe, req_id, 4000) {
                Ok(mut val) => {
                    if let Some(b64) = val.get("content_b64").and_then(|v| v.as_str()) {
                        if let Ok(bytes) = base64_decode(b64) {
                            if let Ok(text) = String::from_utf8(bytes) {
                                if let Some(obj) = val.as_object_mut() {
                                    obj.insert("content".to_owned(), serde_json::Value::String(text));
                                }
                            }
                        }
                    }
                    send_json(request, 200, &val);
                }
                Err(e) => send_error(request, 500, e),
            }
        }

        (&Method::Post, "/fs/write") => {
            let mut body = String::new();
            if let Err(e) = request.as_reader().read_to_string(&mut body) {
                send_error(request, 400, format!("failed to read body: {e}"));
                return;
            }
            let (path, data_res) = if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                if v.is_object() && (v.get("content").is_some() || v.get("content_b64").is_some()) {
                    let p = v
                        .get("path")
                        .and_then(|x| x.as_str())
                        .map(|s| s.to_owned())
                        .or_else(|| query.get("path").cloned());
                    let bytes = if let Some(b64) = v.get("content_b64").and_then(|x| x.as_str()) {
                        base64_decode(b64)
                    } else {
                        Ok(v.get("content")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .as_bytes()
                            .to_vec())
                    };
                    (p, bytes)
                } else {
                    (query.get("path").cloned(), Ok(body.into_bytes()))
                }
            } else {
                (query.get("path").cloned(), Ok(body.into_bytes()))
            };

            let Some(path) = path.filter(|s| !s.is_empty()) else {
                send_error(request, 400, "missing target path (query ?path=... or JSON field `path`)");
                return;
            };
            let data = match data_res {
                Ok(d) => d,
                Err(e) => {
                    send_error(request, 400, format!("invalid content_b64: {e}"));
                    return;
                }
            };
            let req_id = next_fs_req_id();
            let probe = build_fs_write_script(&path, &data, req_id);
            match run_fs_probe(shared, cmd_tx, probe, req_id, 5000) {
                Ok(val) => send_json(request, 200, &val),
                Err(e) => send_error(request, 500, e),
            }
        }

        (&Method::Post, "/fs/delete") => {
            let mut body = String::new();
            let _ = request.as_reader().read_to_string(&mut body);
            let path = query.get("path").cloned().or_else(|| {
                serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|v| v.get("path").and_then(|x| x.as_str()).map(|s| s.to_owned()))
            });
            let Some(path) = path.filter(|s| !s.is_empty()) else {
                send_error(request, 400, "missing target path");
                return;
            };
            let req_id = next_fs_req_id();
            let probe = build_fs_delete_script(&path, req_id);
            match run_fs_probe(shared, cmd_tx, probe, req_id, 3000) {
                Ok(val) => send_json(request, 200, &val),
                Err(e) => send_error(request, 500, e),
            }
        }

        // Device hardware/firmware introspection
        (&Method::Get, "/device") => {
            let probe = query_bool(&query, "probe");
            match build_device_info_json(shared, cmd_tx, probe) {
                Ok(val) => send_json(request, 200, &val),
                Err(e) => send_error(request, 500, e),
            }
        }

        // Background-suppressed automatic optimal LAB threshold finder
        (&Method::Post, "/lab/auto") => {
            let mut body = String::new();
            if let Err(e) = request.as_reader().read_to_string(&mut body) {
                send_error(request, 400, format!("failed to read body: {e}"));
                return;
            }
            #[derive(Deserialize)]
            struct AutoLabReq {
                target: LabBatchRegion,
                #[serde(default)]
                backgrounds: Vec<LabBatchRegion>,
                min_recall: Option<f32>,
            }
            let parsed: AutoLabReq = match serde_json::from_str(&body) {
                Ok(v) => v,
                Err(e) => {
                    send_error(request, 400, format!("invalid JSON body: {e}"));
                    return;
                }
            };
            let Some(frame) = shared.read().ok().and_then(|st| st.frame.clone()) else {
                send_error(request, 404, "no frame available");
                return;
            };
            let min_recall = parsed.min_recall.unwrap_or(0.85);
            let Some(res) = compute_auto_lab(
                &frame.rgb,
                frame.width,
                frame.height,
                &parsed.target,
                &parsed.backgrounds,
                min_recall,
            ) else {
                send_error(request, 400, "invalid target ROI");
                return;
            };
            send_json(
                request,
                200,
                &serde_json::json!({
                    "ok": true,
                    "width": frame.width,
                    "height": frame.height,
                    "result": res,
                }),
            );
        }

        // Before/After frame anchor & comparison
        (&Method::Post, "/diff") | (&Method::Get, "/diff.jpg") => {
            let mut body = String::new();
            if *request.method() == Method::Post {
                let _ = request.as_reader().read_to_string(&mut body);
            }
            let body_json = serde_json::from_str::<serde_json::Value>(&body).ok();
            let action = body_json
                .as_ref()
                .and_then(|v| v.get("action").and_then(|x| x.as_str()))
                .or_else(|| query.get("action").map(|s| s.as_str()))
                .unwrap_or("compare");
            let grid = body_json
                .as_ref()
                .and_then(|v| v.get("grid").and_then(|x| x.as_bool()))
                .unwrap_or_else(|| query_bool(&query, "grid"));

            if action == "anchor" && *request.method() == Method::Post {
                let label = body_json
                    .as_ref()
                    .and_then(|v| v.get("label").and_then(|x| x.as_str()))
                    .or_else(|| query.get("label").map(|s| s.as_str()))
                    .unwrap_or("before")
                    .to_owned();
                let res = match shared.write() {
                    Ok(mut st) => {
                        if let Some(f) = st.frame.clone() {
                            let seq = f.seq;
                            let (w, h) = (f.width, f.height);
                            st.anchor_frame = Some(f);
                            st.anchor_label = Some(label.clone());
                            Ok((seq, w, h))
                        } else {
                            Err("no frame available to anchor")
                        }
                    }
                    Err(_) => Err("state lock poisoned"),
                };
                match res {
                    Ok((seq, w, h)) => send_json(
                        request,
                        200,
                        &serde_json::json!({
                            "ok": true,
                            "action": "anchor",
                            "label": label,
                            "frame_seq": seq,
                            "width": w,
                            "height": h,
                        }),
                    ),
                    Err(e) => send_error(request, 404, e),
                }
                return;
            }

            let (anchor_opt, current_opt, anchor_label) = match shared.read() {
                Ok(st) => (
                    st.anchor_frame.clone().or_else(|| st.prev_frame.clone()),
                    st.frame.clone(),
                    st.anchor_label.clone(),
                ),
                Err(_) => {
                    send_error(request, 500, "state lock poisoned");
                    return;
                }
            };
            let (Some(before), Some(after)) = (anchor_opt, current_opt) else {
                send_error(
                    request,
                    404,
                    "need an anchored frame (POST /diff with action='anchor') and a live frame",
                );
                return;
            };
            let (report, dw, dh, rgb) = match compare_before_after_frames(&before, &after, grid) {
                Ok(v) => v,
                Err(e) => {
                    send_error(request, 500, e);
                    return;
                }
            };
            let jpeg = match encode_rgb_to_jpeg(&rgb, dw, dh, 86) {
                Ok(b) => b,
                Err(e) => {
                    send_error(request, 500, e);
                    return;
                }
            };

            if *request.method() == Method::Get {
                let resp = Response::from_data(jpeg)
                    .with_status_code(StatusCode(200))
                    .with_header(jpeg_header())
                    .with_header(cors_header());
                let _ = request.respond(resp);
            } else {
                let path = match save_diff_snapshot(&jpeg) {
                    Ok(p) => p,
                    Err(e) => {
                        send_error(request, 500, e);
                        return;
                    }
                };
                send_json(
                    request,
                    200,
                    &serde_json::json!({
                        "ok": true,
                        "anchor_label": anchor_label,
                        "width": dw,
                        "height": dh,
                        "path": path,
                        "diff": report,
                    }),
                );
            }
        }

        // Built-in Python editor co-editing API (human + AI sync)
        (&Method::Get, "/editor") => {
            match shared.read() {
                Ok(st) => send_json(
                    request,
                    200,
                    &serde_json::json!({
                        "ok": true,
                        "file": st.editor_file,
                        "revision": st.editor_revision,
                        "lines": st.editor_code.lines().count(),
                        "code": st.editor_code,
                    }),
                ),
                Err(_) => send_error(request, 500, "state lock poisoned"),
            }
        }

        (&Method::Post, "/editor") => {
            let mut body = String::new();
            if let Err(e) = request.as_reader().read_to_string(&mut body) {
                send_error(request, 400, format!("failed to read body: {e}"));
                return;
            }
            let (code, run_now) = if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                if v.is_object() && v.get("code").is_some() {
                    let c = v.get("code").and_then(|x| x.as_str()).unwrap_or("").to_owned();
                    let r = v
                        .get("run")
                        .and_then(|x| x.as_bool())
                        .unwrap_or_else(|| query_bool(&query, "run"));
                    (c, r)
                } else {
                    (body, query_bool(&query, "run"))
                }
            } else {
                (body, query_bool(&query, "run"))
            };

            let rev = match shared.write() {
                Ok(mut st) => {
                    st.editor_code = code.clone();
                    st.editor_revision = st.editor_revision.wrapping_add(1);
                    st.push_system_log(format!(
                        "[协同] AI 已更新内置编辑器代码 ({} 字节{})",
                        code.len(),
                        if run_now { ", 立即推送运行" } else { "" }
                    ));
                    st.editor_revision
                }
                Err(_) => {
                    send_error(request, 500, "state lock poisoned");
                    return;
                }
            };

            if run_now {
                if let Err(e) = cmd_tx.send(WorkerCommand::ExecScript { script: code }) {
                    send_error(request, 500, format!("worker channel closed: {e}"));
                    return;
                }
            }

            send_json(
                request,
                200,
                &serde_json::json!({
                    "ok": true,
                    "revision": rev,
                    "ran": run_now,
                }),
            );
        }

        _ => send_error(request, 404, "not found"),
    }
}
