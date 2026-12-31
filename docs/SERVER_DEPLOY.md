# Galaxy Together 服务器版部署与使用

## 1. 它是什么

- **galaxy-server**：Rust 编写的中心服务器，负责房间、鉴权、限流和 QUIC 中转。只监听 UDP，不监听任何 TCP 端口。
- **galaxy_client.dll**：Rust 编写的客户端 QUIC 传输库，由 C# 模组通过 P/Invoke 调用。
- **GalaxyNativePreview.dll**：改造后的缺氧模组，在多人面板里新增「连接服务器」入口。
- 服务器不运行《缺氧》模拟。房主（P1）仍然在自己的游戏客户端里运行权威模拟；服务器只做房间协调和加密中转，因此房主必须在线。

## 2. 本地测试（Windows）

### 2.1 环境

- Windows 10/11 x64
- Rust stable（需要 cargo / rustc）
- PowerShell 7.2+
- Steam 版《缺氧：眼冒金星》，游戏构建 766861

### 2.2 构建

在仓库根目录执行：

~~~powershell
$env:PATH = "$HOME\.cargo\bin;$env:PATH"
cd rust
cargo build --release -p galaxy-server
cargo build --release -p galaxy-client-ffi
cd ..
./Coop/native/Build.ps1
~~~

`Build.ps1` 会自动构建 `galaxy-client-ffi` 并把 `galaxy_client.dll`（以及 `rust/dist` 中所需的运行库）复制到 `build/native-coop/GalaxyNativePreview/`。也可以单独运行 `./Build-Server.ps1` 构建服务端（仅需 Rust，不需要安装缺氧）。

### 2.3 启动本地服务器

~~~powershell
cd rust
.\target\release\galaxy-server.exe --listen 127.0.0.1:4433 --public-host 127.0.0.1 --data-dir .\data
~~~

首次启动会在 `rust/data/` 生成自签证书 `cert.pem`、`key.pem`，并在 `rust/data/server.info`（JSON）的 `connection_string` 字段写入连接串：

~~~
galaxy://127.0.0.1:4433#<证书 SHA-256 指纹>
~~~

把这个连接串复制到客户端「联机大厅 → 连接服务器 → 服务器地址」；也可以复制 `Coop/native/GalaxyServer.txt.example` 为 `GalaxyServer.txt` 填入后重新运行 `Build.ps1`，客户端会自动预填。服务器日志也会打印连接串。

本地测试可以不设置 `create_key`。局域网/公网服务器请务必设置创建密钥和房间密码，见第 3 节。

### 2.4 客户端操作

1. 所有玩家使用同一版本的模组，启用「眼冒金星」。
2. 主菜单打开「联机」→「联机大厅」→ 点击「连接服务器」。
3. 填入服务器连接串和昵称，点击「连接服务器」。
4. 房主：切到「创建房间」，填写房间名、人数上限；可选择「不设置密码」（其他人可直接连接）或设置房间密码；点击「创建房间并进入大厅」。服务器会自动生成房间 ID（2 位字母 + 9 位数字），客户端同时生成席位码并发布给服务器。
5. 好友：连接同一服务器后默认看到房间列表，可搜索房间 ID/名称；也可切到「加入房间」手动输入房间 ID。无密码房间点「直接加入」即可；有密码房间需输入密码。服务器自动分配席位并连接房主。
6. 房主等所有已分配席位的好友进入大厅后，点击「开始游戏」。**服务器房间需要满员才能开始**；如果只想 2 人玩，创建房间时人数上限请选 2。
7. 游戏结束后在房间里点「关闭房间 / 离开房间」会同时离开服务器房间；服务器房间关闭后需要重新创建。

### 2.5 防火墙

- 只放行 **UDP 4433**（或配置文件中 `listen` 的端口）。
- 不要放行任何 TCP 端口；服务器没有 TCP 服务。
- 如果客户端无法连接，先确认 UDP 端口可达，并核对连接串中的证书指纹。

## 3. 正式 Linux 服务器部署

### 3.1 配置

复制 `rust/deploy/server.example.json` 为 `/etc/galaxy/server.json`，按需修改。主要字段：

| 字段 | 默认/建议 | 说明 |
| --- | --- | --- |
| `listen` | `0.0.0.0:4433` | UDP 监听地址。仅监听 UDP。 |
| `public_host` | 你的域名或公网 IP | 用于生成连接串，必须让玩家能访问到。 |
| `data_dir` | `/var/lib/galaxy` | 证书、`server.info`、数据目录。 |
| `create_key` | 设置为强随机字符串 | 创建房间所需的服务器密钥。为空则不要求；公网部署强烈建议设置。 |
| `server_name` / `motd` | 自定义 | 客户端连接后显示的服务器名称/公告。 |
| `max_members_per_room` | `8` | 单房间最大人数（含房主），2–8。 |
| `max_rooms` / `max_rooms_per_ip` | `100` / `2` | 全局房间数和单 IP 房间数上限。 |
| `max_connections` / `max_connections_per_ip` | `512` / `8` | 全局/单 IP 并发 QUIC 连接上限。 |
| `max_total_members` | `1024` | 全局在线成员上限。 |
| `auth_failures_before_ban` / `auth_failure_window_secs` / `auth_ban_secs` | `5` / `300` / `300` | 认证失败封禁策略。 |
| `control_rate_per_sec` / `control_burst` | `20` / `40` | 单连接控制 RPC 令牌桶。 |
| `connection_rate_per_sec` / `connection_burst` | `2` / `10` | 单 IP 连接建立速率。 |
| `relay_messages_per_sec` / `relay_message_burst` | `50` / `100` | 单成员中继消息速率。 |
| `relay_bytes_per_sec` / `relay_byte_burst` | `8388608` / `16777216` | 单成员中继字节速率（8 MiB/s，突发 16 MiB）。 |
| `relay_max_in_flight_per_member` / `relay_max_in_flight_per_target` | `16` / `32` | 并发中继上限。 |
| `relay_timeout_secs` | `180` | 等待目标回包的超时。 |
| `idle_timeout_secs` / `room_idle_timeout_secs` | `60` / `21600` | 空闲连接/房间清理；房间空闲 6 小时后回收。 |
| `max_concurrent_streams` | `128` | 每连接并发双向流上限。 |

其余字段（`cert`/`key` 自定义 PEM 证书路径、`handshake_timeout_secs`、`keep_alive_secs`、`cleanup_interval_secs`、`stats_interval_secs` 等）见示例配置。

### 3.2 构建与安装（原生 Linux）

~~~bash
sudo apt-get install -y build-essential pkg-config
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
cd /opt/galaxy-src/rust
cargo build --release -p galaxy-server
sudo install -Dm755 target/release/galaxy-server /usr/local/bin/galaxy-server
sudo useradd --system --home /var/lib/galaxy --shell /usr/sbin/nologin galaxy || true
sudo install -d -o galaxy -g galaxy -m 750 /var/lib/galaxy /etc/galaxy
sudo install -m 640 -o root -g galaxy deploy/server.example.json /etc/galaxy/server.json
sudo install -m 644 deploy/galaxy-server.service /etc/systemd/system/galaxy-server.service
sudo systemctl daemon-reload
sudo systemctl enable --now galaxy-server
sudo journalctl -u galaxy-server -f
~~~

首次启动后查看 `/var/lib/galaxy/server.info` 的 `connection_string` 字段（或 journalctl 日志）获取连接串。

### 3.3 Docker

~~~bash
cd rust
docker build -f deploy/Dockerfile -t galaxy-server .
docker run -d --name galaxy-server --restart unless-stopped \
  -p 4433:4433/udp \
  -v galaxy-data:/var/lib/galaxy \
  galaxy-server --config /etc/galaxy/server.json --data-dir /var/lib/galaxy \
    --public-host play.example.com --create-key '请替换为强随机密钥'
docker logs galaxy-server
docker exec galaxy-server cat /var/lib/galaxy/server.info
~~~

Docker 仅映射 UDP 端口；不要映射 TCP 端口。

### 3.4 防火墙与网络

~~~bash
# 示例：只放行 UDP 4433
sudo ufw allow 4433/udp
sudo ufw deny 4433/tcp
# 云厂商安全组同样只放行 UDP 4433
~~~

### 3.5 把连接串交给玩家

- 把 `/var/lib/galaxy/server.info` 中 `connection_string` 的连接串发给玩家。
- 或者将它写入模组源码的 `Coop/native/GalaxyServer.txt` 后重新构建分发包，客户端大厅会自动预填。
- 服务器重新生成证书后指纹会变化；旧连接串会因证书固定校验失败，需要更新连接串。

## 4. 安全设计

### 4.1 传输与身份

- QUIC + TLS 1.3，ALPN `galaxy-together/1`；两端启用 BBR 拥塞控制；客户端固定服务器证书的 SHA-256 指纹，防中间人。
- 服务器使用自签 PEM 证书也可以安全使用（依赖指纹固定）；也可通过 `cert` / `key` 配置自定义 PEM 证书。
- 关闭 0-RTT，避免重放。
- 房间 ID 为 2 位随机大写字母 + 9 位随机数字（如 AB123456789），在房间列表中公开并支持搜索；无密码房间可直接加入，有密码房间需输入密码。房间密码使用 Argon2id 哈希存储；加入失败统一提示。
- 可选 `create_key` 限制谁能创建房间；比较使用常量时间实现。
- 每个连接只能属于一个房间；中继只能发给同房间其他成员，不能发给自己；非房主不能发布席位。
- 房主离开/断线会关闭房间并断开其他成员；普通成员离开不释放座位，防止后来者顶替旧席位。

### 4.2 防滥用

- 每 IP 连接数、连接建立速率、全局连接/房间/成员上限。
- 控制 RPC 和每成员中继消息/字节的令牌桶。
- 并发中继和并发流上限、payload 上限、控制帧上限、中继超时。
- 认证失败计数和临时封禁。
- 输入校验：房间名、昵称、密码、席位码、房间 ID 的字符集/长度/范围；bincode 有界反序列化；zstd 解压上限防压缩炸弹。
- 日志不记录密码、密钥、完整席位码和 payload。

### 4.3 端到端 HMAC

- 中继 payload 外有 C# 层的 HMAC-SHA256 信封（`GSR1` / `GSP1`），密钥是原版每个席位的 32 字节房间密钥。
- 即使中继服务器被攻破，攻击者也无法伪造或篡改其他成员的请求/响应；接收方校验时间戳和 nonce 重放缓存。
- 注意：TLS 在服务器终止，服务器可以看到中继 payload 明文（自建可信服务器模型）；本版本没有实现服务器不可见的端到端加密。

## 5. 省流设计

- 不使用 TCP，避免 TCP 握手、队头阻塞和重传放大；控制与游戏数据都走 QUIC/UDP，并启用 BBR 拥塞控制（更适合高延迟、丢包网络）。
- 每个 RPC 独立双向流，互不阻塞；二进制帧只带小头。
- 原生库对 ≥128 字节的 payload 使用 zstd（仅当确实变小时才发送压缩数据），解压有上限；控制消息不压缩。
- 房间成员状态由客户端按需刷新（3 秒一次，仅在房间内），不广播大数据。
- 原生库统计 raw/wire 字节，服务器面板可显示压缩节省。
- 实际省流效果取决于游戏数据可压缩程度和包大小；建议部署后在服务器面板/日志中观察。

## 6. 已知限制

- 服务器不运行游戏模拟，房主必须在线；房主掉线房间关闭。
- v1 不支持服务器重启后恢复房间、账号系统、观战席/中途加入。
- 服务器房间需要满员后才能开始；若已加入的访客离开，座位不会回收，房主需要关闭并重建房间。
- 旧版双人 TCP 配对存档不能直接走服务器续玩；服务器模式主要面向新开多人档。旧档续玩请继续使用 Steam 路径。
- 服务器可见中继 payload 明文；对服务器运营者完全信任。
- 客户端原生库为 Windows x64 构建；服务器可在 Linux/Windows 运行。

## 7. 当前已部署实例

- 连接串：`galaxy://jihuang.youyishe.vip:4433#337b776cf4933cbd38437ed9878e29f8cd123fa69c9aff31e6daddcecc5f4529`
- 已写入客户端 `Coop/native/GalaxyServer.txt`，构建后大厅会自动预填。
- 服务器：`85.137.240.253`，Ubuntu 24.04，systemd 服务 `galaxy-server`，仅监听 UDP 4433；UFW 已放行 `4433/udp`。
- 程序：`/usr/local/bin/galaxy-server`；配置：`/etc/galaxy-together/server.json`；数据/证书：`/var/lib/galaxy-together/`；源码：`/opt/galaxy-together/rust`。
- 服务器已启用 `create_key`；创建密钥保存在服务器 `/root/galaxy-create-key.txt`（不写入客户端，也不提交到仓库）。房主创建房间时需在「服务器创建密钥」栏填写。
- 验证：远程 C# 端到端测试通过（房间 ID `YD270457963`）。

## 8. 故障排查

- **连接超时/证书错误**：确认 UDP 端口可达；连接串指纹与服务器 `server.info` 完全一致；服务器是否在运行。
- **创建房间失败：需要创建密钥**：在创建房间页面填写服务器 `create_key`。
- **加入失败：房间不存在或密码错误**：确认房间 ID、密码、服务器地址；房间 ID 大小写不敏感。无密码房间不需要填写密码。
- **房间未满无法开始**：等待已分配席位的好友全部进入大厅，或关闭房间后把人数上限改小重建。
- **游戏内大量超时**：检查服务器到各玩家的 UDP 质量、带宽和 `relay_timeout_secs`；查看服务器日志中的限流/错误记录。
- **玩家看不到服务器**：确认 `public_host` 和防火墙；客户端能连接即可，列表只显示已创建房间。
