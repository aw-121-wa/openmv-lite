# OpenMV Lite

[English](README.md) | **简体中文**

[![Release](https://img.shields.io/github/v/release/aw-121-wa/openmv-lite?color=2ea44f)](https://github.com/aw-121-wa/openmv-lite/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Built%20with-Pure%20Rust-orange.svg)](https://www.rust-lang.org/)

一个极简、低延迟、单文件（~7 MB）的 **OpenMV 原生 客户端**，使用纯 Rust（`eframe/egui` + `serialport` + `image` + `tiny_http`）编写，支持 Windows、Linux 和 macOS。面向**高频现场调试**与 **AI Agent 自动化视觉调参**，内置 **21 个原生 MCP 工具**与 **43 个并发 HTTP 接口**，让 Claude / Cursor / Antigravity / Codex 等 AI 能够直接看图、自动计算 LAB 阈值、本地仿真 `find_blobs`、捕获偶发丢识别瞬间并完成闭环测试。

---

## 安装

从 [Releases](https://github.com/aw-121-wa/openmv-lite/releases/latest) 下载到可写目录，程序会在旁边保存配置和固件缓存。

- Windows x64 双击 `openmv-lite-windows-x64.exe`。
- Linux x64 运行 `chmod +x openmv-lite-linux-x64 && ./openmv-lite-linux-x64`。Ubuntu 建议安装 `fonts-noto-cjk`，确认账号有串口访问权限。在线升级需要 `curl`、`unzip` 或 `bsdtar` 解压工具以及 `dfu-util`。
- macOS 苹果芯片选 `openmv-lite-macos-arm64`，Intel 选 `openmv-lite-macos-x64`。以苹果芯片为例，运行 `chmod +x openmv-lite-macos-arm64 && ./openmv-lite-macos-arm64`。二进制未经公证。升级固件前运行 `brew install dfu-util`。

## 核心特性（v0.4.1）

- **Windows 单文件**：纯 Rust 静态链接 Windows CRT（`+crt-static`），无需 Qt / Python / OpenCV / FFmpeg，下载 `openmv-lite-windows-x64.exe` 双击即用。
- **双协议自动兼容与异常自愈**：
  - 完整实现 **OpenMV v5.0+ Protocol V2**（`0xD5AA` 帧头、CRC16/CRC32、多通道、软重启与 `NAK`/超时自动重同步）并兼容 **v4.x 旧版 USBDBG**；
  - **单 USB 口无感热拔插**：400ms 后台静默重连，拔线不弹窗、不清空已有日志与画面，插回 1 秒内恢复。
- **极致性能**：
  - **65536 项 RGB565→LAB 查表加速**（O(1) 零浮点运算，VGA 实时掩码与仿真不掉帧）；
  - 后台异步串口扫描 + 多线程并发 HTTP 服务，UI 主线程 0 阻塞。
- **交互式 LAB 调参 + 背景抑制 Auto LAB + 本地 `find_blobs` 仿真**：
  - **左键绿框选目标**（默认 `5%～95%` 抗噪 `robust_lab`，可切换极值），**`Shift + 左键` 红框选背景干扰 → 一键 `✨ Auto LAB`** 自动收缩阈值剔除背景误检；
  - 开启 `[掩码预览]` 支持 **6 滑块实时微调** + **`[仿真画框]`**（8-连通检测框、质心十字与噪点统计），无需重跑板子；
  - **`[填入代码]`** 一键替换/插入编辑器中的 `thresholds = [...]`；画布**单击**放置十字准星并一键复制 `TARGET_PX = (x, y)`。
- **240 帧黑匣子时光机 + 日志联动 + 纯 Rust AVI 录像**：
  - 按 **空格键** 冻结并开启 **240 帧滚动回放**，支持 **`←` / `→` 方向键**逐帧倒带，底部日志区自动高亮该帧到达时刻的串口日志；
  - 一键 **`🔴 录像`**（零 FFmpeg 依赖）直接输出标准 `.avi` 至 `recordings/`。
- **串口毫秒时间戳 + 60fps 波形图 + 事件触发抓帧**：
  - 每条串口日志自动附带宿主侧毫秒时间戳 `[HH:MM:SS.mmm]`，支持一键 `[录日志]` 落盘；
  - 底部切换 **`📈 波形图`** 自动解析 `key: val` 或逗号数字列（最多 6 通道），60fps 实时绘制 PID 曲线；
  - 支持日志关键字触发自动抓帧（`/triggers`），轻松抓到持续不到 1 秒的偶发丢识别现场。
- **调试与比赛隔离 + 真实帧率测试**：
  - 勾选 **`烧录关画框`** 后，点击 `[写入 main.py]` 自动将 `DRAW_OVERLAY = True` / `DEBUG = True` 设为 `False` 烧录至板载 Flash，RAM 调试代码不受影响；
  - 点击 **`仅看日志`**（`POST /stream?enable=0`）暂停 USB 图传，插着 USB 即可测出接近脱机的真实 FPS。
- **免跳线一键在线更新固件（`⬆ 更新固件 ▾`）**：
  - Windows 自动缓存官方 `dfu-util.exe`（173 KB）并支持一键拉取 GitHub 最新稳定版/开发版官方固件，通过 `SYS_BOOT` 免跳线进 DFU 刷写并自动重连。
- **内置代码编辑器 + 常用模板 + 板载文件管理器**：
  - Python 语法高亮、人机+AI 双向实时协同（`/editor`）、内置电赛模板（色块+UART 封包、AprilTag、巡线线性回归）与 **`📁 板载文件`** 可视化管理窗口。

---

## 原生 MCP Server（21 个工具）

支持 **Streamable HTTP MCP**（`http://127.0.0.1:18080/mcp`）与 **Stdio MCP 桥接**（可在界面顶部 **`AI 接入 ▾ -> 复制 MCP 配置`** 一键生成）：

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

内置 21 个工具：`openmv_ports`、`openmv_connect`、`openmv_device_info`、`openmv_status`、`openmv_metrics`、`openmv_snapshot`、`openmv_burst`、`openmv_diff`、`openmv_triggers`、`openmv_get_lab`、`openmv_lab_batch`、`openmv_auto_lab`、`openmv_mask`、`openmv_mask_blobs`、`openmv_run_and_snap`、`openmv_run_file`、`openmv_test_script`、`openmv_control`、`openmv_deploy`、`openmv_fs`、`openmv_editor`。

---

## 本地 HTTP API 概览（`http://127.0.0.1:18080`）

访问 `GET http://127.0.0.1:18080/` 可获取全部 43 个接口的自描述 JSON 清单，常用接口包括：

| 分类 | 接口 | 说明 |
| :--- | :--- | :--- |
| **连接与控制** | `GET /ports`, `POST /connect`, `POST /reconnect?rerun=1`, `POST /stream?enable=0\|1`, `GET /device?probe=1` | 串口枚举、自动连接/自愈重连、开关图传、硬件与固件自省 |
| **运行与部署** | `POST /run`, `POST /run_file`, `POST /run_and_snap`, `POST /test_script`, `POST /deploy`, `POST /stop`, `POST /reset` | 兼容 JSON/纯文本运行、本地文件直接推送、`soft_reboot=1` 模块重载、智能早停测试、固化 `/main.py` |
| **看图与诊断** | `GET /frame.jpg?grid=1`, `POST /snapshot`, `POST /burst`, `POST /diff`, `GET /metrics` | 坐标网格图、带时间戳/亮度/日志上下文的抓图、多帧拼图、Before/After 对比、曝光与对焦锐度诊断 |
| **LAB 与仿真** | `GET /lab`, `POST /lab/batch`, `POST /lab/auto`, `GET/POST /mask(.jpg)`, `POST/GET /mask/blobs(.jpg)` | 抗噪 LAB 统计、背景冲突率、自动寻优阈值、PC 端 8-连通 `find_blobs()` 仿真与标注图 |
| **日志与触发** | `GET /logs?since=&tail=&grep=&timestamps=1`, `POST /logs/record`, `POST /triggers/config`, `GET /triggers`, `GET /triggers/image?id=` | 毫秒时间戳过滤日志、一键落盘、事件触发自动抓拍 12 帧案发现场 |
| **文件与协同** | `GET/POST /fs/{list,read,write,delete}`, `GET/POST /editor`, `POST /firmware/update`, `POST /dataset/{start,stop}` | 板载 Flash/SD 读写、编辑器人机协同、免跳线固件升级、数据集连拍 |

---

## 从源码编译（Windows）

```powershell
cargo build --release
```

多块 OpenMV 同时调试可指定端口：`openmv-lite-windows-x64.exe --http-port 18081`

## License

[MIT](LICENSE)
