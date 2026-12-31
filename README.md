# Galaxy Together 服务器版 | GalaxyNativePreview Server Edition

《缺氧：眼冒金星》多人联机模组 **Galaxy Together** 的服务器化分支：各自开荒、跨星合作，并新增独立的 Rust QUIC 中继服务器、客户端「连接服务器」入口、房间列表/搜索、房间 ID、可选密码与自动席位分配。

- **本仓库**：[wuwupuo/GalaxyTogether-ServerEdition](https://github.com/wuwupuo/GalaxyTogether-ServerEdition)
- **上游原版仓库**：[xiaoxiaoOvO2659/GalaxyNativePreview](https://github.com/xiaoxiaoOvO2659/GalaxyNativePreview)
- **上游原版发布**：[V0.3.137](https://github.com/xiaoxiaoOvO2659/GalaxyNativePreview/releases/tag/v0.3.137)
- **原版玩法与更新说明**：[CHANGELOG-0.3.137.md](CHANGELOG-0.3.137.md) · [安装与联机说明](Coop/native/TRIAL.md)
- **本仓库定位**：非官方服务器版扩展。保留上游 Steam P2P 联机；把原版直连 TCP 替换为 QUIC/UDP 中心服务器模式；服务器与客户端原生库均使用 Rust；模组界面/游戏逻辑仍为 C#。

## 项目介绍 | About This Fork

上游 **Galaxy Together** 让 2–4 名（5+ 实验性）玩家在《缺氧：眼冒金星》中各自经营小行星，并通过跨星运输、复制人派遣、聊天和协作共同发展。本分支在此基础上增加了“官方服务器”式的联机体验：

| 模块 | 说明 |
| --- | --- |
| Rust 服务端 `galaxy-server` | 只监听 UDP 的 QUIC 服务器：房间、密码校验、席位分配、中继、限流、封禁、TLS 1.3 |
| Rust 客户端原生库 `galaxy_client.dll` | 通过 P/Invoke 提供 QUIC 传输；BBR、zstd 压缩、二进制帧、证书指纹固定、端到端 HMAC |
| C# 模组 | 新增「连接服务器」大厅：房间列表、搜索房间 ID/名称、自起房间名、2 位字母 + 9 位数字房间 ID、可选密码/无密码直连、自动分配席位 |
| 安全 | 创建密钥、Argon2id 房间密码、每 IP/每成员限流、认证失败封禁、房间隔离、payload 上限、HMAC 防篡改 |
| 省流 | QUIC 多路复用 + BBR + zstd + 压缩统计；不使用 TCP |

- 已部署测试服务器：`galaxy://jihuang.youyishe.vip:4433#337b776cf4933cbd38437ed9878e29f8cd123fa69c9aff31e6daddcecc5f4529`
- 已验证的 Windows 客户端发布包：[release/GalaxyTogether-ServerEdition-0.3.137-windows-x64.zip](release/GalaxyTogether-ServerEdition-0.3.137-windows-x64.zip)
- 构建说明：[BUILD.md](BUILD.md) · 服务端部署：[docs/SERVER_DEPLOY.md](docs/SERVER_DEPLOY.md) · 设计：[docs/SERVER_DESIGN.md](docs/SERVER_DESIGN.md) · 测试报告：[docs/TEST_REPORT.md](docs/TEST_REPORT.md)

## 上游原版说明 | Upstream

各自开荒，跨星合作。 [更新说明 / Release notes](CHANGELOG-0.3.137.md)

[上游原版下载 / Upstream Download V0.3.137](https://github.com/xiaoxiaoOvO2659/GalaxyNativePreview/releases/tag/v0.3.137) · [安装与联机说明](Coop/native/TRIAL.md)

## 服务器版（本分支新增）| Dedicated Relay Server Edition

本分支在原版模组上增加了**中心服务器联机**：

- 新增 Rust 服务端 `galaxy-server`：UDP-only QUIC 服务器，负责房间、鉴权、限流和中继；不监听 TCP。
- 新增 Rust 客户端原生库 `galaxy_client.dll`：游戏数据与房间控制全部走 **QUIC/UDP + TLS 1.3**，不再使用 TCP 直连。
- 多人面板新增「连接服务器」：进入服务器先看到房间列表，可按房间 ID/名称搜索；创建房间可自起房间名，自动生成「2 位字母 + 9 位数字」房间 ID；房间可设密码，无密码房间可直接连接；好友加入时服务器自动分配席位并连接房主。
- 安全：证书指纹固定、房间密码 Argon2id、可选服务器创建密钥、每 IP/每成员限流、认证失败封禁、房间隔离、payload 上限、端到端 HMAC 防篡改。
- 省流：QUIC 多路复用 + BBR 拥塞控制 + 二进制帧 + zstd 自动压缩 + 压缩统计；仅 UDP，无 TCP 握手与队头阻塞。
- 已部署实例：`galaxy://jihuang.youyishe.vip:4433#337b776cf4933cbd38437ed9878e29f8cd123fa69c9aff31e6daddcecc5f4529`（创建密钥请向服务器管理员索取；客户端已通过 `Coop/native/GalaxyServer.txt` 预填）。
- 已构建好的 Windows 客户端包：[release/GalaxyTogether-ServerEdition-0.3.137-windows-x64.zip](release/GalaxyTogether-ServerEdition-0.3.137-windows-x64.zip)（已验证可连接当前服务器）。
- 构建客户端/服务端见 [BUILD.md](BUILD.md)；服务器部署见 [服务器部署与使用](docs/SERVER_DEPLOY.md)，设计见 [设计说明](docs/SERVER_DESIGN.md)。

注意：服务器不运行游戏模拟，房主仍需在线；v1 服务器房间需满员后开始，且旧版双人 TCP 配对存档暂不支持服务器续玩。Steam P2P 路径保留。

Steam P2P 无法连接时会自动尝试 Lobby 备用通道。请所有玩家更新到同一版本。

Start on separate asteroids. Build a colony network together. If Steam P2P fails, the mod tries the Lobby channel automatically. All players should update together.

在《缺氧：眼冒金星》中和朋友联机。每位玩家从各自的小行星开局，经营自己的殖民地。发展起来后，可以跨星输送物资、派遣复制人。朋友暂时下线时，你也可以继续玩自己的殖民地。

Play Oxygen Not Included: Spaced Out! with friends. Each player starts on a separate asteroid and runs their own colony. As your colonies grow, you can send supplies and Duplicants between them. When a friend goes offline, you can keep playing your own colony.

## 用已有存档开启联机 | Turn an Existing Save into a Multiplayer Game

你甚至可以将已有的单人存档转换为多人存档，邀请朋友加入你已经建好的殖民地，一起继续玩。

You can even convert an existing single-player save into a multiplayer save. Invite friends to join the colony you’ve already built and pick up where you left off.

## 演示说明视频 / Video walkthrough

点击观看演示 / Watch the walkthrough: https://steamcommunity.com/linkfilter/?u=https%3A%2F%2Fwww.bilibili.com%2Fvideo%2FBV1YKSAzzEbR%2F

## 主要功能 | Features

### 2–4 人常规联机，5 人及以上实验性支持 / 2–4 standard, 5+ experimental

支持 Steam 房间和 QUIC 服务器房间；TCP 直连入口已移除。页面演示为双人实机录制。

Host a Steam lobby or a server room over QUIC; direct TCP hosting has been removed. The gameplay footage shows a two-player session.

### 分星开局 / Separate starting asteroids

大家先加入同一个房间，再各自选择起始小行星。同款星球也可一起开局，每人经营独立的星球。四人新档默认开启两组传送器，房主选择第一组，另外两人自动配对。

Join a lobby and pick your starting asteroids. You can choose the same type and still have separate worlds. New four-player games enable two teleporter pairs by default. The host chooses the first pair and the other two players pair automatically.

### 跨星协作 / Cross-colony cooperation

在自己经营的星球打开聊天，点击「请求协作」。在线队友可在 2 分钟内接受，随后在该星球挖掘、放置蓝图、铺管、取消工单或标记拆除。授权持续 30 分钟，双方可提前结束。按星球所有者的科技和材料核对，由当地复制人施工。仍可通过传送器跨星运送物资和复制人。

Open chat on your own asteroid and choose Request assist. Teammates have two minutes to accept. Helpers can dig, place blueprints, lay pipes, cancel orders and mark buildings for demolition on that asteroid for 30 minutes. Either side can end access early. Local Duplicants do the work using the owner’s research and materials. You can also transfer supplies and Duplicants through teleporters.

### 离线经营与续玩 / Offline play and resuming

暂时离线时，可以继续本地建造、生产和科研。读取同一局的本地存档即可自动重连。三、四人档中，房主缺席时，已配对的队友可自动直连、聊天。房主回来后优先尝试接回仍由队友保留的 Steam 房间。

Keep building, producing, and researching in your local colony while offline. Load your own save from the same session to reconnect automatically. In three- and four-player saves, paired guests can connect and chat while the host is away. A returning host first tries to reclaim the Steam lobby if teammates have kept it open.

### 共同回档点 / Shared rollback points

联机面板支持创建共同回档点，方便大家在需要时回到同一个进度节点。

Use the multiplayer panel to create a shared rollback point so everyone can return to the same point in the session.

## 如何开局 | Getting Started

所有玩家统一更新 Galaxy Together，启用「眼冒金星」。新局自动使用全员共有的游戏内容 DLC。续玩需具备存档要求的内容。

Update all clients together and enable Spaced Out! New games use shared gameplay DLC. Existing saves require the packs used by the save.

在主菜单左下角打开「联机」。房主创建 Steam 房间，或在「连接服务器」中创建服务器房间；其他玩家加入。

Open Multiplayer in the lower-left corner of the main menu. Have one player host a Steam or TCP lobby, then have everyone else join.

在房间里选择自己的起始小行星，确认传送器配对和其他开局设置后一起开始。

Choose your starting asteroid, check teleporter pairings and other settings, then start together.

## 联机提示 | Multiplayer Tips

跨星交割需要发送方和接收方同时在线。准备退出时，先确认交割已完成，并保存各自的进度。

Both the sender and receiver must be online for cross-colony transfers. Before leaving, check that any transfers are complete and save your progress.

选择「离线游玩」会停止自动连接。需要恢复时，在存档页点「一键重连」。

Offline play stops automatic connection attempts. Use Reconnect on the Saves tab to resume.

## 仓库说明 | Repository notes

当前版本 **V0.3.137**，联机协议 74。源码、根目录 DLL 与模组元数据版本一致。旧双人档可直接续玩。面板底部显示运行版本和存档模式。所有玩家请一起更新联机模组。本地模组列表无需完全相同。缺少可识别定义的只读物品会隐藏，可识别的交割中，可自动暂存缺失定义的普通货物，补齐模组后重试。

**v0.3.137** uses protocol 74. Update Galaxy Together on all peers. Local mod lists may differ. Unsupported items are hidden from subscribed views and the receiver can automatically retain unresolved cargo from recognized shipments for later recovery.

### 源码与构建 | Building from source

- [Coop/native](Coop/native) — 联机 Mod、游戏界面、Steam 与 QUIC 服务器通信及构建脚本
- [Coop/src](Coop/src) — 共享通信代码
- [Coop/multiplayer](Coop/multiplayer) — 可选的多人实验代码
- [P0/scripts](P0/scripts) — 本地游戏安装检测
- [rust](rust) — Rust 服务器、客户端原生库与 FFI；部署文件在 [rust/deploy](rust/deploy)
- [docs](docs) — 服务器设计与部署说明

在 Windows 上安装 Steam 版《缺氧》及《眼冒金星》，使用游戏构建 766861、PowerShell 7.2 以上版本和 Rust stable。进入仓库根目录运行以下命令。游戏程序集从本机安装目录引用；构建脚本会同时编译并复制 `galaxy_client.dll`。

On Windows, install Oxygen Not Included with Spaced Out! through Steam (build 766861). Run the following command in PowerShell 7.2 or later from the repository root.

```powershell
./Coop/native/Build.ps1
```

输出目录 / Output folder — `build/native-coop/GalaxyNativePreview`

Steam 创意工坊 | Steam Workshop: https://steamcommunity.com/sharedfiles/filedetails/?id=3859567349

## 上游与致谢 | Upstream & Credits

- **原版 Galaxy Together**：[xiaoxiaoOvO2659/GalaxyNativePreview](https://github.com/xiaoxiaoOvO2659/GalaxyNativePreview)，原作者 xiaoxiaoOvO2659。
- 本仓库是基于上游 V0.3.137 源码的非官方服务器版分支，新增 Rust QUIC 服务端、客户端原生传输、服务器大厅 UI 及相关构建/部署文档。
- 原版 Steam 创意工坊页面：https://steamcommunity.com/sharedfiles/filedetails/?id=3859567349
- 原版演示视频：https://www.bilibili.com/video/BV1YKSAzzEbR/
- 原版功能、更新日志与游戏内协议仍归属于上游项目；如本分支与上游存在差异，以本仓库文档为准。

## 许可证 | License

Copyright (C) 2026 xiaoxiaoOvO2659（上游原版）

本分支（服务器版）的修改同样以 GPL-3.0-only 发布，基于上游 GPL-3.0 源码；详见 [LICENSE](LICENSE)。

本次公开的 Galaxy Together V0.3.137 源码采用 [GNU 通用公共许可证第 3 版](LICENSE)（GPL-3.0-only）。此声明仅适用于本次发布的项目源码，不包含游戏、第三方依赖或其他版本的预编译文件。

The Galaxy Together v0.3.137 source code in this snapshot is licensed under the [GNU General Public License, version 3 only](LICENSE) (SPDX: GPL-3.0-only). This notice does not cover the game, third-party dependencies or prebuilt binaries of other versions.

This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY, without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU General Public License for more details.
