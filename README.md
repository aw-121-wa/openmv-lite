# OpenMV Lite

**English** | [简体中文](README_CN.md)

[![Release](https://img.shields.io/github/v/release/aw-121-wa/openmv-lite?color=2ea44f)](https://github.com/aw-121-wa/openmv-lite/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Built%20with-Pure%20Rust-orange.svg)](https://www.rust-lang.org/)

[![M8ven Score](https://m8ven.ai/badge/mcp/aw-121-wa-openmv-lite-vnhuu3?v=e1eaa9259c48ba2ca18442cb2043ec83)](https://m8ven.ai/mcp/aw-121-wa-openmv-lite-vnhuu3?s=readme)

A lightweight (~7 MB single-file), low-latency **pure-Rust companion client for OpenMV cameras**, built with `eframe/egui`, `serialport`, `image`, and `tiny_http` (static CRT on Windows).

Designed as a fast field-debugging companion alongside the official OpenMV IDE, **OpenMV Lite** focuses on **AI-assisted vision tuning** and **robotics competition workflows** — featuring **21 native MCP tools**, **43 concurrent local HTTP endpoints**, PC-side `find_blobs()` simulation, background-suppressed Auto LAB, 240-frame time-machine replay synced with millisecond logs, and jumperless DFU firmware updates.

---

## Installation

Download from [Releases](https://github.com/aw-121-wa/openmv-lite/releases/latest) into a writable folder for settings and cached firmware.

- Windows x64 — run `openmv-lite-windows-x64.exe`.
- Linux x64 — run `chmod +x openmv-lite-linux-x64 && ./openmv-lite-linux-x64`. Check serial port permissions. On Ubuntu install `fonts-noto-cjk` for Chinese labels. Online firmware updates need `curl`, `dfu-util` and either `bsdtar` or `unzip`.
- macOS — choose `openmv-lite-macos-arm64` for Apple Silicon or `openmv-lite-macos-x64` for Intel. On Apple Silicon run `chmod +x openmv-lite-macos-arm64 && ./openmv-lite-macos-arm64`. Binaries are unnotarized. Run `brew install dfu-util` before updating firmware.

## Highlights (v0.4.1)

- **Windows Portable Executable (~7 MB)**: Pure Rust with `+crt-static` — no Qt, Python, OpenCV, or FFmpeg required. Download `openmv-lite-windows-x64.exe` and run.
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

## Native MCP Server (21 Tools for AI Agents)

OpenMV Lite speaks standard **MCP (Model Context Protocol) JSON-RPC 2.0** and returns live frames, masks, blob overlays, and diff images inline as `image/jpeg`:

- **Streamable HTTP MCP**: `http://127.0.0.1:18080/mcp`
- **Stdio MCP Bridge** (or click **`AI Connect -> Copy MCP Config`** in the top toolbar):
  ```json
  {
    "mcpServers": {
      "openmv-lite": {
        "command": "D:\\path\\to\\openmv-lite-windows-x64.exe",
        "args": ["--mcp", "--http-port", "18080"]
      }
    }
  }
  ```

**Available MCP Tools (21)**: `openmv_ports`, `openmv_connect`, `openmv_device_info`, `openmv_status`, `openmv_metrics`, `openmv_snapshot`, `openmv_burst`, `openmv_diff`, `openmv_triggers`, `openmv_get_lab`, `openmv_lab_batch`, `openmv_auto_lab`, `openmv_mask`, `openmv_mask_blobs`, `openmv_run_and_snap`, `openmv_run_file`, `openmv_test_script`, `openmv_control`, `openmv_deploy`, `openmv_fs`, `openmv_editor`.

---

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
