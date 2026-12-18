use crate::lab::{
    compute_auto_lab, compute_batch_lab_regions, compute_lab_mask, compute_pixel_roi_lab_stats,
    simulate_lab_blobs, LabBatchRegion,
};
use crate::server::{
    build_device_info_json, exec_script_with_options, frame_to_jpeg, list_serial_ports_dto,
    next_fs_req_id, run_fs_probe, run_test_script_closed_loop, save_blobs_snapshot,
    save_burst_capture, save_diff_snapshot, save_frame_snapshot, save_mask_snapshot,
    save_trigger_snapshot,
};
use crate::state::{AppShared, LabThreshold, WorkerCommand};
use crate::util::{
    base64_decode, base64_encode, build_fs_delete_script, build_fs_list_script,
    build_fs_read_script, build_fs_write_script,
};
use crate::vision::{
    compare_before_after_frames, compute_image_metrics, draw_grid_overlay, encode_rgb_to_jpeg,
};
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
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false }
                },
                "serverInfo": {
                    "name": "visionlink",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),

        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {}
        })),

        "resources/list" => Some(json!({
            "jsonrpc": "2.0", "id": id_val,
            "result": { "resources": [
                { "uri": "openmv://info", "name": "info", "mimeType": "application/json",
                  "description": "Host connection and cached frame metadata. No device probe." },
                { "uri": "openmv://frame/latest", "name": "frame", "mimeType": "image/jpeg",
                  "description": "Last frame cached by Lite. May predate disconnect or reconnect." }
            ] }
        })),

        "resources/templates/list" => Some(json!({
            "jsonrpc": "2.0", "id": id_val, "result": { "resourceTemplates": [] }
        })),

        "resources/read" => {
            let mut reply = match read_resource(shared, &params) {
                Ok(content) => json!({ "result": { "contents": [content] } }),
                Err(error) => json!({ "error": error }),
            };
            reply["jsonrpc"] = json!("2.0");
            reply["id"] = id_val;
            Some(reply)
        }

        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {
                "tools": mcp_tool_definitions(shared.read().ok()?.board)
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

// Match the two read-only URIs proposed in openmv/openmv#3326.
// Clone the Arc before encoding so the camera worker can keep publishing frames.
fn read_resource(shared: &AppShared, params: &Value) -> Result<Value, Value> {
    let uri = params["uri"].as_str().filter(|s| !s.is_empty())
        .ok_or_else(|| json!({"code": -32602, "message": "Expected a resource URI"}))?;
    let unavailable = || json!({"code": -32002, "message": "Resource unavailable", "data": {"uri": uri}});
    let state = shared.read().map_err(|_| json!({"code": -32603, "message": "State unavailable"}))?;
    match uri {
        "openmv://info" => {
            let info = json!({
                "connected": state.connected,
                "device_page": state.board.name(),
                "maix_connected": state.maix.host.is_some(),
                "external_image_source": state.external_source,
                "port": state.port_name,
                "protocol": state.protocol_version,
                "firmware": state.firmware_version,
                "cached_frame": state.frame.as_ref().map(|f| json!({
                    "seq": f.seq, "ts_ms": f.ts_ms, "width": f.width, "height": f.height
                }))
            });
            Ok(json!({"uri": uri, "mimeType": "application/json", "text": info.to_string()}))
        }
        "openmv://frame/latest" => {
            let frame = state.frame.clone().ok_or_else(unavailable)?;
            drop(state);
            let jpeg = frame_to_jpeg(&frame, false, None)
                .map_err(|e| json!({"code": -32603, "message": e}))?;
            Ok(json!({"uri": uri, "mimeType": "image/jpeg", "blob": base64_encode(&jpeg)}))
        }
        _ => Err(unavailable()),
    }
}

fn mcp_tool_definitions(board: crate::workspace::Board) -> Value {
    let mut tools=json!([
        crate::lighting::definition(),
        {
            "name":"openmv_maixcam",
            "description":"Use the active GUI MaixCam SSH session. status is read-only. Other actions require session permission. preview or run replaces the current Lite script. Use lite_preview(img) to publish images. No automatic login.",
            "inputSchema":{"type":"object","required":["action"],"properties":{
                "action":{"type":"string","enum":["status","run","preview","stop"]},
                "script":{"type":"string","description":"MaixPy source for run"}
            }}
        },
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
            "description": "Control OpenMV lifecycle: stop script, soft-reboot (reset), self-heal reconnect (optional rerun), or toggle USB framebuffer streaming (stream_off measures true offline FPS).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["stop", "reset", "reconnect", "stream_on", "stream_off"] },
                    "rerun": { "type": "boolean", "description": "For action='reconnect', rerun last script after reconnecting", "default": false }
                }
            }
        },
        {
            "name": "openmv_run_file",
            "description": "Read a local Python file (e.g. E:\\main.py) and push it to OpenMV RAM, optionally performing a soft_reboot first to cleanly reload imported onboard modules.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Local file path to push" },
                    "soft_reboot": { "type": "boolean", "description": "Soft-reboot OpenMV before running to reload modules", "default": false }
                }
            }
        },
        {
            "name": "openmv_triggers",
            "description": "Configure log-pattern event-triggered frame capture (e.g. 'sent=NONE|no parts') to catch fleeting vision dropouts, list captured triggers, or fetch a triggered frame inline.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["config", "list", "get_image", "clear"] },
                    "pattern": { "type": "string", "description": "Pipe-separated log pattern for action='config'" },
                    "id": { "type": "integer", "description": "Trigger ID for action='get_image' (defaults to latest)" },
                    "grid": { "type": "boolean", "default": false }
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
        },
        {
            "name": "openmv_lab_batch",
            "description": "Sample LAB stats for multiple regions at once (e.g. target + background distractors) and compute each background region's overlap conflict ratio against the target's robust threshold.",
            "inputSchema": {
                "type": "object",
                "required": ["regions"],
                "properties": {
                    "regions": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["x", "y", "w", "h"],
                            "properties": {
                                "name": { "type": "string" },
                                "role": { "type": "string", "enum": ["target", "background"] },
                                "x": { "type": "integer" },
                                "y": { "type": "integer" },
                                "w": { "type": "integer" },
                                "h": { "type": "integer" },
                                "trim": { "type": "number", "default": 0 }
                            }
                        }
                    }
                }
            }
        },
        {
            "name": "openmv_mask_blobs",
            "description": "PC-side OpenMV find_blobs() simulator (8-connected components). Returns detected blobs (x,y,w,h,cx,cy,pixels,density), noise count, and an inline annotated image with bounding boxes — zero camera rerun needed.",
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
                    "min_pixels": { "type": "integer", "default": 20 },
                    "min_area": { "type": "integer", "default": 20 },
                    "max_blobs": { "type": "integer", "default": 16 },
                    "overlay": { "type": "boolean", "default": true },
                    "boxes": { "type": "boolean", "default": true },
                    "grid": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "openmv_test_script",
            "description": "Smart closed-loop script test with early exit: pushes Python script, exits immediately when `expect` pattern appears in logs or when `fail` pattern (default Traceback|Error) occurs, and returns structured result + inline frame.",
            "inputSchema": {
                "type": "object",
                "required": ["script"],
                "properties": {
                    "script": { "type": "string" },
                    "expect": { "type": "string", "description": "Pipe-separated expected log tokens (e.g. 'FPS:|BLOB:')" },
                    "fail": { "type": "string", "description": "Pipe-separated failure tokens (default 'Traceback|Error|SyntaxError|MemoryError')" },
                    "timeout_ms": { "type": "integer", "default": 3000 },
                    "capture_frame": { "type": "boolean", "default": true },
                    "grid": { "type": "boolean", "default": true },
                    "sync_editor": { "type": "boolean", "default": false }
                }
            }
        },
        {
            "name": "openmv_metrics",
            "description": "Compute quantitative image quality diagnostics: luma mean/std, overexposed/underexposed pixel ratios, Laplacian focus sharpness score, RGB means, inter-frame motion diff, and actionable warnings.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "openmv_fs",
            "description": "Read/write/list/delete files on OpenMV onboard Flash/SD card (e.g. inspect /main.py, write /thresholds.json, check free space).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "read", "write", "delete"] },
                    "path": { "type": "string", "description": "File or directory path (default '/' for list)" },
                    "content": { "type": "string", "description": "UTF-8 file content for action='write'" },
                    "content_b64": { "type": "string", "description": "Optional base64 content for binary action='write'" },
                    "max_bytes": { "type": "integer", "default": 65536 }
                }
            }
        },
        {
            "name": "openmv_editor",
            "description": "Read or update the built-in Python code editor in VisionLink GUI for seamless human + AI co-editing.",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["get", "set"] },
                    "code": { "type": "string", "description": "New Python code when action='set'" },
                    "run": { "type": "boolean", "description": "Immediately push and run after updating editor", "default": false }
                }
            }
        },
        {
            "name": "openmv_device_info",
            "description": "Inspect connected OpenMV protocol/firmware version, recommended API (`csi` for v5+ vs `sensor` for v4.x), and optionally probe board model, MicroPython version, free RAM (`gc.mem_free`), and available modules.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "probe": { "type": "boolean", "description": "Run a brief MicroPython probe to query board hardware and free RAM", "default": false }
                }
            }
        },
        {
            "name": "openmv_auto_lab",
            "description": "Automatically compute an optimal LAB threshold for a target ROI while suppressing one or more background distractor ROIs, returning target_recall and background_fp_ratio. Set history_frames for fixed-ROI sampled pixel validation and Python code. Cached frames may predate reconnects.",
            "inputSchema": {
                "type": "object",
                "required": ["target"],
                "properties": {
                    "target": {
                        "type": "object",
                        "required": ["x", "y", "w", "h"],
                        "properties": {
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "w": { "type": "integer" },
                            "h": { "type": "integer" }
                        }
                    },
                    "backgrounds": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["x", "y", "w", "h"],
                            "properties": {
                                "x": { "type": "integer" },
                                "y": { "type": "integer" },
                                "w": { "type": "integer" },
                                "h": { "type": "integer" }
                            }
                        }
                    },
                    "history_frames": { "type": "integer", "minimum": 2, "maximum": 240, "description": "Use up to N recent frames with stationary target and background ROIs. Omit for single-frame mode." },
                    "min_recall": { "type": "number", "default": 0.85 }
                }
            }
        },
        {
            "name": "openmv_diff",
            "description": "Anchor a baseline frame (`action='anchor'`) or compare current live frame against the anchored frame (`action='compare'`), returning quantitative metric deltas and an inline Before/After side-by-side image.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["anchor", "compare"], "default": "compare" },
                    "label": { "type": "string", "default": "before" },
                    "grid": { "type": "boolean", "default": false }
                }
            }
        }
    ]);
    tools.as_array_mut().unwrap().retain(|t| board.supports(t["name"].as_str().unwrap_or("")));
    tools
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
    if !shared.read().is_ok_and(|st|st.board.supports(name)){
        return tool_text(json!({"error":"Tool unavailable on this device page"}),true);
    }
    match name {
        "openmv_maixcam" => match crate::maix::tool(shared, args) {
            Ok(data) => tool_text(data, false),
            Err(error) => tool_text(json!({"error":error}), true),
        },
        "openmv_lighting_lab" => match crate::lighting::run(shared, args) {
            Ok(data) => tool_text(data, false),
            Err(error) => tool_text(json!({"error":error}), true),
        },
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
            let rerun = args.get("rerun").and_then(|v| v.as_bool()).unwrap_or(false);
            let cmd = match action {
                "reset" => WorkerCommand::ResetDevice,
                "reconnect" => WorkerCommand::Reconnect { rerun_last: rerun },
                "stream_on" => WorkerCommand::SetFbEnabled(true),
                "stream_off" => WorkerCommand::SetFbEnabled(false),
                _ => WorkerCommand::StopScript,
            };
            match cmd_tx.send(cmd) {
                Ok(()) => tool_text(json!({ "ok": true, "action": action }), false),
                Err(e) => tool_text(json!({ "error": format!("{e}") }), true),
            }
        }

        "openmv_run_file" => {
            let Some(path) = args.get("path").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                return tool_text(json!({ "error": "missing required parameter: path" }), true);
            };
            let soft_reboot = args.get("soft_reboot").and_then(|v| v.as_bool()).unwrap_or(false);
            let script = match std::fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) => return tool_text(json!({ "error": format!("read failed: {e}") }), true),
            };
            let bytes = script.len();
            match exec_script_with_options(shared, cmd_tx, script, soft_reboot) {
                Ok(()) => tool_text(json!({ "ok": true, "path": path, "bytes": bytes, "soft_reboot": soft_reboot }), false),
                Err(e) => tool_text(json!({ "error": e }), true),
            }
        }

        "openmv_triggers" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("list");
            match action {
                "config" => {
                    let pat = args
                        .get("pattern")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_owned())
                        .unwrap_or_default();
                    let active = match shared.write() {
                        Ok(mut st) => {
                            st.trigger_pattern = if pat.is_empty() { None } else { Some(pat) };
                            st.trigger_pattern.clone()
                        }
                        Err(_) => return tool_text(json!({ "error": "state lock poisoned" }), true),
                    };
                    tool_text(json!({ "ok": true, "pattern": active }), false)
                }
                "clear" => {
                    if let Ok(mut st) = shared.write() {
                        st.triggered_frames.clear();
                    }
                    tool_text(json!({ "ok": true, "cleared": true }), false)
                }
                "get_image" => {
                    let id_opt = args.get("id").and_then(|v| v.as_u64());
                    let grid = args.get("grid").and_then(|v| v.as_bool()).unwrap_or(false);
                    let cap_opt = shared.read().ok().and_then(|st| {
                        if let Some(id) = id_opt {
                            st.triggered_frames.iter().find(|t| t.id == id).cloned()
                        } else {
                            st.triggered_frames.back().cloned()
                        }
                    });
                    let Some(cap) = cap_opt else {
                        return tool_text(json!({ "error": "no matching triggered frame" }), true);
                    };
                    let jpeg = match frame_to_jpeg(&cap.frame, grid, None) {
                        Ok(b) => b,
                        Err(e) => return tool_text(json!({ "error": e }), true),
                    };
                    let path = save_trigger_snapshot(cap.id, &jpeg).ok();
                    tool_text_and_image(
                        json!({
                            "id": cap.id,
                            "ts_ms": cap.ts_ms,
                            "ts": cap.ts,
                            "matched_line": cap.matched_line,
                            "luma": cap.frame.mean_luma(),
                            "recent_logs": cap.recent_logs,
                            "path": path,
                        }),
                        &jpeg,
                    )
                }
                _ => {
                    let Ok(st) = shared.read() else {
                        return tool_text(json!({ "error": "state lock poisoned" }), true);
                    };
                    let items: Vec<Value> = st
                        .triggered_frames
                        .iter()
                        .map(|t| {
                            json!({
                                "id": t.id,
                                "ts_ms": t.ts_ms,
                                "ts": t.ts,
                                "matched_line": t.matched_line,
                                "luma": t.frame.mean_luma(),
                                "recent_logs": t.recent_logs,
                            })
                        })
                        .collect();
                    tool_text(
                        json!({ "pattern": st.trigger_pattern, "count": items.len(), "triggers": items }),
                        false,
                    )
                }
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

        "openmv_lab_batch" => {
            let Some(frame) = shared.read().ok().and_then(|st| st.frame.clone()) else {
                return tool_text(json!({ "error": "no frame available" }), true);
            };
            let Some(raw_regions) = args.get("regions") else {
                return tool_text(json!({ "error": "missing required parameter: regions" }), true);
            };
            let regions: Vec<LabBatchRegion> = match serde_json::from_value(raw_regions.clone()) {
                Ok(r) => r,
                Err(e) => return tool_text(json!({ "error": format!("invalid regions: {e}") }), true),
            };
            let results = compute_batch_lab_regions(&frame.rgb, frame.width, frame.height, &regions);
            tool_text(
                json!({
                    "width": frame.width,
                    "height": frame.height,
                    "results": results,
                }),
                false,
            )
        }

        "openmv_mask_blobs" => {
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
            let min_pixels = args.get("min_pixels").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
            let min_area = args.get("min_area").and_then(|v| v.as_u64()).unwrap_or(20) as u32;
            let max_blobs = args.get("max_blobs").and_then(|v| v.as_u64()).unwrap_or(16).clamp(1, 100) as usize;
            let overlay = args.get("overlay").and_then(|v| v.as_bool()).unwrap_or(true);
            let boxes = args.get("boxes").and_then(|v| v.as_bool()).unwrap_or(true);
            let grid = args.get("grid").and_then(|v| v.as_bool()).unwrap_or(false);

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
                Err(e) => return tool_text(json!({ "error": e }), true),
            };
            let path = save_blobs_snapshot(&jpeg).ok();
            tool_text_and_image(json!({ "path": path, "summary": summary }), &jpeg)
        }

        "openmv_test_script" => {
            let Some(script) = args.get("script").and_then(|v| v.as_str()) else {
                return tool_text(json!({ "error": "missing required parameter: script" }), true);
            };
            let expect = args.get("expect").and_then(|v| v.as_str());
            let fail = args.get("fail").and_then(|v| v.as_str());
            let timeout_ms = args.get("timeout_ms").and_then(|v| v.as_u64()).unwrap_or(3000);
            let capture_frame = args.get("capture_frame").and_then(|v| v.as_bool()).unwrap_or(true);
            let grid = args.get("grid").and_then(|v| v.as_bool()).unwrap_or(true);
            let sync_editor = args.get("sync_editor").and_then(|v| v.as_bool()).unwrap_or(false);

            match run_test_script_closed_loop(
                shared,
                cmd_tx,
                script.to_owned(),
                expect,
                fail,
                timeout_ms,
                capture_frame,
                grid,
                sync_editor,
            ) {
                Ok((outcome, Some(jpeg))) => tool_text_and_image(json!(outcome), &jpeg),
                Ok((outcome, None)) => tool_text(json!(outcome), !outcome.passed),
                Err(e) => tool_text(json!({ "error": e }), true),
            }
        }

        "openmv_metrics" => {
            let (frame_opt, prev_opt) = match shared.read() {
                Ok(st) => (st.frame.clone(), st.prev_frame.clone()),
                Err(_) => return tool_text(json!({ "error": "state lock poisoned" }), true),
            };
            let Some(frame) = frame_opt else {
                return tool_text(json!({ "error": "no frame available" }), true);
            };
            let metrics = compute_image_metrics(&frame, prev_opt.as_deref());
            tool_text(json!(metrics), false)
        }

        "openmv_fs" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("list");
            let req_id = next_fs_req_id();
            match action {
                "list" => {
                    let dir = args.get("path").and_then(|v| v.as_str()).unwrap_or("/");
                    let probe = build_fs_list_script(dir, req_id);
                    match run_fs_probe(shared, cmd_tx, probe, req_id, 3000) {
                        Ok(val) => tool_text(val, false),
                        Err(e) => tool_text(json!({ "error": e }), true),
                    }
                }
                "read" => {
                    let Some(path) = args.get("path").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                        return tool_text(json!({ "error": "missing required parameter: path" }), true);
                    };
                    let max_bytes = args.get("max_bytes").and_then(|v| v.as_u64()).unwrap_or(65_536).clamp(1, 262_144) as usize;
                    let probe = build_fs_read_script(path, max_bytes, req_id);
                    match run_fs_probe(shared, cmd_tx, probe, req_id, 4000) {
                        Ok(mut val) => {
                            if let Some(b64) = val.get("content_b64").and_then(|v| v.as_str()) {
                                if let Ok(bytes) = base64_decode(b64) {
                                    if let Ok(text) = String::from_utf8(bytes) {
                                        if let Some(obj) = val.as_object_mut() {
                                            obj.insert("content".to_owned(), Value::String(text));
                                        }
                                    }
                                }
                            }
                            tool_text(val, false)
                        }
                        Err(e) => tool_text(json!({ "error": e }), true),
                    }
                }
                "write" => {
                    let Some(path) = args.get("path").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                        return tool_text(json!({ "error": "missing required parameter: path" }), true);
                    };
                    let data = if let Some(b64) = args.get("content_b64").and_then(|v| v.as_str()) {
                        match base64_decode(b64) {
                            Ok(b) => b,
                            Err(e) => return tool_text(json!({ "error": e }), true),
                        }
                    } else if let Some(text) = args.get("content").and_then(|v| v.as_str()) {
                        text.as_bytes().to_vec()
                    } else {
                        return tool_text(json!({ "error": "provide `content` or `content_b64`" }), true);
                    };
                    let probe = build_fs_write_script(path, &data, req_id);
                    match run_fs_probe(shared, cmd_tx, probe, req_id, 5000) {
                        Ok(val) => tool_text(val, false),
                        Err(e) => tool_text(json!({ "error": e }), true),
                    }
                }
                "delete" => {
                    let Some(path) = args.get("path").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                        return tool_text(json!({ "error": "missing required parameter: path" }), true);
                    };
                    let probe = build_fs_delete_script(path, req_id);
                    match run_fs_probe(shared, cmd_tx, probe, req_id, 3000) {
                        Ok(val) => tool_text(val, false),
                        Err(e) => tool_text(json!({ "error": e }), true),
                    }
                }
                _ => tool_text(json!({ "error": format!("unknown fs action: {action}") }), true),
            }
        }

        "openmv_editor" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("get");
            match action {
                "get" => match shared.read() {
                    Ok(st) => tool_text(
                        json!({
                            "file": st.editor_file,
                            "revision": st.editor_revision,
                            "lines": st.editor_code.lines().count(),
                            "code": st.editor_code,
                        }),
                        false,
                    ),
                    Err(_) => tool_text(json!({ "error": "state lock poisoned" }), true),
                },
                "set" => {
                    let Some(code) = args.get("code").and_then(|v| v.as_str()) else {
                        return tool_text(json!({ "error": "missing required parameter: code" }), true);
                    };
                    let run_now = args.get("run").and_then(|v| v.as_bool()).unwrap_or(false);
                    let rev = match shared.write() {
                        Ok(mut st) => {
                            st.editor_code = code.to_owned();
                            st.editor_revision = st.editor_revision.wrapping_add(1);
                            st.push_system_log(format!(
                                "[协同] AI 已更新内置编辑器代码 ({} 字节{})",
                                code.len(),
                                if run_now { ", 立即推送运行" } else { "" }
                            ));
                            st.editor_revision
                        }
                        Err(_) => return tool_text(json!({ "error": "state lock poisoned" }), true),
                    };
                    if run_now {
                        if let Err(e) = cmd_tx.send(WorkerCommand::ExecScript {
                            script: code.to_owned(),
                        }) {
                            return tool_text(json!({ "error": format!("{e}") }), true);
                        }
                    }
                    tool_text(json!({ "ok": true, "revision": rev, "ran": run_now }), false)
                }
                _ => tool_text(json!({ "error": format!("unknown editor action: {action}") }), true),
            }
        }

        "openmv_device_info" => {
            let probe = args.get("probe").and_then(|v| v.as_bool()).unwrap_or(false);
            match build_device_info_json(shared, cmd_tx, probe) {
                Ok(val) => tool_text(val, false),
                Err(e) => tool_text(json!({ "error": e }), true),
            }
        }

        "openmv_auto_lab" => {
            if let Some(n) = args.get("history_frames") {
                let result = (|| -> Result<crate::history_lab::Report, String> {
                    let count = n.as_u64().filter(|v| (2..=240).contains(v))
                        .ok_or("history_frames must be an integer from 2 to 240")? as usize;
                    let target = serde_json::from_value(args["target"].clone())
                        .map_err(|e| format!("invalid target: {e}"))?;
                    let backgrounds: Vec<LabBatchRegion> = serde_json::from_value(
                        args.get("backgrounds").cloned().unwrap_or_else(|| json!([]))
                    ).map_err(|e| format!("invalid backgrounds: {e}"))?;
                    let min = match args.get("min_recall") {
                        Some(v) => v.as_f64().ok_or("invalid min_recall")? as f32,
                        None => 0.85,
                    };
                    let frames: Vec<_> = {
                        let st = shared.read().map_err(|_| "state unavailable")?;
                        let history = &st.frame_history;
                        history.iter().skip(history.len().saturating_sub(count)).cloned().collect()
                    };
                    crate::history_lab::optimize(&frames, &target, &backgrounds, min, None)
                })();
                return match result {
                    Ok(report) => tool_text(json!(report), false),
                    Err(error) => tool_text(json!({"error": error}), true),
                };
            }
            let Some(frame) = shared.read().ok().and_then(|st| st.frame.clone()) else {
                return tool_text(json!({ "error": "no frame available" }), true);
            };
            let Some(raw_target) = args.get("target") else {
                return tool_text(json!({ "error": "missing required parameter: target" }), true);
            };
            let target: LabBatchRegion = match serde_json::from_value(raw_target.clone()) {
                Ok(r) => r,
                Err(e) => return tool_text(json!({ "error": format!("invalid target: {e}") }), true),
            };
            let backgrounds: Vec<LabBatchRegion> = args
                .get("backgrounds")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let min_recall = args
                .get("min_recall")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.85) as f32;
            match compute_auto_lab(
                &frame.rgb,
                frame.width,
                frame.height,
                &target,
                &backgrounds,
                min_recall,
            ) {
                Some(res) => tool_text(json!(res), false),
                None => tool_text(json!({ "error": "invalid target ROI" }), true),
            }
        }

        "openmv_diff" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("compare");
            let grid = args.get("grid").and_then(|v| v.as_bool()).unwrap_or(false);
            if action == "anchor" {
                let label = args
                    .get("label")
                    .and_then(|v| v.as_str())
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
                return match res {
                    Ok((seq, w, h)) => tool_text(
                        json!({ "ok": true, "action": "anchor", "label": label, "frame_seq": seq, "width": w, "height": h }),
                        false,
                    ),
                    Err(e) => tool_text(json!({ "error": e }), true),
                };
            }

            let (anchor_opt, current_opt, anchor_label) = match shared.read() {
                Ok(st) => (
                    st.anchor_frame.clone().or_else(|| st.prev_frame.clone()),
                    st.frame.clone(),
                    st.anchor_label.clone(),
                ),
                Err(_) => return tool_text(json!({ "error": "state lock poisoned" }), true),
            };
            let (Some(before), Some(after)) = (anchor_opt, current_opt) else {
                return tool_text(
                    json!({ "error": "need an anchored frame (action='anchor') and a live frame" }),
                    true,
                );
            };
            let (report, dw, dh, rgb) = match compare_before_after_frames(&before, &after, grid) {
                Ok(v) => v,
                Err(e) => return tool_text(json!({ "error": e }), true),
            };
            let jpeg = match encode_rgb_to_jpeg(&rgb, dw, dh, 86) {
                Ok(b) => b,
                Err(e) => return tool_text(json!({ "error": e }), true),
            };
            let path = save_diff_snapshot(&jpeg).ok();
            tool_text_and_image(
                json!({ "anchor_label": anchor_label, "width": dw, "height": dh, "path": path, "diff": report }),
                &jpeg,
            )
        }

        _ => tool_text(json!({ "error": format!("unknown tool: {name}") }), true),
    }
}

/// Stdio MCP bridge (`visionlink.exe --mcp [--http-port 18080]`):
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
                        "message": format!("Cannot reach visionlink GUI on 127.0.0.1:{http_port}: {err}. Please launch visionlink.exe first.")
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


#[cfg(test)]
mod resource_tests {
    use super::*;
    use crate::state::FrameData;

    #[test]
    fn resources_are_read_only_and_work_offline() {
        let shared = AppShared::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let request = |method: &str, params: Value| {
            let req = json!({"jsonrpc":"2.0", "id":7, "method":method, "params":params});
            let reply = handle_mcp_jsonrpc(&req.to_string(), &shared, &tx).unwrap();
            assert_eq!(reply["id"], 7);
            reply
        };
        assert_eq!(request("initialize", json!({}))["result"]["capabilities"]["resources"]["subscribe"], false);
        let list = request("resources/list", json!({}));
        assert_eq!(list["result"]["resources"].as_array().unwrap().len(), 2);
        let read = |uri: &str| request("resources/read", json!({"uri":uri}));
        assert_eq!(request("resources/read", json!({}))["error"]["code"], -32602);
        assert_eq!(read("openmv://unknown")["error"]["code"], -32002);
        assert_eq!(read("openmv://frame/latest")["error"]["code"], -32002);
        shared.write().unwrap().frame = Some(std::sync::Arc::new(FrameData {
            width: 1, height: 1, rgb: vec![255, 0, 0], jpeg: None,
            seq: 42, ts_ms: 123, log_cursor: 0,
        }));
        let data = read("openmv://info");
        let info: Value = serde_json::from_str(data["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(info["connected"], false);
        assert_eq!(info["cached_frame"]["seq"], 42);
        let image = read("openmv://frame/latest");
        let blob = image["result"]["contents"][0]["blob"].as_str().unwrap();
        let jpeg = base64_decode(blob).unwrap();
        assert_eq!(image::load_from_memory(&jpeg).unwrap().width(), 1);
        assert!(rx.try_recv().is_err());
    }
}
