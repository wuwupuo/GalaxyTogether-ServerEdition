# 验证报告（服务器版）

## 1. 已实际执行的测试

### Rust 工作区（BBR + 格式化后）

- 命令：`cargo test --release`（在 `rust/`，使用独立 target 目录复核）
- 结果：**74 passed, 0 failed**
  - galaxy-client: 8
  - galaxy-client-ffi: 8
  - galaxy-proto: 12
  - galaxy-server lib: 27
  - galaxy-server integration: **19**（真实启动 `galaxy-server.exe`，经 UDP QUIC）
  - 其余 bin/doc-tests: 0
- 集成测试覆盖：连接/Hello/Ping/列表/刷新、建房/发布席位/加入、双向中继、错误密码、创建密钥与认证封禁、房间满/未发布席位/权限、非法目标/自己/非成员、超大帧、控制 RPC 限流、中继洪水限流、压缩与统计、房主断线关闭房间、TLS 指纹不匹配、空闲房间清理、每 IP 连接上限、全局房间/成员上限、FFI 端到端 poll/respond/request/buffer 语义、并发请求、座位不回收。

### C# 传输层端到端（非 Unity 的 .NET Framework 测试程序）

测试程序直接编译 `ServerNet.cs`、`ServerWire.cs`、`Wire.cs`、`Session.cs`，加载最终 `galaxy_client.dll`，启动最终 `galaxy-server.exe`，用两个进程模拟房主与访客。

结果：**13 PASS**

- host connect / create room（房间 ID 11 位：2 字母 + 9 数字）/ publish seats
- guest connect / assigned seat 2 / received seat code
- room list shows room ID and both members
- refresh returns room members
- host received authenticated request
- guest relay roundtrip
- host rejected wrong-key request
- wrong-key request rejected
- 进程退出码：HOST 0，GUEST 0；整体 INTEGRATION PASS

这次测试验证了 C# P/Invoke 函数签名、JSON 输出解析、QUIC 中继、端到端 HMAC 信封、重放缓存、错误密钥拒绝、房间列表/刷新、房间 ID 格式和自动席位分配。

### 远程服务器联调

- 目标：`galaxy://jihuang.youyishe.vip:4433#337b776cf4933cbd38437ed9878e29f8cd123fa69c9aff31e6daddcecc5f4529`（UDP 4433，服务端已启用 create_key）
- 结果：**REMOTE_INTEGRATION PASS**（HOST 0 / GUEST 0）；生成的房间 ID 为 `YD270457963`（2 字母 + 9 数字），列表/刷新/中继/错误密钥拒绝全部通过。
- 说明：首次测试因复制 create_key 时多了 2 个字符导致 Unauthorized；修正后通过，说明服务端的创建密钥校验生效。

### 手动/冒烟

- `galaxy-client` 的 smoke 示例：`SMOKE OK`；大 payload 压缩：发送 raw 56,018 → wire 975，接收 raw 56,019 → wire 976。
- 服务器日志确认房间 ID 只记录前 2 位（如 `AB**`），不记录 payload/密码/席位码。

## 2. 未能执行的测试（环境限制）

- **完整模组 DLL 编译**：本机没有安装 Steam 版《缺氧：眼冒金星》构建 766861，缺少 `Assembly-CSharp.dll` 等游戏程序集，因此无法运行 `Coop/native/Build.ps1` 生成最终 `GalaxyNativePreview.dll`。
  - 已做：新增 C# 文件用 .NET Framework 4.x `csc.exe` 编译通过（含 `ServerPanel.cs` 的 UI 桩编译）；全部 174 个 C# 源文件用 tree-sitter 解析无语法错误；`Check-Locale` 等价检查 0 缺失；人工核对了新增调用与现有成员。
  - 需要在装有 ONI 766861 的机器上运行 `./Coop/native/Build.ps1`（会自动构建 Rust 客户端库并复制 `galaxy_client.dll`）。
- Docker 镜像和 systemd 单元未在本机执行（Windows 主机，无 Docker）；Dockerfile/systemd 已提供。
- Linux 服务端二进制未交叉编译；源码为跨平台 Rust，可在 Linux 上用 `cargo build --release -p galaxy-server` 或 Docker 构建。

## 2.1 用户在其他机器构建的客户端包验证

- 包：`GalaxyTogether-ServerEdition-0.3.137-windows-x64.zip`（SHA-256 `f096775372e243f9b91c1a4ce0d94c3c67b9261b6ae036237a9b75002ec55d02`），已复制到 `release/`。
- 内容：`GalaxyNativePreview/GalaxyNativePreview.dll`（2,084,352 bytes）、`galaxy_client.dll`（7,683,072 bytes）、`GalaxyServer.txt`、`mod.yaml`、`mod_info.yaml`、`server/galaxy-server.exe`、`server/server.example.json`。
- 检查 `GalaxyNativePreview.dll` 中包含 `ServerNet`/`ServerPanel`/`ServerWire`、`BeginServerFour`、`GalaxyServer.txt` 以及新 UI 文案（房间列表、搜索房间 ID、2 位字母 + 9 位数字、直接加入、不设置密码等），确认是包含最新房间列表/搜索/密码直连功能的构建。
- 用包内 `galaxy_client.dll` 连接远程已部署服务器（`jihuang.youyishe.vip:4433`，启用 create_key）：**REMOTE_INTEGRATION PASS**（13 PASS，房间列表返回房间 ID、自动席位、中继、错误密钥拒绝）。
- 用包内 `server/galaxy-server.exe` 在本机启动并跑 C# 端到端：**全部通过**，生成的房间 ID 为 `DI535057397`。
- 说明：包内 `galaxy_client.dll` 与开发机构建哈希不同（不同机器/Rust 工具链），但 ABI 和协议兼容；`GalaxyNativePreview.dll` 已实际编译完成，可直接安装使用。

## 3. 最终产物

| 产物 | 路径 | SHA-256 |
| --- | --- | --- |
| 客户端原生库 | `rust/dist/galaxy_client.dll` | `56167cb91773e6837368fb970d04afe165c328a13804094080aa1ff43a9b39d3` |
| 服务端（Windows） | `rust/dist/galaxy-server.exe` | `fab220cc32223af7854608c5a22fb5b2f91d1581a917bb6063a17730ce352512` |
| 服务端别名 | `rust/dist/galaxy_server.exe` | 同上 |
| 完整包 | `GalaxyTogether-ServerEdition.zip` | — |

## 4. 本地复现 C# 传输测试

（测试程序未打包进仓库；如需可要求补充。）步骤：

1. 在 `rust/` 执行 `cargo build --release -p galaxy-client-ffi -p galaxy-server`。
2. 将 `rust/target/release/galaxy_client.dll` 放在测试程序同目录。
3. 启动 `galaxy-server.exe --listen 127.0.0.1:24433 --public-host 127.0.0.1 --data-dir data`，从 `data/server.info` 取 `connection_string`。
4. 用 `csc` 编译 `ServerNet.cs`、`ServerWire.cs`、`Wire.cs`、`Session.cs` 和测试程序，引用 `Newtonsoft.Json.dll`；按 host/guest 两进程运行。
