use crate::lab::{compute_pixel_roi_lab_stats, LabStats};
use crate::state::{AppShared, FrameData, LabThreshold, WorkerCommand};
use crate::vision::{draw_grid_overlay, encode_rgb_to_jpeg, stitch_horizontal_burst};
use serde::Serialize;
use serialport::SerialPortType;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

pub const HTTP_BIND_ADDR: &str = "127.0.0.1:18080";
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
struct PortInfoDto {
    port: String,
    is_openmv: bool,
    vid: Option<String>,
    pid: Option<String>,
    description: String,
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

/// Spawns the local HTTP server thread listening on `127.0.0.1:18080`.
pub fn spawn_http_server(shared: AppShared, cmd_tx: Sender<WorkerCommand>) {
    std::thread::Builder::new()
        .name("http-server".to_owned())
        .spawn(move || {
            let server = match Server::http(HTTP_BIND_ADDR) {
                Ok(s) => s,
                Err(e) => {
                    if let Ok(mut st) = shared.write() {
                        st.push_system_log(format!(
                            "[警告] 本地 HTTP 服务启动失败 ({HTTP_BIND_ADDR}): {e}"
                        ));
                    }
                    return;
                }
            };

            if let Ok(mut st) = shared.write() {
                st.push_system_log(format!("[系统] 本地 HTTP API 已就绪: http://{HTTP_BIND_ADDR}"));
            }

            for request in server.incoming_requests() {
                handle_request(request, &shared, &cmd_tx);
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

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn snapshot_target_path(filename: &str) -> PathBuf {
    exe_dir().join(filename)
}

fn clean_abs_path(path: PathBuf) -> String {
    path.canonicalize()
        .unwrap_or(path)
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_owned()
}

fn frame_to_jpeg(frame: &FrameData, grid: bool, grid_step: Option<u32>) -> Result<Vec<u8>, String> {
    if grid {
        let gridded = draw_grid_overlay(&frame.rgb, frame.width, frame.height, grid_step);
        encode_rgb_to_jpeg(&gridded, frame.width, frame.height, 88)
    } else {
        frame.to_jpeg_bytes()
    }
}

fn save_frame_snapshot(
    frame: &FrameData,
    grid: bool,
    grid_step: Option<u32>,
) -> Result<String, String> {
    let jpeg = frame_to_jpeg(frame, grid, grid_step)?;
    let target = snapshot_target_path("openmv_latest.jpg");
    std::fs::write(&target, &jpeg).map_err(|e| format!("failed to save snapshot: {e}"))?;
    Ok(clean_abs_path(target))
}

fn query_bool(query: &HashMap<String, String>, key: &str) -> bool {
    matches!(
        query.get(key).map(|s| s.as_str()),
        Some("1" | "true" | "yes" | "on")
    )
}

fn list_serial_ports_dto() -> Vec<PortInfoDto> {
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

fn api_manifest_json() -> serde_json::Value {
    serde_json::json!({
        "name": "openmv-lite",
        "base_url": format!("http://{HTTP_BIND_ADDR}"),
        "endpoints": [
            {
                "method": "GET",
                "path": "/",
                "desc": "Self-describing API manifest (also available at GET /api)"
            },
            {
                "method": "GET",
                "path": "/ports",
                "desc": "List available serial ports (OpenMV VIDs prioritized)"
            },
            {
                "method": "POST",
                "path": "/connect",
                "query": "port=COM8 (optional, auto-picks OpenMV if omitted), baud=921600",
                "desc": "Connect to OpenMV camera and wait briefly for handshake"
            },
            {
                "method": "GET",
                "path": "/status",
                "desc": "Return connected, port, fps, width, height, roi_lab, log_cursor, recent 50 logs"
            },
            {
                "method": "GET",
                "path": "/logs",
                "query": "since=<log_cursor>",
                "desc": "Return incremental logs pushed after cursor"
            },
            {
                "method": "POST",
                "path": "/logs/clear",
                "desc": "Clear log ring buffer and return current log_cursor"
            },
            {
                "method": "GET",
                "path": "/frame.jpg",
                "query": "grid=1 (optional pixel coordinate grid), step=40",
                "desc": "Return latest frame as JPEG bytes (404 if none)"
            },
            {
                "method": "POST",
                "path": "/snapshot",
                "query": "grid=1 (optional pixel coordinate grid), step=40",
                "desc": "Save latest frame to <exe_dir>/openmv_latest.jpg and return absolute path"
            },
            {
                "method": "POST",
                "path": "/burst",
                "query": "count=3 (2..6), interval_ms=300 (50..5000), grid=1",
                "desc": "Capture multiple frames and stitch horizontally to <exe_dir>/openmv_burst.jpg"
            },
            {
                "method": "GET",
                "path": "/lab",
                "query": "x0=..&y0=..&x1=..&y1=.. OR x=..&y=..&w=..&h=.. (optional trim=5)",
                "desc": "Compute OpenMV LAB thresholds (minmax + 5%-95% robust_tuple + mean/median)"
            },
            {
                "method": "POST",
                "path": "/run",
                "body": "UTF-8 Python script",
                "desc": "Stop current script and execute new Python script"
            },
            {
                "method": "POST",
                "path": "/run_and_snap",
                "query": "wait_ms=1000 (100..15000), grid=1, step=40",
                "body": "UTF-8 Python script",
                "desc": "One-shot closed loop: push script -> wait -> save openmv_latest.jpg -> return new_logs + fps + path"
            },
            {
                "method": "POST",
                "path": "/stop",
                "desc": "Stop running Python script"
            },
            {
                "method": "POST",
                "path": "/reset",
                "desc": "Send SYS_RESET to soft-reboot OpenMV (auto-reconnects automatically)"
            }
        ],
        "recommended_ai_loop": "1) POST /connect -> 2) POST /run_and_snap?wait_ms=1000&grid=1 (body=script) -> 3) Read returned image path + new_logs -> 4) GET /lab?x=..&y=..&w=..&h=.. for robust_tuple"
    })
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

fn handle_request(mut request: Request, shared: &AppShared, cmd_tx: &Sender<WorkerCommand>) {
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

        // GET / or GET /api -> self-describing API manifest for AI Agents
        (&Method::Get, "/") | (&Method::Get, "/api") => {
            send_json(request, 200, &api_manifest_json());
        }

        // GET /ports -> list available serial ports (OpenMV prioritized)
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

        // POST /connect?port=COM8&baud=921600 -> connect to specified port or first OpenMV port
        (&Method::Post, "/connect") => {
            let baud_rate = query
                .get("baud")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(DEFAULT_BAUD_RATE);

            let port_name = if let Some(p) = query.get("port").filter(|s| !s.is_empty()) {
                p.clone()
            } else {
                let ports = list_serial_ports_dto();
                match ports
                    .iter()
                    .find(|p| p.is_openmv)
                    .or_else(|| ports.first())
                {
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

            // Wait up to 1.5s for handshake completion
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

        // GET /frame.jpg?grid=1&step=40 -> latest frame JPEG bytes, or 404 if none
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

        // GET /status -> JSON with connected, port, fps, width, height, roi_lab, log_cursor, recent 50 logs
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
                    log_cursor: st.total_logs_pushed,
                    logs: st.recent_logs(50),
                }
            } else {
                send_error(request, 500, "state lock poisoned");
                return;
            };
            send_json(request, 200, &status);
        }

        // GET /logs?since=<cursor> -> incremental logs since cursor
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

        // POST /logs/clear -> clear log ring buffer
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

        // POST /run -> plain text Python code -> STOP + EXEC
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

        // POST /stop -> USBDBG_SCRIPT_STOP
        (&Method::Post, "/stop") => {
            if let Err(e) = cmd_tx.send(WorkerCommand::StopScript) {
                send_error(request, 500, format!("worker channel closed: {e}"));
                return;
            }
            send_json(request, 200, &OkResponse { ok: true });
        }

        // POST /snapshot?grid=1&step=40 -> save latest frame to <exe_dir>/openmv_latest.jpg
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

        // POST /burst?count=3&interval_ms=300&grid=1 -> capture multi-frame horizontal strip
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
                send_error(request, 404, "no frames available for burst");
                return;
            }

            let refs: Vec<(&FrameData, u64)> =
                captured.iter().map(|(f, t)| (f.as_ref(), *t)).collect();
            let (bw, bh, rgb) = match stitch_horizontal_burst(&refs, grid, grid_step) {
                Ok(v) => v,
                Err(e) => {
                    send_error(request, 500, e);
                    return;
                }
            };
            let jpeg = match encode_rgb_to_jpeg(&rgb, bw, bh, 85) {
                Ok(b) => b,
                Err(e) => {
                    send_error(request, 500, e);
                    return;
                }
            };
            let target = snapshot_target_path("openmv_burst.jpg");
            if let Err(e) = std::fs::write(&target, &jpeg) {
                send_error(request, 500, format!("failed to save burst image: {e}"));
                return;
            }

            send_json(
                request,
                200,
                &BurstResponse {
                    ok: true,
                    count: captured.len(),
                    width: bw,
                    height: bh,
                    grid,
                    path: clean_abs_path(target),
                },
            );
        }

        // POST /reset -> send SYS_RESET to reboot OpenMV (auto-reconnect will re-attach)
        (&Method::Post, "/reset") => {
            if let Err(e) = cmd_tx.send(WorkerCommand::ResetDevice) {
                send_error(request, 500, format!("worker channel closed: {e}"));
                return;
            }
            send_json(request, 200, &OkResponse { ok: true });
        }

        // POST /run_and_snap?wait_ms=1000&grid=1 -> push script, wait, snapshot frame, return new_logs+path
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

        // GET /lab?x0=..&y0=..&x1=..&y1=..  OR  GET /lab?x=..&y=..&w=..&h=..  (optional &trim=5)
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
                let x_end = x.saturating_add(w.saturating_sub(1));
                let y_end = y.saturating_add(h.saturating_sub(1));
                (x, y, x_end, y_end)
            } else {
                let x0 = parse_u32("x0").unwrap_or(0);
                let y0 = parse_u32("y0").unwrap_or(0);
                let x1 = parse_u32("x1").unwrap_or(frame.width - 1);
                let y1 = parse_u32("y1").unwrap_or(frame.height - 1);
                (x0, y0, x1, y1)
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

        _ => send_error(request, 404, "not found"),
    }
}
