# VisionLink

**English** | [简体中文](README_CN.md)

[![Release](https://img.shields.io/github/v/release/aw-121-wa/openmv-lite?color=2ea44f)](https://github.com/aw-121-wa/openmv-lite/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Built%20with-Pure%20Rust-orange.svg)](https://www.rust-lang.org/)

[![M8ven Score](https://m8ven.ai/badge/mcp/aw-121-wa-openmv-lite-vnhuu3?v=e1eaa9259c48ba2ca18442cb2043ec83)](https://m8ven.ai/mcp/aw-121-wa-openmv-lite-vnhuu3?s=readme)

A lightweight (~7 MB single-file), low-latency **pure-Rust companion client for OpenMV, K230 and MaixCam**, built with `eframe/egui`, `serialport`, `image`, and `tiny_http` (static CRT on Windows).

Designed as a fast field-debugging companion alongside the official OpenMV IDE, **VisionLink** focuses on **AI-assisted vision tuning** and **robotics competition workflows** — featuring **23 native MCP tools**, **43 concurrent local HTTP endpoints**, PC-side `find_blobs()` simulation, background-suppressed Auto LAB, 240-frame time-machine replay synced with millisecond logs, and jumperless DFU firmware updates.

---

## Device workspaces

Each page has its own editor, history, logs and calibration data. Opening the page starts its local HTTP and MCP service. Active sessions continue in the background. The 23 tools span all pages. Each page exposes its own subset. Existing openmv_ tool names are retained.

| Device | Port | Scope |
|---|---:|---|
| OpenMV | 18080 | USB, scripts, frames and DFU |
| K230 | 18081 | MJPEG and offline images. Run snippets in CanMV IDE. |
| MaixCam | 18082 | SSH MaixPy scripts, logs and preview, optional MJPEG |

Use `--device openmv`, `--device k230` or `--device maixcam` to choose the initial page. The Windows beta packages preselect it by executable name. Older GitHub releases predate these workspaces.

## Installation

Download from [Releases](https://github.com/aw-121-wa/openmv-lite/releases/tag/v0.5.0-beta.1) into a writable folder for settings and cached firmware.

- Windows x64 — run `visionlink-windows-x64.exe`.
- Linux x64 — run `chmod +x visionlink-linux-x64 && ./visionlink-linux-x64`. Check serial port permissions. On Ubuntu install `fonts-noto-cjk` for Chinese labels. Online firmware updates need `curl`, `dfu-util` and either `bsdtar` or `unzip`.
- macOS — choose `visionlink-macos-arm64` for Apple Silicon or `visionlink-macos-x64` for Intel. On Apple Silicon run `chmod +x visionlink-macos-arm64 && ./visionlink-macos-arm64`. Binaries are unnotarized. Run `brew install dfu-util` before updating firmware.

## Highlights (v0.5.0-beta.1)

- **Windows Portable Executable (~7 MB)**: Pure Rust with `+crt-static` — no Qt, Python, OpenCV, or FFmpeg required. Download `visionlink-windows-x64.exe` and run.
- **Native OpenMV Protocol V2 & Legacy USBDBG Support**:
  - Full pure-Rust implementation of **OpenMV v5.0+ Protocol V2** (`0xD5AA` framing, CRC16/CRC32, multi-channel I/O, automatic resync on soft reboot / `NAK` / timeout) with automatic fallback to **v4.x USBDBG**;
  - **Seamless Single-USB Hot-Plug**: 400ms silent background auto-reconnect without modal popups or clearing existing logs/frames.
- **Fast PC-Side Vision Tuning (65536-Entry RGB565→LAB LUT)**:
  - **Interactive Auto LAB**: Left-drag a green target ROI (5%–95% outlier-trimmed by default), `Shift + Left-drag` red background distractor ROIs, then click **`Auto LAB`** to shrink thresholds and eliminate false positives;
  - **Zero-Rerun `find_blobs()` Simulation**: Live 6-slider LAB fine-tuning + 8-connected component bounding boxes, centroids, and noise counts right on the PC;
  - **One-Click Code Sync & Calibration**: Click **`Insert to Code`** to update `thresholds = [...]`, or single-click anywhere on the canvas to place a crosshair and copy `TARGET_PX = (x, y)`.
- **240-Frame Black-Box Time Machine + AVI-MJPEG Recorder**:
  - Press **`Space`** to freeze and scrub through the last 240 frames using **`←` / `→`**, automatically highlighting the exact serial log lines from that moment;
  - Pure-Rust **AVI-MJPEG** recording (`recordings/openmv_<ts>.avi`) with zero FFmpeg dependency.
- **Timestamped Logs, 60fps Serial Plotter & Event-Triggered Capture**:
  - Host-side millisecond timestamps `[HH:MM:SS.mmm]` on every log line + one-click log-to-disk recording;
  - Built-in 6-channel **Serial Plotter** (`key: val` or CSV numbers) for tuning PID loops;
  - **Event-Triggered Frame Capture**: Automatically snapshots fleeting vision dropouts when logs match a pattern (e.g. `sent=NONE|no parts`).
- **Debug vs. Competition Flash Isolation & True Offline FPS**:
  - Optional **`Strip Debug on Deploy`** automatically flips `DRAW_OVERLAY = True` / `DEBUG = True` to `False` when flashing `/main.py` while keeping RAM debugging untouched;
  - **`Logs Only`** mode disables USB framebuffer streaming (`fb_enable(false)`) so you can measure near-offline FPS over USB.
- **Jumperless Online DFU Firmware Updater**:
  - Software-jumps into DFU via `SYS_BOOT (0x11)`, on Windows auto-caches official `dfu-util.exe` (173 KB), optionally pulls the latest official OpenMV GitHub Release (`OPENMV4P` / `OPENMV4`), flashes, reboots, and auto-reconnects.
- **Built-in Python Editor, Templates & Onboard File Manager**:
  - Syntax-highlighted editor with bidirectional human + AI co-editing (`/editor`), ready-to-run templates (Blob+UART, AprilTag, Line Regression), and a visual Flash/SD file manager.

---

## Native MCP Server (23 Tools for AI Agents)

VisionLink speaks standard **MCP (Model Context Protocol) JSON-RPC 2.0** and returns live frames, masks, blob overlays, and diff images inline as `image/jpeg`:

Development builds support `resources/list` and `resources/read` for `openmv://info` and `openmv://frame/latest`. The last cached JPEG can survive a disconnect. Check the connection and frame timestamp before using it. [Comparison and examples (Chinese)](MCP_COMPARISON.md)

- **Streamable HTTP MCP**: `http://127.0.0.1:18080/mcp`
- **Stdio MCP Bridge** (or click **`AI Connect -> Copy MCP Config`** in the top toolbar):
  ```json
  {
    "mcpServers": {
      "visionlink": {
        "command": "D:\\path\\to\\visionlink-windows-x64.exe",
        "args": ["--mcp", "--http-port", "18080"]
      }
    }
  }
  ```

**Available MCP Tools (23)**: `openmv_ports`, `openmv_connect`, `openmv_device_info`, `openmv_status`, `openmv_metrics`, `openmv_snapshot`, `openmv_burst`, `openmv_diff`, `openmv_triggers`, `openmv_get_lab`, `openmv_lab_batch`, `openmv_auto_lab`, `openmv_lighting_lab`, `openmv_maixcam`, `openmv_mask`, `openmv_mask_blobs`, `openmv_run_and_snap`, `openmv_run_file`, `openmv_test_script`, `openmv_control`, `openmv_deploy`, `openmv_fs`, `openmv_editor`.

---

## MaixCam SSH (experimental)

With system OpenSSH installed, open **MaixCam** and confirm the USB network or Wi-Fi IPv4 address against the device settings. Verify the host key and authenticate with SSH. Key-based login is recommended if no console prompt appears. The board needs python3 with MaixPy. Run the built-in [preview template](examples/maixcam_live.py) or call `lite_preview(img)` inside your script. The session sends JPEG frames and logs over SSH. Only VisionLink-launched scripts are stopped. The panel can create and read .py files under ~/openmv-lite without overwriting existing files.

Use `openmv_maixcam` with action `status`. Enable session control only for trusted local MCP callers. The `preview`, `run` (with `script`) and `stop` actions queue commands as the SSH user. Check logs for execution results. Three 320×240 frames were verified on MaixCam 1. If Launcher owns the camera, use the GUI opt-in to temporarily exit it. Restarting its daemon can launch the configured startup app. Exit that app on the device to return to the desktop.

## MaixCam and K230 image input (development build)

Open **图像源** to load JPG/PNG files or connect to a trusted LAN HTTP MJPEG stream. Run the [MaixPy example](examples/maixcam_stream.py) for MaixCam at `http://IP:8000/stream`, or use a K230 CanMV MJPEG server. Use numeric IPs and explicit ports. Only the GUI opens sources. MCP reads cached frames. These sources support visual analysis, not USB control or firmware updates. [Testing guide in Chinese](examples/TESTING_CN.md)

## Lighting and venue calibration (development build)

Freeze with Space, select one target color and Shift-drag confusing backgrounds. Open **多场地 LAB**, name the venue and save the green and red selections separately. Repeat with real shadows and strong light. The app stores up to 64 RGB grids (16×16) in `lighting-<port>.json` beside the executable, one target color per port.

At a new venue, mark both target and background samples **仅验证** to exclude them from fitting. Click **联合优化** for up to six LAB boxes. Inspect the minimum target and maximum background pixel fractions under real light and nine RGB simulations. Check the combined mask before copying the Python snippet for an existing RGB565 image `img`. Adjust blob size and merge settings on hardware. Simulations cannot reproduce camera auto-exposure or white balance.

Call `openmv_lighting_lab` once per argument object below. Capture reads the latest cached frame independently of GUI freeze. Optionally pass `seq` to reject a changed frame or `validation:true` to hold out the sample. Use `action=test` with the returned `thresholds` array to retest unchanged thresholds. Use `action=remove` with a sample `id` to delete it. No code is deployed.

```jsonl
{"action":"capture","scene":"A","role":"target","roi":{"x":40,"y":30,"w":24,"h":20}}
{"action":"capture","scene":"A","role":"background","roi":{"x":100,"y":30,"w":24,"h":20}}
{"action":"list"}
{"action":"optimize","max_groups":4}
```

## History LAB (development build)

Keep the target stationary. Freeze with Space, drag a tight target box, Shift-drag separate background boxes, then click **历史 LAB**. Compare validation passes before applying. The window can jump to a failing frame or copy a Python snippet for an existing RGB565 image named `img`.

For MCP, call `openmv_auto_lab` with the following arguments. Omit `history_frames` for the original single-frame mode.

```json
{"target":{"x":40,"y":30,"w":24,"h":20},"backgrounds":[{"x":100,"y":30,"w":24,"h":20}],"history_frames":240,"min_recall":0.85}
```

The GUI analyzes frozen history against the displayed threshold. MCP uses the latest available 2–240 cached frames and a latest-frame baseline (2% tail trim per channel). Starting with the newest frame, alternating frames train and validate the threshold. A pass requires at least 85% target hits by default and at most 5% background hits when labeled. These are sampled pixel ratios, not object accuracy. Target motion or reconnects can invalidate the labels. No script is sent.

## Local HTTP API (`http://127.0.0.1:18080`)

Query `GET http://127.0.0.1:18080/` for the complete self-describing JSON manifest of all 43 endpoints:

| Category | Endpoints | Description |
| :--- | :--- | :--- |
| **Connection & Device** | `GET /ports`, `POST /connect`, `POST /reconnect?rerun=1`, `POST /stream?enable=0\|1`, `GET /device?probe=1` | Port discovery, self-healing reconnect, USB stream toggle, firmware & RAM introspection |
| **Execution & Deploy** | `POST /run`, `POST /run_file`, `POST /run_and_snap`, `POST /test_script`, `POST /deploy`, `POST /stop`, `POST /reset` | Auto-detects JSON or raw Python, run local `.py` files, `soft_reboot=1` module reload, early-exit testing, Flash `/main.py` |
| **Vision & Diagnostics** | `GET /frame.jpg?grid=1`, `POST /snapshot`, `POST /burst`, `POST /diff`, `GET /metrics` | Coordinate grid overlay, context-rich snapshots (`ts`/`fps`/`luma`/`recent_logs`), burst stitch, Before/After diff, exposure/focus metrics |
| **LAB & Blob Sim** | `GET /lab`, `POST /lab/batch`, `POST /lab/auto`, `GET/POST /mask(.jpg)`, `POST/GET /mask/blobs(.jpg)` | Robust LAB stats, background conflict analysis, auto-shrunk thresholds, PC-side 8-connected `find_blobs()` simulator |
| **Logs & Triggers** | `GET /logs?since=&tail=&grep=&timestamps=1`, `POST /logs/record`, `POST /triggers/config`, `GET /triggers`, `GET /triggers/image?id=` | Millisecond-timestamped filtered logs, disk recording, event-triggered 12-frame ring capture |
| **Files & Firmware** | `GET/POST /fs/{list,read,write,delete}`, `GET/POST /editor`, `POST /firmware/update`, `POST /dataset/{start,stop}` | Onboard Flash/SD access, editor co-editing, jumperless DFU updates, dataset capture |

---

## Building from Source (Windows)

```powershell
cargo build --release
```

Run multiple cameras simultaneously with `--http-port 18081`.

## Acknowledgements

Built with deep appreciation for the [OpenMV](https://github.com/openmv/openmv) project and its Protocol V2 specification.

## License

[MIT](LICENSE)
