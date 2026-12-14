use crate::lab::{compute_lab_mask, compute_pixel_roi_lab_stats};
use crate::server::{
    frame_to_jpeg, list_serial_ports_dto, save_burst_capture, save_frame_snapshot,
    save_mask_snapshot,
};
use crate::state::{AppShared, LabThreshold, WorkerCommand};
use crate::util::base64_encode;
use crate::vision::{draw_grid_overlay, encode_rgb_to_jpeg};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Handle a single MCP JSON-RPC 2.0 request directly against the in-process OpenMV state.
pub fn handle_mcp_jsonrpc(
    req_body: &str,
    shared: &AppShared,
    cmd_tx: &Sender<WorkerCommand>,
) -> Option<Value> {
    let req: Value = match serde_json::from_str(req_body) {
        Ok(v) => v,
        Err(e) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": format!("Parse error: {e}") }
            }));
        }
    };

    let id = req.get("id").cloned();
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no id) require no response
    if id.is_none() && method.starts_with("notifications/") {
        return None;
    }

    let id_val = id.unwrap_or(Value::Null);

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "openmv-lite",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),

        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {}
        })),

        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "tools": mcp_tool_definitions()
            }
        })),

        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = execute_mcp_tool(name, &args, shared, cmd_tx);
            Some(json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": result
            }))
        }

        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": { "code": -32601, "message": format!("Method not found: {method}") }
        })),
    }
}

fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "openmv_ports",
            "description": "List available Windows serial ports, prioritizing OpenMV camera VIDs.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "openmv_connect",
            "description": "Connect to an OpenMV camera. Auto-selects the first OpenMV port if `port` is omitted.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "port": { "type": "string", "description": "Optional COM port (e.g. COM8)" }
                }
            }
        },
        {
            "name": "openmv_status",
            "description": "Get OpenMV connection state, FPS, resolution, UI ROI LAB threshold, telemetry channels, and recent print() logs.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "openmv_snapshot",
            "description": "Capture the latest OpenMV camera frame (optionally with pixel coordinate grid overlay) and return both the image inline and its saved path.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "grid": { "type": "boolean", "description": "Overlay pixel coordinate grid (0, 40, 80...) for accurate ROI reading", "default": true }
                }
            }
        },
        {
            "name": "openmv_run_and_snap",
            "description": "Push Python script to OpenMV, wait for stabilization, capture a frame (with optional grid), and return new_logs, FPS, and the live image inline.",
            "inputSchema": {
                "type": "object",
                "required": ["script"],
                "properties": {
                    "script": { "type": "string", "description": "Complete MicroPython script to execute on OpenMV" },
                    "wait_ms": { "type": "integer", "description": "Milliseconds to wait before snapping (100..15000)", "default": 1000 },
                    "grid": { "type": "boolean", "description": "Overlay pixel coordinate grid", "default": true }
                }
            }
        },
        {
            "name": "openmv_get_lab",
            "description": "Compute OpenMV CIE LAB thresholds (exact minmax + 5%-95% outlier-trimmed robust_tuple + mean/median) for a pixel ROI.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "x": { "type": "integer", "description": "ROI top-left X" },
                    "y": { "type": "integer", "description": "ROI top-left Y" },
                    "w": { "type": "integer", "description": "ROI width" },
                    "h": { "type": "integer", "description": "ROI height" },
                    "trim": { "type": "number", "description": "Optional percentile trim (0..45)", "default": 0 }
                }
            }
        },
        {
            "name": "openmv_mask",
            "description": "PC-side zero-rerun LAB threshold mask preview. Returns hit_ratio and binary/overlay mask image inline so you can tune thresholds in milliseconds without restarting OpenMV.",
            "inputSchema": {
                "type": "object",
                "required": ["l_min", "l_max", "a_min", "a_max", "b_min", "b_max"],
                "properties": {
                    "l_min": { "type": "integer" },
                    "l_max": { "type": "integer" },
                    "a_min": { "type": "integer" },
                    "a_max": { "type": "integer" },
                    "b_min": { "type": "integer" },
                    "b_max": { "type": "integer" },
                    "overlay": { "type": "boolean", "description": "True for green overlay on dimmed frame; false for pure B&W binary mask", "default": false },
                    "grid": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "openmv_burst",
            "description": "Capture multiple sequential frames at interval_ms and stitch them horizontally with timestamps to inspect tracking jitter.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "count": { "type": "integer", "default": 3 },
                    "interval_ms": { "type": "integer", "default": 300 },
                    "grid": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "openmv_control",
            "description": "Stop the running script or send SYS_RESET to soft-reboot OpenMV.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["stop", "reset"] }
                }
            }
        },
        {
            "name": "openmv_deploy",
            "description": "Permanently write a Python script to onboard Flash /main.py so OpenMV runs it standalone on power-up.",
            "inputSchema": {
                "type": "object",
                "required": ["script"],
                "properties": {
                    "script": { "type": "string", "description": "Python script to save as /main.py" },
                    "reset": { "type": "boolean", "description": "Soft-reboot immediately after writing", "default": true }
                }
            }
        }
    ])
}

fn tool_text(val: Value, is_error: bool) -> Value {
    json!({
        "isError": is_error,
        "content": [
            { "type": "text", "text": serde_json::to_string_pretty(&val).unwrap_or_default() }
        ]
    })
}

fn tool_text_and_image(val: Value, jpeg_bytes: &[u8]) -> Value {
    json!({
        "isError": false,
        "content": [
            { "type": "text", "text": serde_json::to_string_pretty(&val).unwrap_or_default() },
            { "type": "image", "mimeType": "image/jpeg", "data": base64_encode(jpeg_bytes) }
        ]
    })
}

fn execute_mcp_tool(
    name: &str,
    args: &Value,
    shared: &AppShared,
    cmd_tx: &Sender<WorkerCommand>,
) -> Value {
    match name {
        "openmv_ports" => tool_text(json!({ "ports": list_serial_ports_dto() }), false),

        "openmv_connect" => {
            let port_name = args
                .get("port")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_owned())
                .or_else(|| {
                    let ports = list_serial_ports_dto();
                    ports
                        .iter()
                        .find(|p| p.is_openmv)
                        .or_else(|| ports.first())
                        .map(|p| p.port.clone())
                });

            let Some(port) = port_name else {
                return tool_text(json!({ "error": "no OpenMV serial port detected" }), true);
            };
            let _ = cmd_tx.send(WorkerCommand::Connect {
                port_name: port.clone(),
                baud_rate: 921_600,
            });
            let deadline = Instant::now() + Duration::from_millis(1500);
            let mut connected = false;
            while Instant::now() < deadline {
                if let Ok(st) = shared.read() {
                    if st.connected && st.port_name.as_deref() == Some(port.as_str()) {
                        connected = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            tool_text(json!({ "connected": connected, "port": port }), !connected)
        }

        "openmv_status" => {
            if let Ok(st) = shared.read() {
                let (w, h) = st.frame.as_ref().map(|f| (f.width, f.height)).unwrap_or((0, 0));
                tool_text(
                    json!({
                        "connected": st.connected,
                        "port": st.port_name,
                        "fps": (st.fps * 10.0).round() / 10.0,
                        "width": w,
                        "height": h,
                        "roi_lab": st.roi_lab,
                        "log_cursor": st.total_logs_pushed,
                        "logs": st.recent_logs(50),
                    }),
                    false,
                )
            } else {
                tool_text(json!({ "error": "state lock poisoned" }), true)
            }
        }

        "openmv_snapshot" => {
            let grid = args.get("grid").and_then(|v| v.as_bool()).unwrap_or(true);
            let Some(frame) = shared.read().ok().and_then(|st| st.frame.clone()) else {
                return tool_text(json!({ "error": "no frame available" }), true);
            };
            let jpeg = match frame_to_jpeg(&frame, grid, None) {
                Ok(b) => b,
                Err(e) => return tool_text(json!({ "error": e }), true),
            };
            let path = save_frame_snapshot(&frame, grid, None).ok();
            tool_text_and_image(
                json!({ "width": frame.width, "height": frame.height, "grid": grid, "path": path }),
                &jpeg,
            )
        }

        "openmv_run_and_snap" => {
            let Some(script) = args.get("script").and_then(|v| v.as_str()) else {
                return tool_text(json!({ "error": "missing required parameter: script" }), true);
            };
            let wait_ms = args
                .get("wait_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(1000)
                .clamp(100, 15_000);
            let grid = args.get("grid").and_then(|v| v.as_bool()).unwrap_or(true);

            let (prev_seq, before_cursor) = shared
                .read()
                .ok()
                .map(|st| (st.frame.as_ref().map(|f| f.seq).unwrap_or(0), st.total_logs_pushed))
                .unwrap_or((0, 0));

            if let Err(e) = cmd_tx.send(WorkerCommand::ExecScript {
                script: script.to_owned(),
            }) {
                return tool_text(json!({ "error": format!("worker channel closed: {e}") }), true);
            }

            std::thread::sleep(Duration::from_millis(wait_ms));

            let (connected, fps, frame_opt, new_logs) = match shared.read() {
                Ok(st) => (
                    st.connected,
                    (st.fps * 10.0).round() / 10.0,
                    st.frame.clone(),
                    st.logs_since(before_cursor),
                ),
                Err(_) => return tool_text(json!({ "error": "state lock poisoned" }), true),
            };

            if let Some(frame) = frame_opt {
                let path = save_frame_snapshot(&frame, grid, None).ok();
                let meta = json!({
                    "connected": connected,
                    "fps": fps,
                    "width": frame.width,
                    "height": frame.height,
                    "frame_updated": frame.seq != prev_seq,
                    "path": path,
                    "new_logs": new_logs,
                });
                if let Ok(jpeg) = frame_to_jpeg(&frame, grid, None) {
                    return tool_text_and_image(meta, &jpeg);
                }
                return tool_text(meta, false);
            }

            tool_text(
                json!({
                    "connected": connected,
                    "fps": fps,
                    "frame_updated": false,
                    "new_logs": new_logs,
                }),
                false,
            )
        }

        "openmv_get_lab" => {
            let Some(frame) = shared.read().ok().and_then(|st| st.frame.clone()) else {
                return tool_text(json!({ "error": "no frame available" }), true);
            };
            let x = args.get("x").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let y = args.get("y").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let w = args
                .get("w")
                .and_then(|v| v.as_u64())
                .unwrap_or(frame.width as u64) as u32;
            let h = args
                .get("h")
                .and_then(|v| v.as_u64())
                .unwrap_or(frame.height as u64) as u32;
            let trim = args.get("trim").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let x1 = x.saturating_add(w.saturating_sub(1));
            let y1 = y.saturating_add(h.saturating_sub(1));
            match compute_pixel_roi_lab_stats(&frame.rgb, frame.width, frame.height, x, y, x1, y1, trim) {
                Some(stats) => tool_text(json!(stats), false),
                None => tool_text(json!({ "error": "invalid ROI" }), true),
            }
        }

        "openmv_mask" => {
            let Some(frame) = shared.read().ok().and_then(|st| st.frame.clone()) else {
                return tool_text(json!({ "error": "no frame available" }), true);
            };
            let get_i32 = |k: &str, d: i32| args.get(k).and_then(|v| v.as_i64()).map(|n| n as i32).unwrap_or(d);
            let thr = LabThreshold {
                l_min: get_i32("l_min", 0).clamp(0, 100),
                l_max: get_i32("l_max", 100).clamp(0, 100),
                a_min: get_i32("a_min", -128).clamp(-128, 127),
                a_max: get_i32("a_max", 127).clamp(-128, 127),
                b_min: get_i32("b_min", -128).clamp(-128, 127),
                b_max: get_i32("b_max", 127).clamp(-128, 127),
            };
            let overlay = args.get("overlay").and_then(|v| v.as_bool()).unwrap_or(false);
            let grid = args.get("grid").and_then(|v| v.as_bool()).unwrap_or(false);
            let (mut mask_rgb, hits, ratio) =
                compute_lab_mask(&frame.rgb, frame.width, frame.height, thr, overlay);
            if grid {
                mask_rgb = draw_grid_overlay(&mask_rgb, frame.width, frame.height, None);
            }
            let jpeg = match encode_rgb_to_jpeg(&mask_rgb, frame.width, frame.height, 85) {
                Ok(b) => b,
                Err(e) => return tool_text(json!({ "error": e }), true),
            };
            let path = save_mask_snapshot(&jpeg).ok();
            tool_text_and_image(
                json!({
                    "threshold": thr,
                    "tuple": thr.to_openmv_tuple(),
                    "hit_pixels": hits,
                    "total_pixels": frame.width as usize * frame.height as usize,
                    "hit_ratio": (ratio * 10000.0).round() / 10000.0,
                    "overlay": overlay,
                    "path": path,
                }),
                &jpeg,
            )
        }

        "openmv_burst" => {
            let count = args.get("count").and_then(|v| v.as_u64()).unwrap_or(3).clamp(2, 6) as usize;
            let interval_ms = args
                .get("interval_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(300)
                .clamp(50, 5000);
            let grid = args.get("grid").and_then(|v| v.as_bool()).unwrap_or(false);
            match save_burst_capture(shared, count, interval_ms, grid, None) {
                Ok((captured, bw, bh, path, jpeg)) => tool_text_and_image(
                    json!({ "count": captured, "width": bw, "height": bh, "grid": grid, "path": path }),
                    &jpeg,
                ),
                Err(e) => tool_text(json!({ "error": e }), true),
            }
        }

        "openmv_control" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("stop");
            let cmd = match action {
                "reset" => WorkerCommand::ResetDevice,
                _ => WorkerCommand::StopScript,
            };
            match cmd_tx.send(cmd) {
                Ok(()) => tool_text(json!({ "ok": true, "action": action }), false),
                Err(e) => tool_text(json!({ "error": format!("{e}") }), true),
            }
        }

        "openmv_deploy" => {
            let Some(script) = args.get("script").and_then(|v| v.as_str()) else {
                return tool_text(json!({ "error": "missing required parameter: script" }), true);
            };
            let reset = args.get("reset").and_then(|v| v.as_bool()).unwrap_or(true);
            match cmd_tx.send(WorkerCommand::DeployScript {
                script: script.to_owned(),
                reset,
            }) {
                Ok(()) => tool_text(
                    json!({ "ok": true, "bytes": script.len(), "reset": reset }),
                    false,
                ),
                Err(e) => tool_text(json!({ "error": format!("{e}") }), true),
            }
        }

        _ => tool_text(json!({ "error": format!("unknown tool: {name}") }), true),
    }
}

/// Stdio MCP bridge (`openmv-lite.exe --mcp [--http-port 18080]`):
/// Reads newline-delimited JSON-RPC 2.0 lines from stdin, forwards each to the running
/// GUI instance at `http://127.0.0.1:<port>/mcp`, and writes responses to stdout.
pub fn run_mcp_stdio_bridge(http_port: u16) {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match forward_to_http_mcp(http_port, trimmed) {
            Ok(Some(resp)) => {
                let _ = writeln!(stdout, "{resp}");
                let _ = stdout.flush();
            }
            Ok(None) => {}
            Err(err) => {
                let id = serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .and_then(|v| v.get("id").cloned())
                    .unwrap_or(Value::Null);
                let err_json = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": format!("Cannot reach openmv-lite GUI on 127.0.0.1:{http_port}: {err}. Please launch openmv-lite.exe first.")
                    }
                });
                let _ = writeln!(stdout, "{err_json}");
                let _ = stdout.flush();
            }
        }
    }
}

fn forward_to_http_mcp(http_port: u16, body: &str) -> Result<Option<String>, String> {
    let addr = format!("127.0.0.1:{http_port}");
    let mut stream = TcpStream::connect(&addr).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(stream);
    let mut header_buf = String::new();
    let mut status_code: u16 = 200;
    let mut line_idx = 0;
    loop {
        header_buf.clear();
        let n = reader.read_line(&mut header_buf).map_err(|e| e.to_string())?;
        if n == 0 || header_buf == "\r\n" || header_buf == "\n" {
            break;
        }
        if line_idx == 0 {
            if let Some(code_str) = header_buf.split_whitespace().nth(1) {
                status_code = code_str.parse::<u16>().unwrap_or(200);
            }
        }
        line_idx += 1;
    }

    if status_code == 204 {
        return Ok(None);
    }

    let mut resp_body = String::new();
    reader.read_to_string(&mut resp_body).map_err(|e| e.to_string())?;
    let trimmed = resp_body.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(trimmed.to_owned()))
    }
}
