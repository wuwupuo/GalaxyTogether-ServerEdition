using System;
using System.Collections.Generic;
using System.Threading.Tasks;
using UnityEngine;

namespace GalaxyCoop.Native
{
    public sealed partial class SteamLobby
    {
        private bool serverOpen;
        private int serverPage; // 0 connect, 1 create, 2 join, 3 list
        private string serverAddress = "";
        private string serverAccessKey = "";
        private string serverPassword = "";
        private string serverRoomName = "";
        private string serverJoinCode = "";
        private string serverJoinPassword = "";
        private string serverNickname = "";
        private string serverError = "";
        private string serverBusy = "";
        private string serverLinkError = "";
        private int serverMaxPlayers = 4;
        private Task serverTask;
        private int serverTaskKind;
        private string serverTaskError;
        private List<ServerNet.ServerRoomListing> serverRooms;
        private float serverNextRefresh;
        private bool serverTaskAutoRefresh;

        internal void OpenServerPanel()
        {
            LeaveField();
            tcpForm = 0;
            showFriends = false;
            serverError = "";
            serverLinkError = "";
            if (serverAddress.Length == 0) serverAddress = ServerNet.DefaultAddress;
            if (serverNickname.Length == 0) serverNickname = NativeMod.LocalNickname;
            serverOpen = true;
            serverPage = ServerNet.Connected ? 1 : 0;
            if (ServerNet.Connected && serverRooms == null && serverTask == null) StartServerList();
        }

        internal void CloseServerPanel()
        {
            LeaveField();
            serverOpen = false;
            serverError = "";
        }

        private int ServerPlayerLimit()
        {
            int max = ServerNet.MaxMembersPerRoom;
            if (max < 2 || max > 8) max = 8;
            return max;
        }

        private void StartServerTask(int kind, string busy, Action action, bool autoRefresh = false)
        {
            if (serverTask != null) return;
            serverTaskKind = kind;
            serverTaskError = null;
            serverTaskAutoRefresh = autoRefresh;
            if (!autoRefresh) serverBusy = busy;
            serverTask = Task.Run(delegate
            {
                try { action(); }
                catch (Exception ex) { serverTaskError = ex.GetBaseException().Message; }
            });
        }

        private void StartServerConnect()
        {
            string address = (serverAddress ?? "").Trim();
            string nickname = NativeMod.CleanNickname(serverNickname ?? "");
            if (address.Length == 0) { serverError = "请填写服务器连接串"; return; }
            if (nickname.Length == 0) { serverError = "请填写昵称"; return; }
            try { NativeMod.SetNickname(nickname); } catch (Exception ex) { serverError = ex.GetBaseException().Message; return; }
            serverNickname = nickname;
            serverError = "";
            LeaveField();
            StartServerTask(1, "正在连接服务器…", delegate
            {
                ServerNet.Connect(address, "", nickname, 12000);
                serverRooms = ServerNet.ListRooms(5000);
            });
        }

        private void StartServerList()
        {
            if (!ServerNet.Connected || serverTask != null) return;
            StartServerTask(4, "正在获取房间列表…", delegate { serverRooms = ServerNet.ListRooms(5000); });
        }

        private void StartServerCreate()
        {
            if (serverTask != null) return;
            string name = (serverRoomName ?? "").Trim();
            if (name.Length == 0) { serverError = "请填写房间名称"; return; }
            if (serverMaxPlayers < 2) serverMaxPlayers = 2;
            if (serverMaxPlayers > ServerPlayerLimit()) serverMaxPlayers = ServerPlayerLimit();
            string password = serverPassword ?? "";
            if (password.Length > 64) { serverError = "房间密码过长"; return; }
            serverError = "";
            LeaveField();
            StartServerTask(2, "正在创建服务器房间…", delegate
            {
                ServerNet.CreateRoom(name, password, serverMaxPlayers, serverAccessKey ?? "", 15000);
            });
        }

        private void StartServerJoin()
        {
            if (serverTask != null) return;
            string code = (serverJoinCode ?? "").Trim();
            if (code.Length == 0) { serverError = "请填写房间码"; return; }
            serverError = "";
            LeaveField();
            StartServerTask(3, "正在加入服务器房间…", delegate
            {
                ServerNet.JoinRoom(code, serverJoinPassword ?? "", 15000);
            });
        }

        private void CompleteServerTask()
        {
            Task task = serverTask;
            if (task == null || !task.IsCompleted) return;
            serverTask = null;
            int kind = serverTaskKind;
            bool auto = serverTaskAutoRefresh;
            serverTaskAutoRefresh = false;
            string error = serverTaskError;
            serverTaskError = null;
            if (auto)
            {
                if (error != null) serverLinkError = error;
                else if (!ServerNet.InRoom) { serverLinkError = "服务器房间已关闭"; HandleServerRoomClosed(); }
                else serverLinkError = "";
                return;
            }
            serverBusy = "";
            if ((kind == 2 || kind == 3) && (!serverOpen || NativeMod.ClosingRoom))
            {
                // The panel was closed (or the room is shutting down) while the
                // server call was in flight. Do not start a game room silently.
                try { ServerNet.LeaveRoom(800); } catch (Exception) { }
                return;
            }
            if (error != null)
            {
                if (kind == 5) { serverLinkError = error; return; }
                serverError = error;
                if (kind == 2 || kind == 3)
                {
                    try { ServerNet.LeaveRoom(800); } catch (Exception) { }
                }
                return;
            }
            if (kind == 1)
            {
                serverPage = 1;
                serverError = "";
                serverLinkError = "";
                int max = ServerPlayerLimit();
                if (serverMaxPlayers > max) serverMaxPlayers = max;
                if (serverRooms == null) StartServerList();
            }
            else if (kind == 2)
            {
                try
                {
                    NativeMod.BeginServerFour();
                    serverOpen = false;
                    serverError = "";
                    fourError = "";
                    serverLinkError = "";
                }
                catch (Exception ex)
                {
                    serverError = ex.GetBaseException().Message;
                    try { ServerNet.LeaveRoom(800); } catch (Exception) { }
                }
            }
            else if (kind == 3)
            {
                try
                {
                    NativeMod.JoinServerFour();
                    serverOpen = false;
                    serverError = "";
                    fourError = "";
                    serverLinkError = "";
                }
                catch (Exception ex)
                {
                    serverError = ex.GetBaseException().Message;
                    try { ServerNet.LeaveRoom(800); } catch (Exception) { }
                }
            }
            else if (kind == 5)
            {
                if (!ServerNet.InRoom) { serverLinkError = "服务器房间已关闭"; HandleServerRoomClosed(); }
                else serverLinkError = "";
            }
        }

        private void HandleServerRoomClosed()
        {
            if (NativeMod.FourActive && !NativeMod.ClosingRoom)
            {
                try { FourFailure("与服务器的连接已断开"); }
                catch (Exception) { }
            }
        }

        private void PollServer()
        {
            CompleteServerTask();
            if (serverTask == null && ServerNet.InRoom && Time.realtimeSinceStartup >= serverNextRefresh)
            {
                serverNextRefresh = Time.realtimeSinceStartup + 3f;
                StartServerTask(5, "", delegate { ServerNet.Refresh(2500); }, true);
            }
        }

        private void ServerDisconnect()
        {
            if (serverTask != null) return;
            LeaveField();
            try { ServerNet.Disconnect(); } catch (Exception) { }
            serverPage = 0;
            serverRooms = null;
            serverBusy = "";
            serverError = "";
            serverLinkError = "";
        }

        private string ServerInput(Rect area, string control, string value, int limit)
        {
            GUI.SetNextControlName(control);
            return GUI.TextField(area, value ?? "", limit, field);
        }

        private void ServerFieldCaption(float y, string label, string hint)
        {
            Text(new Rect(20, y, 300, 26), label, muted, 14);
            if (!string.IsNullOrEmpty(hint)) Text(new Rect(250, y, 276, 26), hint, muted, 13, TextAnchor.MiddleRight);
        }

        private void ServerConnectPage()
        {
            Band(94, "连接服务器", "QUIC / UDP / TLS 1.3 · 不使用 TCP");
            if (serverBusy.Length > 0)
            {
                Text(new Rect(20, 132, 502, 30), serverBusy, mint, 15, TextAnchor.MiddleCenter, true);
                return;
            }
            ServerFieldCaption(168, "服务器地址", "host:port#证书指纹");
            serverAddress = ServerInput(new Rect(16, 196, 510, 38), "GTsrvAddress", serverAddress, 300);
            Caption(new Rect(20, 236, 502, 26), "向服务器管理员索取连接串（server.info），例如 galaxy://你的域名:4433#指纹。", 3, 13);
            ServerFieldCaption(270, "我的昵称", "可自由填写，最多 16 字符");
            serverNickname = ServerInput(new Rect(16, 298, 510, 36), "GTsrvNick", serverNickname, 16);
            EditMode(GUI.GetNameOfFocusedControl() == "GTsrvAddress" || GUI.GetNameOfFocusedControl() == "GTsrvNick");
            if (serverError.Length > 0) Text(new Rect(20, 344, 502, 44), serverError, amber, 14);
            if (KeyButton(new Rect(16, 402, 510, 42), "连接服务器", true, true))
            {
                LeaveField();
                StartServerConnect();
            }
            Text(new Rect(22, 452, 498, 40), "连接后可以创建或加入房间。游戏流量走加密 QUIC，自动压缩，房间码与密码由服务器校验。", muted, 13, TextAnchor.MiddleCenter);
            return;
        }

        private void ServerCreatePage()
        {
            Text(new Rect(20, 142, 502, 28), "创建房间后直接进入多人游戏大厅", light, 15);
            ServerFieldCaption(178, "房间名称", "最多 32 字符");
            serverRoomName = ServerInput(new Rect(16, 204, 510, 36), "GTsrvRoomName", serverRoomName, 32);
            ServerFieldCaption(248, "房间密码", "可选，建议设置");
            serverPassword = HiddenCode(new Rect(16, 274, 510, 36), "GTsrvPass", serverPassword ?? "", 64);
            Text(new Rect(20, 320, 150, 30), "人数上限", muted, 14);
            if (Hit(new Rect(146, 320, 42, 30), "－", tile, light, 16)) { serverMaxPlayers = Math.Max(2, serverMaxPlayers - 1); LeaveField(); }
            Text(new Rect(190, 320, 78, 30), serverMaxPlayers + " 人", light, 16, TextAnchor.MiddleCenter, true);
            if (Hit(new Rect(270, 320, 42, 30), "＋", tile, light, 16)) { serverMaxPlayers = Math.Min(ServerPlayerLimit(), serverMaxPlayers + 1); LeaveField(); }
            Text(new Rect(322, 320, 200, 30), "含房主，2–" + ServerPlayerLimit() + " 人", muted, 13, TextAnchor.MiddleRight);
            ServerFieldCaption(356, "服务器创建密钥", ServerNet.CreateKeyRequired ? "此服务器要求填写" : "服务器未要求可留空");
            serverAccessKey = HiddenCode(new Rect(16, 382, 510, 34), "GTsrvKey", serverAccessKey ?? "", 128);
            EditMode(GUI.GetNameOfFocusedControl() == "GTsrvRoomName" || GUI.GetNameOfFocusedControl() == "GTsrvPass" || GUI.GetNameOfFocusedControl() == "GTsrvKey");
            if (serverError.Length > 0) Text(new Rect(20, 420, 502, 34), serverError, amber, 14);
            if (KeyButton(new Rect(16, 452, 510, 40), "创建房间并进入大厅", true, true))
            {
                LeaveField();
                StartServerCreate();
            }
        }

        private void ServerJoinPage()
        {
            Text(new Rect(20, 142, 502, 28), "输入房主给你的房间码，服务器会分配席位", light, 15);
            ServerFieldCaption(178, "房间码", "8 位字母数字");
            serverJoinCode = ServerInput(new Rect(16, 204, 510, 38), "GTsrvCode", serverJoinCode, 24);
            ServerFieldCaption(250, "房间密码", "若房主设置了密码");
            serverJoinPassword = HiddenCode(new Rect(16, 276, 510, 36), "GTsrvJoinPass", serverJoinPassword ?? "", 64);
            EditMode(GUI.GetNameOfFocusedControl() == "GTsrvCode" || GUI.GetNameOfFocusedControl() == "GTsrvJoinPass");
            if (serverError.Length > 0) Text(new Rect(20, 324, 502, 40), serverError, amber, 14);
            if (KeyButton(new Rect(16, 378, 510, 42), "加入房间", true, true))
            {
                LeaveField();
                StartServerJoin();
            }
            Text(new Rect(22, 432, 498, 58), "加入后会自动连接房主，无需再填写房主 IP 或席位码。房间码相当于门牌号，请只发给信任的朋友。", muted, 13, TextAnchor.MiddleCenter);
        }

        private void ServerListPage()
        {
            if (KeyButton(new Rect(16, 144, 154, 34), "刷新房间列表", serverTask == null)) StartServerList();
            Text(new Rect(184, 144, 342, 34), serverTask != null && serverTaskKind == 4 ? "正在刷新…" : "列表不显示房间码", muted, 13, TextAnchor.MiddleRight);
            var rooms = serverRooms;
            if (rooms == null || rooms.Count == 0)
            {
                Text(new Rect(20, 210, 502, 60), rooms == null ? "正在获取…" : "当前没有公开房间", muted, 16, TextAnchor.MiddleCenter);
                return;
            }
            float y = 188;
            int shown = 0;
            foreach (ServerNet.ServerRoomListing room in rooms)
            {
                if (shown >= 5) break;
                Block(new Rect(16, y, 510, 48), tile);
                Text(new Rect(26, y + 2, 230, 22), room.Name, light, 15, TextAnchor.MiddleLeft, true);
                Text(new Rect(26, y + 23, 260, 22), "房主 " + room.Host, muted, 13);
                Text(new Rect(292, y + 2, 122, 22), room.Players + " / " + room.MaxPlayers + " 人", room.SeatsReady ? mint : amber, 14, TextAnchor.MiddleRight);
                Text(new Rect(292, y + 23, 122, 22), room.SeatsReady ? "可加入" : "准备中", muted, 13, TextAnchor.MiddleRight);
                Text(new Rect(420, y + 2, 98, 22), room.HasPassword ? "有密码" : "无密码", room.HasPassword ? amber : muted, 13, TextAnchor.MiddleRight);
                Text(new Rect(420, y + 23, 98, 22), "需房间码", muted, 13, TextAnchor.MiddleRight);
                y += 52;
                shown++;
            }
            Text(new Rect(22, 456, 498, 36), "为防陌生人加入，列表不显示房间码；请向房主索取。", muted, 13, TextAnchor.MiddleCenter);
        }

        private void ServerPanel()
        {
            WindowTitle("服务器联机");
            if (serverLinkError.Length > 0 && !ServerNet.Connected)
                Text(new Rect(20, 48, 502, 26), serverLinkError, amber, 14, TextAnchor.MiddleCenter, true);
            if (!ServerNet.Connected)
            {
                if (serverPage != 0) serverPage = 0;
                ServerConnectPage();
                if (KeyButton(new Rect(422, 52, 100, 32), "返回")) CloseServerPanel();
                return;
            }
            // Connected header.
            Text(new Rect(18, 48, 340, 30), ServerNet.ServerName, light, 16, TextAnchor.MiddleLeft, true);
            if (KeyButton(new Rect(408, 50, 114, 32), "断开连接", serverTask == null))
            {
                ServerDisconnect();
                return;
            }
            if (serverBusy.Length > 0 && serverTaskKind != 5)
            {
                Text(new Rect(20, 110, 502, 50), serverBusy, mint, 16, TextAnchor.MiddleCenter, true);
                if (KeyButton(new Rect(16, 420, 510, 40), "返回")) CloseServerPanel();
                return;
            }
            if (ServerNet.InRoom)
            {
                Text(new Rect(20, 128, 502, 40), "已加入服务器房间", mint, 17, TextAnchor.MiddleCenter, true);
                Text(new Rect(20, 176, 502, 34), "房间码  " + ServerNet.RoomCode, light, 20, TextAnchor.MiddleCenter, true);
                Text(new Rect(20, 224, 502, 30), ServerNet.StatsLine(), muted, 13, TextAnchor.MiddleCenter);
                if (KeyButton(new Rect(16, 300, 246, 42), "返回房间", true, true)) CloseServerPanel();
                if (KeyButton(new Rect(280, 300, 246, 42), "离开房间", serverTask == null))
                {
                    ServerNet.LeaveRoom(1500);
                    serverPage = 1;
                }
                return;
            }
            for (int i = 0; i < 3; i++)
            {
                int page = i + 1;
                if (Page(new Rect(16 + i * 171, 94, 167, 36), i == 0 ? "创建房间" : i == 1 ? "加入房间" : "房间列表", serverPage == page))
                {
                    LeaveField();
                    serverError = "";
                    serverPage = page;
                    if (page == 3 && serverRooms == null) StartServerList();
                }
            }
            if (serverPage == 1) ServerCreatePage();
            else if (serverPage == 2) ServerJoinPage();
            else if (serverPage == 3) ServerListPage();
            else serverPage = 1;
            if (serverTask == null && KeyButton(new Rect(422, 142, 100, 30), "返回")) CloseServerPanel();
        }
    }
}
