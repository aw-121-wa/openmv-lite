use crate::config::exe_dir;
use crate::lab::{compute_lab_mask, compute_pixel_roi_lab_stats, LabStats};
use crate::mcp::handle_mcp_jsonrpc;
use crate::state::{AppShared, FrameData, LabThreshold, WorkerCommand};
use crate::vision::{draw_grid_overlay, encode_rgb_to_jpeg, stitch_horizontal_burst};
use serde::Serialize;
use serialport::SerialPortType;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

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
struct SnapshotResponse {
    ok: bool,
    path: String,
    width: u32,
    height: u32,
    grid: bool,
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
struct LogsResponse {
    ok: bool,
    cursor: u64,
    logs: Vec<String>,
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
                handle_request(request, &shared, &cmd_tx, &bind_addr);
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
    path.canonicalize()
        .unwrap_or(path)
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_owned()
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
        "name": "openmv-lite",
        "version": env!("CARGO_PKG_VERSION"),
        "base_url": format!("http://{bind_addr}"),
        "mcp_http_endpoint": format!("http://{bind_addr}/mcp"),
        "mcp_stdio_command": "openmv-lite.exe --mcp",
        "endpoints": [
            { "method": "GET",  "path": "/",              "desc": "Self-describing API manifest (also GET /api)" },
            { "method": "POST", "path": "/mcp",           "desc": "Native MCP JSON-RPC 2.0 endpoint (10 tools with inline image/jpeg)" },
            { "method": "GET",  "path": "/ports",         "desc": "List serial ports (OpenMV VIDs prioritized)" },
            { "method": "POST", "path": "/connect",       "query": "port=COM8, baud=921600", "desc": "Connect to OpenMV" },
            { "method": "GET",  "path": "/status",        "desc": "Return connected, port, fps, width, height, roi_lab, dataset, log_cursor, logs" },
            { "method": "GET",  "path": "/logs",          "query": "since=<log_cursor>", "desc": "Return incremental logs" },
            { "method": "POST", "path": "/logs/clear",    "desc": "Clear log ring buffer" },
            { "method": "GET",  "path": "/frame.jpg",     "query": "grid=1, step=40", "desc": "Latest frame JPEG" },
            { "method": "POST", "path": "/snapshot",      "query": "grid=1, step=40", "desc": "Save openmv_latest.jpg and return path" },
            { "method": "POST", "path": "/burst",         "query": "count=3, interval_ms=300, grid=1", "desc": "Multi-frame horizontal stitch openmv_burst.jpg" },
            { "method": "GET",  "path": "/lab",           "query": "x=..&y=..&w=..&h=.. OR x0..y1, trim=5", "desc": "Compute LAB minmax + 5%-95% robust_tuple + mean/median" },
            { "method": "GET",  "path": "/mask.jpg",      "query": "l_min..b_max, overlay=1, grid=1", "desc": "PC-side zero-rerun LAB mask JPEG (headers: X-Hit-Ratio)" },
            { "method": "POST", "path": "/mask",          "query": "l_min..b_max, overlay=1, grid=1", "desc": "Save openmv_mask.jpg + return hit_ratio & path" },
            { "method": "POST", "path": "/run",           "body": "UTF-8 Python", "desc": "Stop & execute Python script in RAM" },
            { "method": "POST", "path": "/run_and_snap",  "query": "wait_ms=1000, grid=1", "body": "UTF-8 Python", "desc": "One-shot closed loop: push -> wait -> snap -> new_logs + fps + path" },
            { "method": "POST", "path": "/deploy",        "query": "reset=1", "body": "UTF-8 Python", "desc": "Permanently flash script to onboard /main.py" },
            { "method": "POST", "path": "/stop",          "desc": "Stop running script" },
            { "method": "POST", "path": "/reset",         "desc": "Send SYS_RESET soft-reboot (auto-reconnects)" },
            { "method": "POST", "path": "/dataset/start", "query": "interval_ms=300", "desc": "Start automatic vision dataset image capture" },
            { "method": "POST", "path": "/dataset/stop",  "desc": "Stop dataset image capture" }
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
            send_json(request, 200, &api_manifest_json(bind_addr));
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
            let resp = if let Ok(st) = shared.read() {
                LogsResponse {
                    ok: true,
                    cursor: st.total_logs_pushed,
                    logs: st.logs_since(since),
                }
            } else {
                send_error(request, 500, "state lock poisoned");
                return;
            };
            send_json(request, 200, &resp);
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

        (&Method::Post, "/run") => {
            let mut script = String::new();
            if let Err(e) = request.as_reader().read_to_string(&mut script) {
                send_error(request, 400, format!("failed to read request body: {e}"));
                return;
            }
            if let Err(e) = cmd_tx.send(WorkerCommand::ExecScript { script }) {
                send_error(request, 500, format!("worker channel closed: {e}"));
                return;
            }
            send_json(request, 200, &OkResponse { ok: true });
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

        (&Method::Post, "/snapshot") => {
            let frame_opt = shared.read().ok().and_then(|st| st.frame.clone());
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
                    &SnapshotResponse {
                        ok: true,
                        path: abs_path,
                        width: frame.width,
                        height: frame.height,
                        grid,
                    },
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

        _ => send_error(request, 404, "not found"),
    }
}
