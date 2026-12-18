# OpenMV MCP 方案对照

本次核查基于源码，未进行官方 IDE 与开发版固件的真机联调。

| 场景 | 固件 MCP | 官方 IDE | Lite |
|---|---|---|---|
| 连接 | 板端网络 HTTP，工具随硬件变化 | `openmv_list_ports`、`openmv_camera_connect` | `openmv_ports`、`openmv_connect` |
| 运行用户脚本 | 提案以板上预定义工具为主 | `openmv_script_run`、`openmv_terminal_read` | `openmv_run_and_snap`、`openmv_test_script` |
| 图像 | `openmv://frame/latest` | `openmv_framebuffer_get`、`openmv_histogram_get` | 缓存 JPEG、LAB、色块仿真、触发回放 |

[固件 PR #3326](https://github.com/openmv/openmv/pull/3326) 核查时仍开放，审阅版本为 [6a318e6](https://github.com/openmv/openmv/tree/6a318e61a66c12f861a1b52174575ac8b06529f8/scripts/libraries)。不能据此假定 H7 Plus 当前固件已内置服务。[官方 IDE 对应插件源码](https://github.com/openmv/qt-creator/blob/1b48ed989e46508eca2833dab20200ff2e9c4843/src/plugins/openmv/mcp/openmvpluginmcp.cpp) 中的工具名与 Lite 有差异。客户端应先调用 `tools/list`，避免按名称猜测参数。

## Lite 开发版验证

在已经初始化的 MCP 会话中，逐条发送以下 JSON-RPC 请求。

```jsonl
{"jsonrpc":"2.0","id":1,"method":"resources/list"}
{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"openmv://info"}}
{"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"openmv://frame/latest"}}
```

设备信息在 `result.contents[0].text` 中，以 JSON 字符串返回。图像在 `result.contents[0].blob` 中，以 Base64 JPEG 返回。无缓存帧时返回 -32002。读取不会执行脚本、写入快照或探测硬件。

Lite 沿用固件提案的两个 URI，仍使用原有 MCP 版本和本地主机连接。没有代理板端服务器，也没有实现模型枚举或订阅。缓存可能来自上次连接。需要新图时应先检查 connected，再等待 cached_frame.seq 变化并检查 ts_ms。两次读取不保证对应同一帧。

## 后续实测

使用同一 H7 Plus 和固定场景，依次关闭前一个客户端再连接下一个。记录脚本启动到首帧的耗时、断线重连后首帧时间、固定 LAB 阈值下板端与 Lite 色块数量及中心坐标差异。优先将误检和漏检帧保存为可重复的回归样本。
