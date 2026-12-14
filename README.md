# OpenMV Lite

极简、低延迟、单文件（~6.9 MB）的 **AI-First OpenMV 原生 Windows 客户端**，使用纯 Rust（`eframe/egui` + `serialport` + `image` + `tiny_http`）静态编译，零外部运行库依赖，彻底替代笨重的 400MB+ 官方 Qt IDE，并内置 **37 个并发 HTTP API + 19 个原生 MCP 工具**，让 AI Agent（Antigravity / Claude Code / Cursor / Codex 等）直接看图、自动算 LAB 阈值、本地仿真 `find_blobs`、智能早停测试脚本、读写板载 Flash、免跳线一键升级固件！

---

## 核心特性（v0.3.0）

- **单文件零依赖**：纯 Rust 编译，静态链接 Windows CRT（`+crt-static`），无需 Qt / Python / OpenCV / FFmpeg，下载 `openmv-lite.exe` 双击即用。
- **双协议自动兼容 + 极致性能**：
  - 原生支持 **OpenMV v5.0+ Protocol V2**（`0xD5AA` 帧头、CRC16/CRC32、多路 Channel、软重启自动重同步）与 **v4.x 旧版 USBDBG 协议**；
  - **65536 项 RGB565→LAB 查找表**（O(1) 零浮点运算，实时 VGA 掩码与连通域仿真丝滑不掉帧）；
  - **后台异步串口扫描 + 多线程并发 HTTP 服务**，UI 主线程 0 阻塞。
- **交互式 LAB 调参 + 背景抑制 Auto LAB + 本地 `find_blobs` 仿真**：
  - **左键拖拽绿框选目标**（默认 `5%～95%` 抗噪 `robust_lab`，可切换极值），**`Shift + 左键` 红框选背景干扰 → 一键 `✨ Auto LAB`** 自动收缩边界剔除背景误检；
  - 开启 `[掩码预览]` 支持 **6 滑块实时微调** + **`[仿真画框]`** 实时在 PC 端渲染 8-连通色块检测框、质心十字与噪点数，无需反复重跑板子；
  - 一键 **`[填入代码]`** 自动替换/插入内置编辑器里的 `thresholds = [...]`。
- **120 帧黑匣子时光机 + 纯 Rust AVI-MJPEG 录像**：
  - 按 **空格键** 冻结画面并开启 **120 帧环形时光机回放**，可拖动时间轴逐帧倒带复盘并直接取 LAB 阈值；
  - 一键 **`🔴 录像`**（零 FFmpeg 依赖）直接输出标准 `.avi` 到 `recordings/` 目录。
- **串口日志波形绘图仪（Serial Plotter）**：
  - 底部面板一键切换 `串口日志` / `📈 波形图`，自动解析 `print("err:", x, "out:", y)` 或逗号分隔数字（最多 6 通道），60fps 实时多色折线图，调云台/巡线 PID 利器。
- **内置 Python 代码编辑器 + 模板库 + 板载文件可视化管理器**：
  - 语法高亮、行号、`Ctrl+S` 保存、人机+AI 双向实时协同（`GET/POST /editor`）、内置电赛常用模板（色块+UART 封包、AprilTag、黑线巡线线性回归）；
  - **`📁 板载文件`** 可视化管理板载 Flash/SD（浏览、查看剩余空间、打开到编辑器、上传、删除）。
- **免跳线一键在线更新固件（`⬆ 更新固件 ▾`）**：
  - 自动下载缓存官方 `dfu-util.exe`（仅 173 KB）+ 一键拉取 GitHub 最新稳定版/开发版官方固件 → 自动发 `SYS_BOOT` 免跳线进 DFU → 流式刷写 → 自动重启并重连。
- **零门槛 AI 接入**：顶部 **`AI 接入 ▾`** 菜单一键复制带当前 exe 路径的 MCP JSON 配置或 HTTP 接管提示词。

---

## 原生 MCP Server（19 个工具，推荐给 AI Agent）

`openmv-lite` 内置标准 **MCP (Model Context Protocol) JSON-RPC 2.0** 服务，图像类工具均直接内联返回 `image/jpeg`：

- **Streamable HTTP MCP**：`http://127.0.0.1:18080/mcp`
- **Stdio MCP 桥接**（可直接从界面顶部 `AI 接入 ▾ -> 复制 MCP 配置` 一键生成）：
  ```json
  {
    "mcpServers": {
      "openmv-lite": {
        "command": "D:\\path\\to\\openmv-lite.exe",
        "args": ["--mcp", "--http-port", "18080"]
      }
    }
  }
  ```

**19 个内置 MCP 工具**：`openmv_ports`、`openmv_connect`、`openmv_device_info`、`openmv_status`、`openmv_metrics`、`openmv_snapshot`、`openmv_burst`、`openmv_diff`、`openmv_get_lab`、`openmv_lab_batch`、`openmv_auto_lab`、`openmv_mask`、`openmv_mask_blobs`、`openmv_run_and_snap`、`openmv_test_script`、`openmv_control`、`openmv_deploy`、`openmv_fs`、`openmv_editor`。

---

## 内置本地 HTTP API（`http://127.0.0.1:18080`）

| 方法 | 路径 | 说明 |
| :--- | :--- | :--- |
| `GET` | `/` 或 `/api` | 自描述 JSON 接口清单（全部 37 个接口） |
| `POST` | `/mcp` | 原生 MCP JSON-RPC 2.0 接口（19 个工具，内联返回图像） |
| `GET` | `/ports` | 列出可用串口（OpenMV VID 优先） |
| `POST` | `/connect` | 自动连接第一个 OpenMV（或 `?port=COM8&baud=921600`） |
| `GET` | `/device` | 协议/固件版本、推荐 API（v5 `csi` vs v4 `sensor`），`?probe=1` 查板子型号与 `gc.mem_free()` |
| `GET` | `/status` | 连接状态、串口号、FPS、分辨率、`roi_lab`、数据集状态、`log_cursor` 与最近 50 条日志 |
| `GET` | `/metrics` | 图像质量诊断：亮度均值/标准差、过曝/欠曝占比、Laplacian 清晰度分、运动差与自动警告 |
| `GET` | `/logs?since=<cursor>` | 获取指定游标之后的增量日志（`POST /logs/clear` 清空） |
| `GET` | `/frame.jpg` | 最新帧 JPEG（`?grid=1` 叠加像素坐标网格与刻度） |
| `POST` | `/snapshot` | 保存最新帧至 `openmv_latest.jpg` 并返回绝对路径（支持 `?grid=1`） |
| `POST` | `/burst` | 多帧连拍拼图至 `openmv_burst.jpg`（`?count=3&interval_ms=300&grid=1`） |
| `POST` / `GET` | `/diff` / `/diff.jpg` | 锚定基准帧（`action="anchor"`）或输出 Before/After 左右对比图 + 量化指标差值 |
| `GET` | `/lab` | 远程查询像素区域 LAB（精确值 + `5%～95%` 抗噪 `robust_tuple` + 均值/中位数） |
| `POST` | `/lab/batch` | 多区域批量 LAB 采样 + 与目标阈值的背景冲突率 |
| `POST` | `/lab/auto` | 背景抑制自动寻优：自动收缩 L/A/B 边界输出高召回低误检最优阈值 |
| `GET` / `POST` | `/mask.jpg` / `/mask` | PC 端零重跑 LAB 掩码预览（返回 `hit_ratio`） |
| `POST` / `GET` | `/mask/blobs` / `/mask/blobs.jpg` | **本地 `find_blobs()` 8-连通仿真器**：返回色块列表、噪点统计与画框标注图 |
| `POST` | `/run` | 停止旧脚本并在 RAM 中运行新 Python 代码 |
| `POST` | `/run_and_snap` | 一键闭环：推代码 → 等待 `?wait_ms=1000` → 截帧保存 → 返回 `new_logs`、FPS 与路径 |
| `POST` | `/test_script` | **智能早停闭环测试**：命中 `expect` 或 `Traceback\|Error` 立刻返回结构化结果与画面 |
| `POST` | `/deploy` | 永久烧录脚本至板载 Flash `/main.py`（默认 `?reset=1` 自动复位） |
| `POST` | `/stop` / `/reset` | 停止脚本 / 发送 `SYS_RESET` 软重启 |
| `POST` | `/bootloader` / `/firmware/update` | 软件免跳线进 DFU（`SYS_BOOT 0x11`）/ 本地或在线（`?online=1&board=OPENMV4P`）一键更新固件 |
| `GET` / `POST` | `/fs/list`, `/fs/read`, `/fs/write`, `/fs/delete` | 板载 Flash/SD 文件读写与剩余空间查询 |
| `GET` / `POST` | `/editor` | 读写内置 Python 编辑器内容（支持 `?run=1` 同步界面并立即运行） |
| `POST` | `/dataset/start` / `stop` | 启动/停止视觉数据集自动连拍采集 |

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
