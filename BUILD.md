# 构建说明（服务器版）

本仓库已经包含构建脚本；在另一台 Windows 机器上按下面步骤即可生成客户端模组。

## 1. 构建环境

- Windows 10/11 x64
- **Steam 版《缺氧》+《眼冒金星》DLC，游戏构建必须是 766861**（构建脚本会校验关键程序集的 SHA-256；版本不同会报 `Unsupported binary`）。
- **PowerShell 7.2+**（`pwsh`，不是系统自带的 Windows PowerShell 5.1）。
  - 安装：`winget install --id Microsoft.PowerShell --source winget`
- **Rust stable**（需要 `cargo`；客户端原生库 `galaxy_client.dll` 由 Rust 编译）。
  - 安装：`winget install --id Rustlang.Rustup --source winget`，或从 https://rustup.rs 安装。
  - 新开终端后执行 `cargo --version` 确认可用。
- 不需要安装 .NET SDK；脚本使用系统自带的 .NET Framework 4.x `csc.exe`。

## 2. 构建客户端（最常用）

在仓库根目录执行：

```powershell
cd <仓库目录>\GalaxyNativePreview
.\Build-Client.ps1
```

等价于直接运行上游脚本：

```powershell
.\Coop\native\Build.ps1
```

脚本会：
1. 通过 Steam 注册表 / `OGT_STEAM` / 常见 Steam 库位置找到缺氧安装目录并校验构建；
2. 检查 Locale 文案完整性；
3. 在 `rust/` 下执行 `cargo build --release -p galaxy-client-ffi`；
4. 编译 C# 模组，并把 `galaxy_client.dll`、`GalaxyServer.txt`、`mod.yaml`、`mod_info.yaml` 复制到输出目录。

输出目录：

```text
build\native-coop\GalaxyNativePreview\
  GalaxyNativePreview.dll
  galaxy_client.dll
  GalaxyServer.txt
  mod.yaml
  mod_info.yaml
```

安装：关闭游戏，把整个 `GalaxyNativePreview` 文件夹复制到：

```text
%USERPROFILE%\Documents\Klei\OxygenNotIncluded\mods\Local\GalaxyNativePreview\
```

然后启动游戏，在模组列表启用 **Galaxy Together**，并启用《眼冒金星》。

## 3. 只构建服务端（不需要缺氧）

如果只是想编译/更新 Rust 服务端：

```powershell
.\Build-Server.ps1
```

或者：

```powershell
.\Build-All.ps1 -ServerOnly
```

输出：`rust\dist\galaxy-server.exe`（以及 `galaxy_server.exe` 别名），配置示例在 `rust\deploy\server.example.json`。

Linux 服务端：

```bash
cd rust
cargo build --release --locked -p galaxy-server
sudo install -Dm755 target/release/galaxy-server /usr/local/bin/galaxy-server
```

或使用 `rust/deploy/Dockerfile`。

## 4. 一键构建客户端 + Windows 服务端

```powershell
.\Build-All.ps1
```

## 5. 当前默认服务器

`Coop/native/GalaxyServer.txt` 已写入当前部署的服务器连接串，构建时会复制到输出目录，客户端大厅会自动预填：

```text
galaxy://jihuang.youyishe.vip:4433#337b776cf4933cbd38437ed9878e29f8cd123fa69c9aff31e6daddcecc5f4529
```

创建房间密钥由管理员单独发给房主（不要写进客户端或公开仓库）。

## 6. 常见问题

- **`Missing ONI Steam installation (457140)`**：Steam 未安装或不在默认库。可设置环境变量后重试：
  ```powershell
  $env:OGT_STEAM = 'D:\SteamLibrary\SteamApps\common\OxygenNotIncluded'
  .\Build-Client.ps1
  ```
- **`Unsupported binary ...`**：游戏不是构建 766861。请确认 Steam 版本/测试分支与上游模组一致；否则需要更新源码适配。
- **`Rust cargo is required`**：未安装 Rust 或新终端里 `cargo` 不在 PATH；重开终端，或把 `%USERPROFILE%\.cargo\bin` 加入 PATH。
- **`galaxy_client.dll` 缺失**：先确认 `Build-Client.ps1` 中 Rust 构建没有报错；`galaxy_client.dll` 必须与 `GalaxyNativePreview.dll` 放在同一目录。
- **`Check-Locale.ps1` 报缺英文**：说明新增 UI 文案没有加入 `Coop/native/Locale.cs`；本分支已补齐，若自行改 UI 需同步补翻译。
- **PowerShell 提示版本不足**：请用 `pwsh` 运行，不要用 `powershell.exe`（5.1）。

## 7. 验证

构建完成后进入游戏：

1. 主菜单打开「联机」→「联机大厅」；
2. 点击「连接服务器」，地址应已自动填入当前服务器；
3. 点击「连接服务器」后应看到房间列表，可搜索房间 ID/名称；
4. 创建房间：填写房间名、人数上限、是否设置密码、服务器创建密钥；创建后自动生成 2 位字母 + 9 位数字的房间 ID；
5. 好友在列表里对无密码房间点「直接加入」，有密码房间点「输入密码」；
6. 房主等满员后开始游戏。

## 8. 脚本位置

| 脚本 | 用途 |
| --- | --- |
| `Build-Client.ps1` | 仓库根目录一键构建客户端 |
| `Coop/native/Build.ps1` | 上游构建脚本（已加入 Rust 客户端库构建和默认服务器文件复制） |
| `Build-Server.ps1` | 构建 Windows 服务端 |
| `Build-All.ps1` | 客户端 + 服务端一键构建，支持 `-ClientOnly` / `-ServerOnly` |
| `rust/deploy/Dockerfile` | Linux 服务端 Docker 构建 |

更详细的服务器部署见 [docs/SERVER_DEPLOY.md](docs/SERVER_DEPLOY.md)。
