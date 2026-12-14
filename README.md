# OpenMV Lite

极简、低延迟、单文件（~6 MB）的 **OpenMV 原生 Windows 客户端**，使用纯 Rust（`eframe/egui` + `serialport` + `image` + `tiny_http`）静态编译，零外部运行库依赖，彻底替代笨重的 400MB+ 官方 Qt IDE，并内置 **HTTP API + 原生 MCP Server** 供 AI Agent（Antigravity / Claude Code / Cursor / Codex 等）直接看图、查 LAB 掩码、推代码、烧录 `main.py` 和全自动闭环调参。

## 核心特性（v0.2.0）

- **单文件零依赖**：纯 Rust 编译，静态链接 Windows CRT（`+crt-static`），无需 Qt / Python / OpenCV / FFmpeg，下载 `openmv-lite.exe` 双击即用。
- **双协议自动兼容**：
  - 原生支持 **OpenMV v5.0+ Protocol V2**（`0xD5AA` 帧头、CRC16/CRC32、多路 Channel、软重启自动重同步）；
  - 自动兼容 **OpenMV v4.x 旧版 USBDBG 协议**（`0x30` 6 字节指令头）。
- **内置 Python 语法高亮代码编辑器（可折叠）**：带行号、语法高亮、`Ctrl+S` 保存、内置示例模板；同时完美兼容 **Zed / VS Code / Neovim** 外置编辑器（外部保存自动同步到内置编辑器并自动推送到 OpenMV 运行）。
- **LAB 实时取色 + PC 端零重跑掩码预览**：
  - 左键拖拽框选 ROI 实时计算 `(L_min, L_max, A_min, A_max, B_min, B_max)`，支持一键复制；
  - 勾选 `[掩码预览]` 直接在 PC 端毫秒级预览**叠加/二值掩码图**与命中像素占比，无需重启 OpenMV 反复试阈值。
- **画面冻结 + 悬停像素显微镜**：按 **空格键** 冻住画面慢慢框选；鼠标悬停实时显示像素坐标 `(x, y)`、`RGB` 与 `LAB` 值。
- **一键固化写入板载 `/main.py`**：通过 `[写入 main.py]` 或 `POST /deploy` 直接将代码写入板载 Flash 并软复位，拔线脱机即跑。
- **一键采集视觉数据集**：按指定间隔（`100ms`～`1000ms`）自动连拍保存到 `dataset/session_<ts>/0001.jpg...`。
- **拔线自动重连 + 配置持久化 + 多实例支持**：记住上次串口、脚本路径与开关，启动自动秒连；支持 `--http-port 18081` 同时连接多块 OpenMV。

---

## 原生 MCP Server（推荐给 AI Agent）

`openmv-lite` 内置标准 **MCP (Model Context Protocol) JSON-RPC 2.0** 服务，提供 **10 个原生工具**（`openmv_snapshot`、`openmv_run_and_snap`、`openmv_mask`、`openmv_burst` 均直接内联返回 `image/jpeg` 图片）：

- **Streamable HTTP MCP**：`http://127.0.0.1:18080/mcp`
- **Stdio MCP 桥接**：
  ```json
  {
    "mcpServers": {
      "openmv-lite": {
        "command": "D:\\path\\to\\openmv-lite.exe",
        "args": ["--mcp"]
      }
    }
  }
  ```

---

## 内置本地 HTTP API（`http://127.0.0.1:18080`）

| 方法 | 路径 | 说明 |
| :--- | :--- | :--- |
| `GET` | `/` 或 `/api` | 自描述 JSON 接口清单 |
| `POST` | `/mcp` | 原生 MCP JSON-RPC 2.0 接口（10 个工具，内联返回图像） |
| `GET` | `/ports` | 列出可用串口（OpenMV VID 优先） |
| `POST` | `/connect` | 自动连接第一个 OpenMV（或指定 `?port=COM8&baud=921600`） |
| `GET` | `/status` | 连接状态、串口号、FPS、分辨率、`roi_lab`、数据集状态、`log_cursor` 与最近 50 条日志 |
| `GET` | `/logs?since=<cursor>` | 获取指定游标之后的增量日志 |
| `POST` | `/logs/clear` | 清空日志缓冲 |
| `GET` | `/frame.jpg` | 最新帧 JPEG（加 `?grid=1` 自动叠加像素坐标网格与刻度） |
| `POST` | `/snapshot` | 保存最新帧至 `openmv_latest.jpg` 并返回绝对路径（支持 `?grid=1`） |
| `POST` | `/burst` | 多帧连拍拼图至 `openmv_burst.jpg`（`?count=3&interval_ms=300&grid=1`） |
| `GET` | `/lab` | 远程查询像素区域 LAB 阈值（`?x=..&y=..&w=..&h=..` 或 `?x0..y1`），返回精确值 + `5%～95%` 抗噪 `robust_tuple` + 均值/中位数 |
| `GET` / `POST` | `/mask.jpg` / `/mask` | PC 端零重跑 LAB 掩码预览（`?l_min=..&b_max=..&overlay=1&grid=1`），返回命中率 `hit_ratio` |
| `POST` | `/run` | 停止旧脚本并在 RAM 中运行新 Python 代码 |
| `POST` | `/run_and_snap` | **一键闭环**：推代码 → 等待 `?wait_ms=1000` → 截帧保存（支持 `&grid=1`）→ 返回 `new_logs`、FPS 与图片路径 |
| `POST` | `/deploy` | 永久烧录脚本至板载 Flash `/main.py`（默认 `?reset=1` 自动复位） |
| `POST` | `/stop` | 停止当前脚本 |
| `POST` | `/reset` | 发送 `SYS_RESET` 软重启板子（配合自动重连 1～2 秒恢复） |
| `POST` | `/dataset/start` / `stop` | 启动/停止视觉数据集自动连拍采集（`?interval_ms=300`） |

### 多实例启动（多块 OpenMV）

```powershell
openmv-lite.exe --http-port 18081
```

## 从源码编译（Windows）

```powershell
cargo build --release
```

## License

[MIT](LICENSE)
