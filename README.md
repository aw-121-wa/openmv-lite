# OpenMV Lite

极简、低延迟、单文件（~5.5 MB）的 **OpenMV 原生 Windows 客户端**，使用纯 Rust（`eframe/egui` + `serialport` + `image` + `tiny_http`）编写，零外部运行库依赖，彻底替代笨重的官方 Qt IDE，并内置本地 HTTP API 供 **AI Agent（Antigravity / Claude Code / Cursor / Codex 等）** 直接看图、取 LAB 阈值、推代码和自动闭环调参。

## 核心特性

- **单文件零依赖**：纯 Rust 编译，静态链接 Windows CRT，无需安装 Qt / Python / OpenCV / FFmpeg，下载 `openmv-lite.exe` 双击即用。
- **双协议自动兼容**：
  - 原生支持 **OpenMV v5.0+ Protocol V2**（`0xD5AA` 帧头、CRC16/CRC32、多路 Channel、软重启自动重同步）；
  - 自动兼容 **OpenMV v4.x 旧版 USBDBG 协议**（`0x30` 6 字节指令头）。
- **三线程零阻塞架构**：
  1. **UI 主线程（egui）**：微软雅黑中文界面、OpenMV VID（`0x1209` / `0x37C5` / `0x0483`）自动置顶高亮、画面等比渲染。
  2. **USBDBG 后台线程（serialport）**：独占串口，支持 **拔线自动重连**（即使换口重分配 COM 号也能自动识别）。
  3. **本地 HTTP 服务线程（tiny_http）**：监听 `127.0.0.1:18080`，毫秒级向 AI Agent 暴露画面、日志与控制能力。
- **外置编辑器联动**：勾选 `[监听文件保存自动推送]`，在 **Zed / VS Code / Neovim** 中按 `Ctrl+S` 自动推送到 OpenMV 运行。
- **OpenMV LAB 实时取色器**：左键在画面上拖拽框选 ROI，实时按 sRGB → XYZ (D65) → CIE LAB 计算 `(L_min, L_max, A_min, A_max, B_min, B_max)`，支持一键复制。

---

## 内置本地 HTTP API（`http://127.0.0.1:18080`）

专为 AI Agent 自主视觉调试设计，任何支持终端/HTTP 的 AI 只需访问 `GET /` 即可自发现全部接口：

| 方法 | 路径 | 说明 |
| :--- | :--- | :--- |
| `GET` | `/` 或 `/api` | 自描述 JSON 接口文档与推荐 AI 调试流程 |
| `GET` | `/ports` | 列出可用串口（优先标出 OpenMV 设备） |
| `POST` | `/connect` | 自动连接第一个 OpenMV（或指定 `?port=COM8&baud=921600`） |
| `GET` | `/status` | 返回连接状态、串口号、FPS、分辨率、`roi_lab`、`log_cursor` 与最近 50 条日志 |
| `GET` | `/logs?since=<cursor>` | 获取指定游标之后的增量日志 |
| `POST` | `/logs/clear` | 清空日志缓冲并返回当前游标 |
| `GET` | `/frame.jpg` | 获取最新帧 JPEG（加 `?grid=1` 自动叠加像素坐标网格与刻度） |
| `POST` | `/snapshot` | 保存最新帧至同目录 `openmv_latest.jpg` 并返回绝对路径（支持 `?grid=1`） |
| `POST` | `/burst` | 多帧连拍拼图至 `openmv_burst.jpg`（`?count=3&interval_ms=300&grid=1`） |
| `GET` | `/lab` | 远程查询指定像素区域 LAB 阈值（`?x=..&y=..&w=..&h=..` 或 `?x0=..&y0=..&x1=..&y1=..`），同时返回精确阈值、`5%～95%` 抗噪 `robust_tuple`、均值与中位数 |
| `POST` | `/run` | 请求体为纯文本 Python 代码，自动先停止旧脚本再运行新脚本 |
| `POST` | `/run_and_snap` | **一键闭环**：推代码 → 等待 `?wait_ms=1000` → 截帧保存（支持 `&grid=1`）→ 返回 `new_logs`、FPS 与图片路径 |
| `POST` | `/stop` | 停止当前运行的脚本 |
| `POST` | `/reset` | 发送 `SYS_RESET` 软重启板子（配合自动重连 1～2 秒恢复） |

### 给 AI Agent 的一句话提示词

> 本机已运行 OpenMV 控制服务 `http://127.0.0.1:18080`，请先执行 `curl.exe -s http://127.0.0.1:18080/` 查看所有接口，然后直接按里面的流程连接 OpenMV、推代码、看带网格的图和查 LAB 阈值帮我调试。

---

## 从源码编译（Windows）

```powershell
cargo build --release
```

编译产物位于 `target\release\openmv-lite.exe`。

## License

[MIT](LICENSE)
