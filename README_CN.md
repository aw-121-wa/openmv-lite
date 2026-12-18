# VisionLink

[English](README.md) | **简体中文**

[![Release](https://img.shields.io/github/v/release/aw-121-wa/openmv-lite?color=2ea44f)](https://github.com/aw-121-wa/openmv-lite/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Built%20with-Pure%20Rust-orange.svg)](https://www.rust-lang.org/)

一个极简、低延迟、单文件（~7 MB）的 **多设备视觉调试客户端**，使用纯 Rust（`eframe/egui` + `serialport` + `image` + `tiny_http`）编写，支持 Windows、Linux 和 macOS。面向**高频现场调试**与 **AI Agent 自动化视觉调参**，内置 **23 个原生 MCP 工具**与 **43 个并发 HTTP 接口**，让 Claude / Cursor / Antigravity / Codex 等 AI 能够直接看图、自动计算 LAB 阈值、本地仿真 `find_blobs`、捕获偶发丢识别瞬间并完成闭环测试。

---

## 选择设备

VisionLink 的三个页面独立保存编辑器、画面、日志和颜色样本。点击页面后启动对应本地 API，切换页面不会停止已有会话。23 个工具是合计数量，每个页面仅提供适用工具。旧版 OpenMV Lite 配置文件保留，命令名称仍使用 openmv_ 前缀。

| 页面 | 默认端口 | 测试范围 |
|---|---:|---|
| OpenMV | 18080 | USB 串口、脚本、图传、DFU |
| K230 | 18081 | CanMV MJPEG 或本地图片，脚本片段需在 CanMV IDE 中运行 |
| MaixCam | 18082 | SSH 运行 MaixPy、实时预览和日志，支持 MJPEG 备选 |

Windows 联测包解压后启动 VisionLink-设备名.exe。也可在通用版中用 `--device k230`、`--device maixcam` 或 `--device openmv` 指定默认页。测试包优先使用随包说明，GitHub 已发布的旧版不包含上述分区。

## 安装

从 [Releases](https://github.com/aw-121-wa/openmv-lite/releases/tag/v0.5.0-beta.1) 下载到可写目录，程序会在旁边保存配置和固件缓存。

- Windows x64 双击 `visionlink-windows-x64.exe`。
- Linux x64 运行 `chmod +x visionlink-linux-x64 && ./visionlink-linux-x64`。Ubuntu 建议安装 `fonts-noto-cjk`，确认账号有串口访问权限。在线升级需要 `curl`、`unzip` 或 `bsdtar` 解压工具以及 `dfu-util`。
- macOS 苹果芯片选 `visionlink-macos-arm64`，Intel 选 `visionlink-macos-x64`。以苹果芯片为例，运行 `chmod +x visionlink-macos-arm64 && ./visionlink-macos-arm64`。二进制未经公证。升级固件前运行 `brew install dfu-util`。

## 核心特性（v0.5.0-beta.1）

- **Windows 单文件**：纯 Rust 静态链接 Windows CRT（`+crt-static`），无需 Qt / Python / OpenCV / FFmpeg，下载 `visionlink-windows-x64.exe` 双击即用。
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

## 原生 MCP Server（23 个工具）

开发版支持通过 `resources/list` 和 `resources/read` 读取 `openmv://info` 与 `openmv://frame/latest`。断线后仍可能读到缓存图像，请核对连接状态和帧时间戳。[方案对照和调用示例](MCP_COMPARISON.md)

支持 **Streamable HTTP MCP**（`http://127.0.0.1:18080/mcp`）与 **Stdio MCP 桥接**（可在界面顶部 **`AI 接入 ▾ -> 复制 MCP 配置`** 一键生成）：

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

内置 23 个工具：`openmv_ports`、`openmv_connect`、`openmv_device_info`、`openmv_status`、`openmv_metrics`、`openmv_snapshot`、`openmv_burst`、`openmv_diff`、`openmv_triggers`、`openmv_get_lab`、`openmv_lab_batch`、`openmv_auto_lab`、`openmv_lighting_lab`、`openmv_maixcam`、`openmv_mask`、`openmv_mask_blobs`、`openmv_run_and_snap`、`openmv_run_file`、`openmv_test_script`、`openmv_control`、`openmv_deploy`、`openmv_fs`、`openmv_editor`。

---

## MaixCam 直连（实验功能）

1. 用 USB 数据线连接，或让相机和电脑连接同一可信网络。打开相机的「设置 → 设备信息」查看 IPv4。退出占用相机的应用，断开 VisionLink 中的 OpenMV 串口。Windows 需要系统自带的 OpenSSH 客户端。
2. 点画面上方的 **MaixCam**。可查找 USB 网卡候选地址，务必对照设备 IP。填入 IP 和 SSH 用户名，点击连接。先核实主机指纹，使用系统 SSH 完成认证。VisionLink 不保存密码。如果系统没有交互提示，请先在终端核验 SSH 连接并配置密钥登录。部分固件需要启用 SSH 或使 python3 能找到 maix 模块。
3. MaixCam 1 真机已验证 320×240 三帧回传。若板端桌面占用相机，请先退出其他应用，勾选「运行时临时退出桌面」。停止后会重启桌面服务，若设备配置了自启应用，请在板上退出该应用以返回桌面。勾选仅对 GUI 运行生效，MCP 不会主动关闭桌面。点击 **启动相机预览**，或从编辑器「模板」选择 MaixCam 后点 **MaixPy**。自定义程序在获取画面后调用 `lite_preview(img)` 回传 JPEG，建议从 320×240 开始。预览最高约 12.5 帧/秒。运行新程序会停止本会话的上一个程序。「停止」会保留最后一帧，查看时间戳确认实时性。普通 print 和异常会回到日志窗口。
4. 面板可在板端 `~/openmv-lite` 新建、列出、读取 .py 脚本，限制 256 KiB，拒绝覆盖同名文件。不是完整远程文件系统。SSH 模式不写入启动脚本，不刷机。
5. `openmv_maixcam` 的 `action=status` 查看连接状态。勾选会话授权后，本机 MCP 客户端可调用 `preview`、`run`（传 `script`）、`stop`。仅在信任本机调用者时开启，因为程序以 SSH 用户权限运行。返回 queued 表示已排队，请同时检查日志和最新图像。断开后授权清除。

## MaixCam / K230 图像输入（开发版）

打开「图像源」导入 JPG、PNG 或连接局域网 HTTP MJPEG。MaixCam 可运行 [MaixPy 示例](examples/maixcam_stream.py)，K230 使用固件提供的 MJPEG 服务。支持回放、LAB、掩码和 MCP 读图。USB 连接状态仅代表 OpenMV，图像源模式不下发脚本或刷机。[联测步骤](examples/TESTING_CN.md)

## 多场地 LAB 与阴影测试（开发版）

1. 按空格冻结，绿框紧贴同一种目标色，Shift 拖红框选择易混淆的地面和其他物体。打开 **多场地 LAB**，填写场地名，分别保存绿框与红框。对正常光、实拍半阴影和逆光重复采集。每个 HTTP 端口独立保存最多 64 个 16×16 RGB 采样网格，文件位于程序旁的 `lighting-端口号.json`。
2. 换场地后先勾选 **仅验证**，重新采集目标和背景。点击 **联合优化**，检查实拍与 9 种模拟条件下的目标最低命中和背景最高命中。默认最多 4 组，可调至 6 组。验证样本不参与拟合。目标低于 85% 或背景超过 5% 时先检查采样框与多阈值预览。若把新场地样本用于调参，应另留未参与训练的实拍样本复验。
3. 复制 Python 到已有 RGB565 图像 `img` 的脚本。面积、像素门限和合并边距是示例值。预览显示颜色并集，不能预测合并后的物体数。测试基于每框的采样像素，模拟只变换 RGB，不能还原真实传感器的自动曝光、白平衡或严重反光。

MCP 工具 `openmv_lighting_lab` 的参数示例，每行单独调用。采集取最新缓存帧，与 GUI 冻结帧独立。可传 `seq` 防止误采不同帧，传 `validation:true` 留作验证。复测时传 `action=test` 和优化返回的 `thresholds` 数组，删除单个样本用 `action=remove` 和 `id`。返回的 `real_samples` 和 `results` 使用 0–1 比例。代码不会自动下发。

```jsonl
{"action":"capture","scene":"A","role":"target","roi":{"x":40,"y":30,"w":24,"h":20}}
{"action":"capture","scene":"A","role":"background","roi":{"x":100,"y":30,"w":24,"h":20}}
{"action":"list"}
{"action":"optimize","max_groups":4}
```

## 历史 LAB（开发版）

固定相机和目标，按空格冻结，左键紧贴目标框选，Shift 加左键框选不重叠的背景，再点 **历史 LAB**。对照验证帧通过数，可跳到异常帧、应用预览或复制 Python 片段。片段假设已有名为 `img` 的 RGB565 图像，不会自动下发。

MCP 调用 `openmv_auto_lab` 时使用以下参数。省略 `history_frames` 则保持单帧模式。

```json
{"target":{"x":40,"y":30,"w":24,"h":20},"backgrounds":[{"x":100,"y":30,"w":24,"h":20}],"history_frames":240,"min_recall":0.85}
```

界面用冻结历史和当前阈值。MCP 取最近可用的 2–240 帧，以最新帧各通道去掉两端各 2% 后的范围为基准。从最新帧开始交替分配调参帧与验证帧，比较 `validation_before` 和 `validation_after`。目标每帧最多采样 32×32 点，每个背景框最多 16×16 点。默认目标命中至少 85%、已选背景合计命中不超过 5% 才通过。未选背景时不评估背景。统计只反映选框内的颜色命中，不能代表物体识别准确率。目标移动或重连后请重采，避免旧帧混入。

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

多块 OpenMV 同时调试可指定端口：`visionlink-windows-x64.exe --http-port 18081`

## License

[MIT](LICENSE)
