# Galaxy Together 服务器版设计（v1）

## 1. 目标与边界

- 用 **QUIC/UDP（TLS 1.3）** 取代原版直连 TCP；客户端与服务端之间、服务端与房主/成员之间的所有网络流量都走 QUIC。
- 新增中心服务器模式：客户端连接服务器 -> 浏览/搜索房间列表 -> 创建房间或输入房间 ID/密码加入 -> 在服务器房间内联机。
- 服务端使用 **Rust**，客户端通过 **Rust 原生库（galaxy_client.dll）** 提供 QUIC 传输，C# 模组只保留原有游戏逻辑和界面。
- 服务器是**房间协调 + 加密中转服务器**，不是无头 ONI 模拟器：游戏模拟仍由房主（P1）客户端运行，房主权威。服务器不运行游戏，也无法替房主计算。
- Steam P2P 保留为原有可选路径；服务器模式不使用 TCP。新界面移除 TCP 直连入口，编译进模组的 Wire.Exchange / RoomServer 不再创建 TCP 套接字。
- 服务器模式 v1 覆盖主流的 2–8 人房间（当前界面的多人开局/继续流程）；旧双人 TCP 配对存档需要后续迁移，不承诺在 v1 中直接续玩。

## 2. 传输方案

### 2.1 QUIC

- 库：quinn 0.11 + rustls 0.23（ring provider），ALPN = galaxy-together/1；服务端与客户端均启用 BBR 拥塞控制，在高延迟/有丢包链路上比 Cubic 更稳。
- 仅绑定 UDP，无任何 TCP 监听；控制面与游戏数据面共用一条 QUIC 连接。
- 每个控制 RPC / 每个中继请求使用一条双向 QUIC 流：无跨请求队头阻塞，避免 TCP 的粘包与重传放大。
- 单条连接默认：keep-alive 10s，idle timeout 60s；服务器配置中继超时默认 180s（覆盖存档/大包场景）。
- 客户端使用证书指纹固定（SHA-256，自签证书也可安全使用），防 MITM；服务器启动时生成/加载证书并打印连接串。

### 2.2 数据面与省流

- 二进制帧，固定小头 + payload；不使用 JSON 传游戏数据。
- 客户端原生库在发送前对 payload 做 **zstd 压缩**（阈值 128 字节，仅当压缩后更小才使用，flag 标记），接收端按上限解压。服务器只按头部路由，不重复压缩/解压。
- 控制面响应只返回必要字段；房间成员状态由客户端按需刷新，不轮询大数据。
- 原生库统计 raw/wire 字节数，UI 可显示压缩节省。
- 不使用 0-RTT，避免重放；会话票据由 rustls 默认机制处理（可选）。

### 2.3 原有应用协议的复用

原版非 Steam 联机使用 Wire.Exchange（请求/响应）与 RoomServer（监听端口 + 分发）表达“虚拟直连”。服务器版用**虚拟 IPv4 + 虚拟端口**保留这套模型：

- 房间成员获得虚拟 IPv4：房主 10.77.0.1，座位 s 的成员为 10.77.0.s（s=2..8）。虚拟 IP 只在本房间有意义，由服务器分配并路由。
- 原来的 RoomServer(port) 不再监听 TCP，而是向原生库注册一个虚拟端口监听；原来的 Wire.Exchange(ip, port, key, request) 不再建 TCP，而是通过 QUIC 中继到目标成员的虚拟 IP + 端口。
- 中继是请求/响应式：源成员打开 QUIC 流 -> 服务器校验成员/目标/限额 -> 服务器向目标成员打开 QUIC 双向流 -> 目标 C# 在游戏主线程处理并回包 -> 服务器把回包转回源流。服务器看不到 C# 层 HMAC 密钥（除非房主把席位码发布给服务器，见下），也不能伪造端到端 HMAC。
- 原应用协议（PairProtocol / OpeningProtocol / FourSession）完全保留，因此联机玩法、存档、席位、重连逻辑不需要重写。

### 2.4 端到端认证（C# 层）

服务器模式不复用旧的 challenge 握手，但保留 HMAC 密钥和认证：

- 请求信封：magic(4)="GSR1" | timestamp_ms(8 LE) | nonce(16) | hmac(32) | payload
  - hmac = HMAC-SHA256(key, "GSR1" || timestamp_ms || nonce || payload)
- 响应信封：magic(4)="GSP1" | timestamp_ms(8 LE) | nonce(16) | hmac(32) | payload
  - hmac = HMAC-SHA256(key, "GSP1" || request_nonce || timestamp_ms || nonce || payload)
- 密钥为原版 32 字节房间/席位密钥（Base64）。
- 接收方校验 magic、时间戳（±300 秒）、HMAC（常量时间比较）和 nonce 重放缓存（每监听端口最近 4096 个 nonce，保留 5 分钟）。请求/响应 payload 上限 1 MiB。
- QUIC 已提供传输加密与完整性；HMAC 保证即使中继服务器或某个成员不可信，也不能伪造/篡改其他成员的业务包。重放由时间戳 + nonce + 应用层幂等/回合校验共同防护。
- 说明：服务器可观察中继 payload 明文（TLS 在服务器终止）；这是自建可信服务器的模型。更强的服务器不可见 E2E 加密留作后续（需要独立密钥分发）。

### 2.5 席位与密钥分发

为了加入房间后无需手工复制席位码：

- 房主在创建服务器房间并开始游戏时，生成原有 FourCodes（每个席位一个随机 32 字节密钥）并通过控制面发布 seat -> code 给服务器。
- 服务器按加入顺序把空闲座位（2..max_players）分配给访客，返回该座位的 seat_code、房主虚拟 IP 和本机虚拟 IP。
- 访客 C# 用这些信息调用原有 JoinFour(hostIp, seatCode, null)，走原有开局握手。房主不需要手工分享席位码。
- 因此服务器知道席位码（HMAC 密钥）；这符合“可信自建服务器”的边界。房间 ID 用于列表/搜索，房间密码用于访问控制。
- 一旦某座位被占用，即使成员掉线，该座位/虚拟 IP 也不回收，防止新加入者顶替旧席位；房主离开则房间关闭。房主可重新建房。

## 3. 服务器协议

所有整数默认小端（网络字段按说明）；控制消息用 bincode（固定上限）编码。每帧格式：u32 total_len (LE, 不含自身) | u8 kind | body。

kind:
- 0x01 控制请求：body = bincode(ClientMsg)，最大 16 KiB
- 0x02 控制响应：body = bincode(ServerMsg)，最大 64 KiB
- 0x10 中继请求（客户端 -> 服务器）：dest_ip:u32 BE | dest_port:u16 BE | flags:u8 | payload_len:u32 LE | payload
- 0x11 中继入站（服务器 -> 目标客户端）：source_ip:u32 BE | flags:u8 | payload_len:u32 LE | payload
- 0x12 中继响应（目标客户端 -> 服务器 -> 源客户端）：status:u8 | flags:u8 | payload_len:u32 LE | payload
  - status: 0=OK，1=错误（payload 为 UTF-8 错误信息），2=目标不可用/超时
- flags bit0 = payload 为 zstd 压缩。最大压缩后 payload 1 MiB；解压后上限 4 MiB。中继入站/响应在目标/源客户端解压。服务器不解析 payload。

控制消息：
~~~rust
pub const PROTOCOL_VERSION: u16 = 1;
pub const GAME_BUILD: u32 = 766861;

pub enum ClientMsg {
  Hello { protocol: u16, build: u32 },
  CreateRoom { protocol: u16, build: u32, name: String, password: String, max_players: u8, access_key: String },
  JoinRoom { protocol: u16, build: u32, code: String, password: String },
  ListRooms { protocol: u16, build: u32 },
  PublishSeats { protocol: u16, build: u32, seats: Vec<SeatCode> },
  RoomStatus { protocol: u16, build: u32 },
  LeaveRoom { protocol: u16, build: u32 },
  Ping { protocol: u16, build: u32, nonce: u64 },
}
pub struct SeatCode { pub seat: u8, pub code: String }
pub struct MemberInfo { pub seat: u8, pub nickname: String, pub ip: String, pub host: bool }
pub struct RoomInfo {
  pub room_code: String, pub room_name: String, pub max_players: u8,
  pub host_ip: String, pub my_ip: String, pub my_seat: u8,
  pub my_seat_code: String, pub seats_ready: bool, pub members: Vec<MemberInfo>,
}
pub struct RoomListing { pub room_code: String, pub name: String, pub host: String, pub players: u8, pub max_players: u8, pub has_password: bool, pub seats_ready: bool }
pub enum ServerMsg {
  Hello { server_name: String, protocol: u16, build: u32, motd: String, max_members_per_room: u8, create_key_required: bool },
  Room(RoomInfo),
  RoomList { rooms: Vec<RoomListing> },
  Left,
  Pong { nonce: u64 },
  Error { code: ErrorCode, message: String },
}
pub enum ErrorCode { BadRequest, ProtocolMismatch, Unauthorized, InvalidCredentials, NotFound, Full, SeatsNotReady, AlreadyInRoom, NotInRoom, NotHost, SeatsInvalid, RateLimited, RoomClosed, Banned, PayloadTooLarge, Busy, Internal }
~~~

规则：
- 每条连接最多属于一个房间；已加入后再 Create/Join 返回 AlreadyInRoom。
- Create：需要 access_key（若服务器配置了 create_key）；校验名称（1..32 字符，去除控制字符、trim）、密码（0..64 字符）、max_players（2..=min(8, config.max_members_per_room)）。生成唯一房间 ID（2 位随机大写字母 + 9 位随机数字，如 AB123456789）。房主座位 1，虚拟 IP 10.77.0.1；房间加入服务器状态。
- PublishSeats：仅房主；必须在座位 2..=max_players 上提供完整、唯一的席位码（每个 3..=64 可见 ASCII 字符）；设置 seats_ready。
- JoinRoom：房间 ID 大小写不敏感；校验密码（Argon2id PHC 字符串，空密码表示无密码房间）；若 seats_ready 且有空闲已发布座位则分配最小空闲座位，记录占用；否则 SeatsNotReady / Full。房间 ID/密码错误统一返回 InvalidCredentials。加入成功后不可再换座。
- RoomStatus：返回当前 RoomInfo（成员列表按座位排序）；非房间成员返回 NotInRoom。
- 离开/断线：成员离开释放连接；房主离开/断线关闭房间并关闭其他成员连接。普通成员离开不释放座位（防顶替）。
- 所有控制消息校验 protocol/build；不匹配返回 ProtocolMismatch。
- 速率限制：每 IP 连接数、每连接控制消息速率、加入/创建认证失败次数（指数退避/临时封禁）、每成员中继消息/字节速率、全局房间数/成员数、每 IP 房间数。具体阈值见配置。

## 4. Rust 工作区

rust/：
- galaxy-proto：协议常量、消息结构、bincode 编解码、帧编解码/校验辅助。
- galaxy-client：QUIC 客户端库（连接、控制 RPC、中继、压缩、事件队列、统计），供 FFI 和集成测试复用。
- galaxy-client-ffi：cdylib，输出 galaxy_client.dll，暴露 C ABI。
- galaxy-server：QUIC 服务器、房间管理、安全防护、配置、证书、日志；可执行文件 galaxy-server。

## 5. 原生 FFI（C ABI）

所有字符串 UTF-8 NUL 结尾；JSON 输出为 UTF-8。调用约定 C。句柄 GalaxyClient* 由 galaxy_client_new 创建。失败返回负错误码（-1 参数、-2 未连接、-3 超时、-4 网络/协议、-5 服务器拒绝、-6 未加入房间、-7 忙、-8 缓冲区不足、-9 payload 过大、-10 已关闭、-99 内部）；galaxy_client_last_error 返回最近一次错误文本。

~~~c
GalaxyClient* galaxy_client_new(void);
void galaxy_client_free(GalaxyClient* c);

int galaxy_client_connect(GalaxyClient* c, const char* address, const char* fingerprint,
    const char* nickname, int timeout_ms, char* out_json, size_t cap, size_t* out_len);
int galaxy_client_disconnect(GalaxyClient* c);
int galaxy_client_create_room(GalaxyClient* c, const char* name, const char* password,
    int max_players, const char* access_key, int timeout_ms,
    char* out_json, size_t cap, size_t* out_len);
int galaxy_client_join_room(GalaxyClient* c, const char* code, const char* password,
    int timeout_ms, char* out_json, size_t cap, size_t* out_len);
int galaxy_client_list_rooms(GalaxyClient* c, int timeout_ms,
    char* out_json, size_t cap, size_t* out_len);
int galaxy_client_publish_seats(GalaxyClient* c, const char* seats_json, int timeout_ms,
    char* out_json, size_t cap, size_t* out_len);
int galaxy_client_refresh(GalaxyClient* c, int timeout_ms,
    char* out_json, size_t cap, size_t* out_len);
int galaxy_client_leave_room(GalaxyClient* c, int timeout_ms);
int galaxy_client_request(GalaxyClient* c, const char* dest_ip, int port,
    const unsigned char* data, size_t len, int timeout_ms,
    unsigned char** out_data, size_t* out_len);
void galaxy_client_free_bytes(unsigned char* ptr, size_t len);
int galaxy_client_poll_request(GalaxyClient* c, unsigned long long* out_id,
    char* out_source_ip, size_t ip_cap, int* out_port,
    unsigned char* out_data, size_t data_cap, size_t* out_len);
int galaxy_client_respond(GalaxyClient* c, unsigned long long id,
    const unsigned char* data, size_t len);
int galaxy_client_stats(GalaxyClient* c, char* out_json, size_t cap, size_t* out_len);
size_t galaxy_client_last_error(GalaxyClient* c, char* buf, size_t cap);
~~~

JSON 约定：
- connect 成功：{"connected":true,"server_name":"...","protocol":1,"build":766861,"motd":"...","max_members_per_room":8,"create_key_required":false,"address":"host:port","fingerprint":"..."}。
  - address 可接受 host:port、host:port#指纹、galaxy://host:port#指纹；fingerprint 非空时优先使用（十六进制 SHA-256，可带冒号/空格）。默认端口 4433。
- create_room / join_room / publish_seats 成功：{"connected":true,"in_room":true,"room":{RoomInfo}}。RoomInfo 字段：room_code, room_name, max_players, host_ip, my_ip, my_seat, my_seat_code, seats_ready, members:[{seat,nickname,ip,host}]。
- join_room 的 RoomInfo 额外包含 my_seat、my_seat_code（服务端分配的席位码），seats_ready=true。
- publish_seats 的输入 seats_json 格式：{"seats":[{"seat":2,"code":"2-..."},...]}。
- refresh 成功：{"connected":true,"in_room":true,"room":{RoomInfo}}；连接正常但不在房间：{"connected":true,"in_room":false}；未连接/已断线：{"connected":false,"in_room":false}。
- list_rooms 返回：{"rooms":[RoomListing...]}。
- request：成功 out_data 由原生分配，调用方用 galaxy_client_free_bytes 释放；失败 out_data=NULL, out_len=0。
- poll_request：从队列取一条服务器推送的中继入站请求。返回 1 表示取到；0 表示暂无；负数错误。out_source_ip 为虚拟 IPv4 字符串；out_port 为对方访问的本机虚拟端口；out_data 是未压缩后的完整 C# 请求信封。若 data_cap 不足返回 -8 且不弹出（out_len 给出所需大小）。队列有上限（如 64），满时原生自动回错误。
- respond：id 来自 poll_request；发送 C# 响应信封（未压缩），原生压缩后回传；返回 0。id 不存在/已超时返回负值。
- 线程模型：控制类函数、poll_request、respond、refresh 由 C# 主线程或串行调用；request 可在工作线程并发调用；所有 FFI 函数内部线程安全，connect/create/join 等串行化。
- 原生库不得 panic 跨 FFI；用 catch_unwind 包裹或保证不 panic。

## 6. C# 集成约定（供实现参考）

- ServerNet（静态类，Coop/native/ServerNet.cs）负责加载 galaxy_client.dll、封装 P/Invoke、保存连接/房间状态、提供 Connect/CreateRoom/JoinRoom/PublishSeats/Refresh/Request/LeaveRoom、虚拟监听注册与主线程 Pump。
- Wire.Server 委托由 ServerNet 安装；Wire.Exchange 只走 ServerNet（不再有 TcpClient）。RoomServer 不再使用 TcpListener，构造时向 ServerNet 注册虚拟端口，Tick 时从队列取请求并处理。
- 服务端信封/重放校验在 ServerNet 或 ServerWire 中实现（见 2.4）。C# 传入/返回给原生层的是完整信封（已 HMAC），原生层只做压缩/中继。
- UI：主菜单多人面板增加“连接服务器”；连接后创建房间/加入房间；房主创建房间后调用 BeginFour(true) 并发布前 max_players-1 个席位码；访客加入服务器房间后用服务端返回的 host_ip + my_seat_code 调用 JoinFour(hostIp, seatCode, null)。
- 不再暴露 TCP 直连按钮；Steam 路径保留。

## 7. 安全防护清单

- 传输：QUIC + TLS 1.3；证书指纹固定；无 0-RTT。
- 身份/访问：房间 ID 在列表中公开（2 位字母 + 9 位数字，用于搜索/展示）；房间密码 Argon2id（无密码房间可直连）、可选服务器创建密钥（常量时间比较）、每 IP 认证失败封禁。
- 防滥用：每 IP 连接数、全局连接/房间/成员上限、每成员中继消息/字节令牌桶、控制 RPC 速率限制、并发流上限、payload/控制帧上限、超时与空闲清理、房间空闲回收。
- 输入：严格长度/字符集/范围校验；昵称/房间名去控制字符；席位码格式；房间 ID 规范化；bincode 有界反序列化；zstd 解压上限防 zip bomb。
- 隔离：成员只能中继给同房间其他成员；不能给自己；非房主不能发布席位；断线/房主离开清理；座位不回收防顶替。
- 隐私：日志不记录密码、密钥、完整席位码、payload；仅记录 IP、房间 ID 短标识、计数和错误类型。
- 部署：默认只开 UDP；提供 systemd 安全加固、Docker 非 root、只读根文件系统建议；配置示例提示修改 create_key、public_host、防火墙只放行 UDP 端口。

## 8. 限制

- 无头服务器不运行游戏逻辑；房主必须在线。房主掉线房间关闭。
- v1 不实现服务器侧跨重启房间恢复/账号体系；重连依赖房主重新建房。
- v1 不实现服务器不可见的 E2E 加密；服务器可见中继 payload 明文（HMAC 防篡改）。自建可信服务器可接受；如需要可后续增加。

## 9. 实现备注（v1）

- `ClientMsg::Hello` 额外携带 `nickname`（原草案遗漏；服务器据此填充成员昵称）。
- 中继入站帧 `0x11` 额外携带 `dest_port: u16`，供客户端原生层把请求分发到正确的本地虚拟端口；C ABI 不变。
- 自签证书以 PEM 保存在 `data_dir/cert.pem` 与 `key.pem`；连接串中的指纹为证书 DER 的 SHA-256。
- 服务器房间要求满员后才能开始游戏，防止未使用席位在开局后被占用；座位不回收。
- 服务器不运行游戏模拟；房主掉线会关闭房间（不支持无房主的离线续玩）。
- 新增 FFI 的 `stats` JSON 采用 `galaxy-client` 的 `ClientStats` 字段（raw_bytes_sent / wire_bytes_sent 等）；C# 端同时兼容旧别名。
