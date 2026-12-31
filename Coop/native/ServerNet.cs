using System;
using System.Collections.Generic;
using System.IO;
using System.Net;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Newtonsoft.Json;
using Newtonsoft.Json.Linq;

namespace GalaxyCoop.Native
{
    /// <summary>
    /// Client-side bridge to the Rust QUIC transport (galaxy_client.dll).
    /// Every gameplay request and every control RPC goes over QUIC/UDP; no TCP socket is opened.
    /// </summary>
    internal static class ServerNet
    {
        internal const int JsonCapacity = 64 * 1024;
        internal const int ErrorCapacity = 1024;
        internal const int MaxEnvelopeBytes = 4 * 1024 * 1024 + 4096;
        internal const int MaxListeners = 64;
        internal const int MaxQueuedPerPort = 64;

        private static readonly object gate = new object();
        private static bool loaded;
        private static IntPtr handle = IntPtr.Zero;
        private static string modFolder;
        private static string lastErrorFallback = "";

        private static bool connected;
        private static bool inRoom;
        private static bool host;
        private static string serverName = "";
        private static string motd = "";
        private static int maxMembersPerRoom = 8;
        private static bool createKeyRequired;
        private static int generation;
        private static string address = "";
        private static string fingerprint = "";
        private static ServerRoomInfo room;

        private static readonly Dictionary<int, bool> listeners = new Dictionary<int, bool>();
        private static readonly Dictionary<int, Queue<ServerRequest>> incoming = new Dictionary<int, Queue<ServerRequest>>();
        private static readonly byte[] pollBuffer = new byte[MaxEnvelopeBytes];
        private static readonly byte[] ipBuffer = new byte[64];

        internal sealed class ServerRoomInfo
        {
            internal string RoomCode = "", RoomName = "";
            internal int MaxPlayers;
            internal string HostIp = "", MyIp = "";
            internal int MySeat;
            internal string MySeatCode = "";
            internal bool SeatsReady;
            internal List<ServerMember> Members = new List<ServerMember>();
        }

        internal sealed class ServerMember
        {
            internal int Seat;
            internal string Nickname = "", Ip = "";
            internal bool Host;
        }

        internal sealed class ServerRoomListing
        {
            internal string RoomCode = "", Name = "", Host = "";
            internal int Players, MaxPlayers;
            internal bool HasPassword, SeatsReady;
        }

        internal sealed class ServerStats
        {
            internal long TxRaw, TxWire, RxRaw, RxWire, CompressedSaved;
        }

        internal sealed class ServerRequest
        {
            internal ulong Id;
            internal string SourceIp = "";
            internal int Port;
            internal byte[] Envelope;
        }

        internal static bool Loaded { get { EnsureLoaded(); return true; } }
        internal static bool Connected { get { return connected; } }
        internal static bool InRoom { get { return connected && inRoom; } }
        internal static bool IsHost { get { return host; } }
        internal static string ServerName { get { return serverName; } }
        internal static string Motd { get { return motd; } }
        internal static int MaxMembersPerRoom { get { return maxMembersPerRoom; } }
        internal static bool CreateKeyRequired { get { return createKeyRequired; } }
        internal static string Address { get { return address; } }
        internal static string Fingerprint { get { return fingerprint; } }
        internal static string RoomCode { get { return room == null ? "" : room.RoomCode; } }
        internal static string HostIp { get { return room == null ? "" : room.HostIp; } }
        internal static string MyIp { get { return room == null ? "" : room.MyIp; } }
        internal static int MySeat { get { return room == null ? 0 : room.MySeat; } }
        internal static string MySeatCode { get { return room == null ? "" : room.MySeatCode; } }
        internal static int MaxPlayers { get { return room == null ? 0 : room.MaxPlayers; } }
        internal static ServerRoomInfo Room { get { return room; } }
        internal static string LastRoomName { get { return room == null ? "" : room.RoomName; } }

        internal static string DefaultAddress
        {
            get
            {
                try
                {
                    string folder = ModFolder();
                    string path = Path.Combine(folder, "GalaxyServer.txt");
                    if (!File.Exists(path)) return "";
                    foreach (string raw in File.ReadAllLines(path))
                    {
                        string line = (raw ?? "").Trim();
                        if (line.Length == 0 || line.StartsWith("#", StringComparison.Ordinal)) continue;
                        return line;
                    }
                }
                catch (Exception) { }
                return "";
            }
        }

        internal static string ModFolder()
        {
            if (modFolder == null)
            {
                try { modFolder = Path.GetDirectoryName(typeof(ServerNet).Assembly.Location); }
                catch (Exception) { modFolder = ""; }
                if (modFolder == null) modFolder = "";
            }
            return modFolder;
        }

        internal static void EnsureLoaded()
        {
            if (loaded) return;
            lock (gate)
            {
                if (loaded) return;
                string folder = ModFolder();
                string path = Path.Combine(folder, "galaxy_client.dll");
                if (!File.Exists(path))
                    throw new IOException("缺少服务器联机组件 galaxy_client.dll，请重新安装模组");
                try { NativeMethods.SetDllDirectoryW(folder); } catch (Exception) { }
                IntPtr module = NativeMethods.LoadLibraryW(path);
                if (module == IntPtr.Zero)
                    throw new IOException("无法加载 galaxy_client.dll（错误 " + Marshal.GetLastWin32Error() + "）");
                handle = NativeMethods.galaxy_client_new();
                if (handle == IntPtr.Zero) throw new IOException("无法初始化服务器联机组件");
                GalaxyCoop.Wire.Server = ServerWire.Exchange;
                loaded = true;
            }
        }

        private static byte[] Z(string value)
        {
            byte[] text = Encoding.UTF8.GetBytes(value ?? "");
            byte[] result = new byte[text.Length + 1];
            Buffer.BlockCopy(text, 0, result, 0, text.Length);
            return result;
        }

        private static string ReadJson(byte[] buffer, UIntPtr length)
        {
            int n = checked((int)length.ToUInt64());
            if (n < 0 || n > buffer.Length) n = buffer.Length;
            while (n > 0 && buffer[n - 1] == 0) n--;
            return Encoding.UTF8.GetString(buffer, 0, n);
        }

        private static string ConnectJson(byte[] address, byte[] fingerprint, byte[] nickname, int timeoutMs)
        {
            EnsureLoaded();
            byte[] buffer = new byte[JsonCapacity];
            UIntPtr len;
            int rc = NativeMethods.galaxy_client_connect(handle, address, fingerprint, nickname, timeoutMs, buffer, (UIntPtr)buffer.Length, out len);
            if (rc != 0) throw new IOException("连接服务器失败：" + LastError());
            return ReadJson(buffer, len);
        }

        private static string CreateJson(byte[] name, byte[] password, int maxPlayers, byte[] key, int timeoutMs)
        {
            EnsureLoaded();
            byte[] buffer = new byte[JsonCapacity];
            UIntPtr len;
            int rc = NativeMethods.galaxy_client_create_room(handle, name, password, maxPlayers, key, timeoutMs, buffer, (UIntPtr)buffer.Length, out len);
            if (rc != 0) throw new IOException("创建服务器房间失败：" + LastError());
            return ReadJson(buffer, len);
        }

        private static string JoinJson(byte[] code, byte[] password, int timeoutMs)
        {
            EnsureLoaded();
            byte[] buffer = new byte[JsonCapacity];
            UIntPtr len;
            int rc = NativeMethods.galaxy_client_join_room(handle, code, password, timeoutMs, buffer, (UIntPtr)buffer.Length, out len);
            if (rc != 0) throw new IOException("加入服务器房间失败：" + LastError());
            return ReadJson(buffer, len);
        }

        private static string ListJson(int timeoutMs)
        {
            EnsureLoaded();
            byte[] buffer = new byte[JsonCapacity];
            UIntPtr len;
            int rc = NativeMethods.galaxy_client_list_rooms(handle, timeoutMs, buffer, (UIntPtr)buffer.Length, out len);
            if (rc != 0) throw new IOException("获取房间列表失败：" + LastError());
            return ReadJson(buffer, len);
        }

        private static string PublishJson(byte[] seats, int timeoutMs)
        {
            EnsureLoaded();
            byte[] buffer = new byte[JsonCapacity];
            UIntPtr len;
            int rc = NativeMethods.galaxy_client_publish_seats(handle, seats, timeoutMs, buffer, (UIntPtr)buffer.Length, out len);
            if (rc != 0) throw new IOException("发布席位失败：" + LastError());
            return ReadJson(buffer, len);
        }

        private static string RefreshJson(int timeoutMs)
        {
            EnsureLoaded();
            byte[] buffer = new byte[JsonCapacity];
            UIntPtr len;
            int rc = NativeMethods.galaxy_client_refresh(handle, timeoutMs, buffer, (UIntPtr)buffer.Length, out len);
            if (rc != 0) throw new IOException("刷新服务器房间失败：" + LastError());
            return ReadJson(buffer, len);
        }

        internal static string LastError()
        {
            if (handle == IntPtr.Zero) return lastErrorFallback;
            try
            {
                byte[] buffer = new byte[ErrorCapacity];
                UIntPtr len = NativeMethods.galaxy_client_last_error(handle, buffer, (UIntPtr)buffer.Length);
                string text = ReadJson(buffer, len);
                return text.Length == 0 ? (lastErrorFallback.Length == 0 ? "未知服务器错误" : lastErrorFallback) : text;
            }
            catch (Exception) { return lastErrorFallback; }
        }

        private static ServerRoomInfo ParseRoom(JToken token)
        {
            if (token == null || token.Type == JTokenType.Null) return null;
            var info = new ServerRoomInfo();
            info.RoomCode = (string)token["room_code"] ?? "";
            info.RoomName = (string)token["room_name"] ?? "";
            info.MaxPlayers = token["max_players"] == null ? 0 : (int)token["max_players"];
            info.HostIp = (string)token["host_ip"] ?? "";
            info.MyIp = (string)token["my_ip"] ?? "";
            info.MySeat = token["my_seat"] == null ? 0 : (int)token["my_seat"];
            info.MySeatCode = (string)token["my_seat_code"] ?? "";
            info.SeatsReady = token["seats_ready"] != null && (bool)token["seats_ready"];
            var members = token["members"] as JArray;
            if (members != null)
                foreach (JToken m in members)
                {
                    var member = new ServerMember();
                    member.Seat = m["seat"] == null ? 0 : (int)m["seat"];
                    member.Nickname = (string)m["nickname"] ?? "";
                    member.Ip = (string)m["ip"] ?? "";
                    member.Host = m["host"] != null && (bool)m["host"];
                    info.Members.Add(member);
                }
            return info;
        }

        private static void ApplyState(string json, bool allowNotInRoom)
        {
            JObject obj = JObject.Parse(json);
            bool isConnected = obj["connected"] != null && (bool)obj["connected"];
            bool isInRoom = obj["in_room"] != null && (bool)obj["in_room"];
            if (!isConnected)
            {
                connected = false;
                inRoom = false;
                room = null;
                return;
            }
            connected = true;
            if (!isInRoom)
            {
                inRoom = false;
                room = null;
                if (!allowNotInRoom) throw new IOException("服务器房间已关闭");
                return;
            }
            JToken roomToken = obj["room"];
            ServerRoomInfo info = ParseRoom(roomToken);
            if (info == null) throw new IOException("服务器返回了无效的房间信息");
            room = info;
            inRoom = true;
            host = info.MySeat == 1;
            if (info.MySeatCode.Length > 0 && !host) { /* guest seat code is already stored */ }
        }

        internal static void Connect(string serverAddress, string fingerprintOverride, string nickname, int timeoutMs)
        {
            EnsureLoaded();
            if (connected) Disconnect();
            lock (gate)
            {
                string fp = (fingerprintOverride ?? "").Trim();
                string json = ConnectJson(Z((serverAddress ?? "").Trim()), Z(fp), Z(nickname ?? ""), timeoutMs <= 0 ? 10000 : timeoutMs);
                JObject obj = JObject.Parse(json);
                serverName = (string)obj["server_name"] ?? "Galaxy Server";
                motd = (string)obj["motd"] ?? "";
                maxMembersPerRoom = obj["max_members_per_room"] == null ? 8 : (int)obj["max_members_per_room"];
                createKeyRequired = obj["create_key_required"] != null && (bool)obj["create_key_required"];
                address = (string)obj["address"] ?? (serverAddress ?? "");
                fingerprint = (string)obj["fingerprint"] ?? "";
                connected = true;
                inRoom = false;
                room = null;
                host = false;
                generation++;
            }
        }

        internal static void Disconnect()
        {
            if (!loaded || handle == IntPtr.Zero) { connected = false; inRoom = false; room = null; return; }
            lock (gate)
            {
                try { NativeMethods.galaxy_client_disconnect(handle); } catch (Exception) { }
                connected = false;
                inRoom = false;
                host = false;
                room = null;
                generation++;
                listeners.Clear();
                incoming.Clear();
            }
        }

        internal static ServerRoomInfo CreateRoom(string name, string password, int maxPlayers, string serverAccessKey, int timeoutMs)
        {
            EnsureLoaded();
            if (!connected) throw new IOException("尚未连接服务器");
            lock (gate)
            {
                string json = CreateJson(Z(name ?? ""), Z(password ?? ""), maxPlayers, Z(serverAccessKey ?? ""), timeoutMs <= 0 ? 15000 : timeoutMs);
                ApplyState(json, false);
                return room;
            }
        }

        internal static ServerRoomInfo JoinRoom(string code, string password, int timeoutMs)
        {
            EnsureLoaded();
            if (!connected) throw new IOException("尚未连接服务器");
            lock (gate)
            {
                string json = JoinJson(Z((code ?? "").Trim()), Z(password ?? ""), timeoutMs <= 0 ? 15000 : timeoutMs);
                ApplyState(json, false);
                return room;
            }
        }

        internal static void PublishSeats(string[] codes, int maxPlayers)
        {
            EnsureLoaded();
            if (!InRoom || !host) throw new IOException("只有房主可以发布席位");
            int count = Math.Max(0, maxPlayers - 1);
            if (codes == null || codes.Length < count) throw new IOException("席位码数量不足");
            var seats = new JArray();
            for (int i = 0; i < count; i++)
            {
                var row = new JObject();
                row["seat"] = i + 2;
                row["code"] = codes[i] ?? "";
                seats.Add(row);
            }
            var payload = new JObject();
            payload["seats"] = seats;
            lock (gate)
            {
                string json = PublishJson(Z(payload.ToString(Formatting.None)), 15000);
                ApplyState(json, false);
            }
        }

        internal static List<ServerRoomListing> ListRooms(int timeoutMs)
        {
            EnsureLoaded();
            if (!connected) throw new IOException("尚未连接服务器");
            string json = ListJson(timeoutMs <= 0 ? 5000 : timeoutMs);
            var list = new List<ServerRoomListing>();
            JObject obj = JObject.Parse(json);
            var rooms = obj["rooms"] as JArray;
            if (rooms != null)
                foreach (JToken r in rooms)
                {
                    var item = new ServerRoomListing();
                    item.RoomCode = (string)r["room_code"] ?? "";
                    item.Name = (string)r["name"] ?? "";
                    item.Host = (string)r["host"] ?? "";
                    item.Players = r["players"] == null ? 0 : (int)r["players"];
                    item.MaxPlayers = r["max_players"] == null ? 0 : (int)r["max_players"];
                    item.HasPassword = r["has_password"] != null && (bool)r["has_password"];
                    item.SeatsReady = r["seats_ready"] != null && (bool)r["seats_ready"];
                    list.Add(item);
                }
            return list;
        }

        internal static bool Refresh(int timeoutMs)
        {
            if (!loaded || handle == IntPtr.Zero) return false;
            int started;
            lock (gate)
            {
                if (!connected) return false;
                started = generation;
            }
            // Do the RPC outside the state lock so closing a room or ending the
            // game is never blocked behind a slow refresh. If the session changed
            // while we waited, discard the stale snapshot.
            string json = RefreshJson(timeoutMs <= 0 ? 2500 : timeoutMs);
            lock (gate)
            {
                if (started != generation) return connected && inRoom;
                ApplyState(json, true);
                return connected && inRoom;
            }
        }

        internal static void LeaveRoom(int timeoutMs)
        {
            if (!loaded || handle == IntPtr.Zero || !connected) return;
            lock (gate)
            {
                int rc = -1;
                try { rc = NativeMethods.galaxy_client_leave_room(handle, timeoutMs <= 0 ? 1500 : timeoutMs); } catch (Exception) { }
                if (rc != 0)
                {
                    // If the server did not confirm the leave, drop the connection so
                    // the old membership cannot linger and block the next room.
                    try { NativeMethods.galaxy_client_disconnect(handle); } catch (Exception) { }
                    connected = false;
                }
                generation++;
                inRoom = false;
                room = null;
                host = false;
                listeners.Clear();
                incoming.Clear();
            }
        }

        internal static byte[] Request(string destIp, int port, byte[] data, int timeoutMs)
        {
            EnsureLoaded();
            if (!InRoom) throw new IOException("尚未加入服务器房间");
            if (data == null) data = new byte[0];
            IntPtr outPtr = IntPtr.Zero;
            UIntPtr outLen = UIntPtr.Zero;
            int rc = NativeMethods.galaxy_client_request(handle, Z(destIp ?? ""), port, data, (UIntPtr)data.Length, timeoutMs <= 0 ? 20000 : timeoutMs, out outPtr, out outLen);
            if (rc != 0)
            {
                string message = LastError();
                if (outPtr != IntPtr.Zero) { try { NativeMethods.galaxy_client_free_bytes(outPtr, outLen); } catch (Exception) { } }
                throw new IOException("服务器中继失败：" + message);
            }
            try
            {
                int n = checked((int)outLen.ToUInt64());
                byte[] result = new byte[n];
                if (n > 0) Marshal.Copy(outPtr, result, 0, n);
                return result;
            }
            finally
            {
                if (outPtr != IntPtr.Zero) { try { NativeMethods.galaxy_client_free_bytes(outPtr, outLen); } catch (Exception) { } }
            }
        }

        internal static void RegisterListener(int port, string keyBase64)
        {
            EnsureLoaded();
            if (!InRoom) throw new IOException("尚未加入服务器房间，无法开放虚拟端口");
            if (port <= 0 || port > 65535) throw new IOException("无效虚拟端口");
            lock (gate)
            {
                if (listeners.ContainsKey(port)) throw new IOException("虚拟端口 " + port + " 已被占用");
                if (listeners.Count >= MaxListeners) throw new IOException("虚拟端口数量过多");
                listeners[port] = true;
                incoming[port] = new Queue<ServerRequest>();
            }
        }

        internal static void UnregisterListener(int port)
        {
            lock (gate)
            {
                listeners.Remove(port);
                Queue<ServerRequest> queue;
                if (incoming.TryGetValue(port, out queue))
                {
                    incoming.Remove(port);
                    while (queue.Count > 0)
                    {
                        ServerRequest req = queue.Dequeue();
                        try { RespondEmpty(req.Id); } catch (Exception) { }
                    }
                }
            }
        }

        internal static bool TryTakeRequest(int port, out ServerRequest request)
        {
            request = null;
            if (!InRoom) return false;
            Pump();
            Queue<ServerRequest> queue;
            if (!incoming.TryGetValue(port, out queue) || queue.Count == 0) return false;
            request = queue.Dequeue();
            return true;
        }

        /// <summary>Drain relay requests from the native queue and route them by destination port.</summary>
        internal static void Pump()
        {
            if (!InRoom) return;
            // Only the Unity main thread calls Pump (from RoomServer.Tick).
            for (int guard = 0; guard < 128; guard++)
            {
                ulong id;
                int port;
                UIntPtr len;
                int rc = NativeMethods.galaxy_client_poll_request(handle, out id, ipBuffer, (UIntPtr)ipBuffer.Length, out port, pollBuffer, (UIntPtr)pollBuffer.Length, out len);
                if (rc == 0) return;
                if (rc < 0)
                {
                    // -8 means our fixed 2 MiB buffer was somehow too small; drop/answer empty.
                    // Any other error is transient or means the connection closed.
                    return;
                }
                int n = checked((int)len.ToUInt64());
                if (n < 0 || n > pollBuffer.Length) { RespondEmpty(id); continue; }
                string source = CString(ipBuffer);
                byte[] envelope = new byte[n];
                if (n > 0) Buffer.BlockCopy(pollBuffer, 0, envelope, 0, n);
                lock (gate)
                {
                    if (!listeners.ContainsKey(port))
                    {
                        RespondEmpty(id);
                        continue;
                    }
                    Queue<ServerRequest> queue;
                    if (!incoming.TryGetValue(port, out queue))
                    {
                        RespondEmpty(id);
                        continue;
                    }
                    if (queue.Count >= MaxQueuedPerPort)
                    {
                        RespondEmpty(id);
                        continue;
                    }
                    queue.Enqueue(new ServerRequest { Id = id, SourceIp = source, Port = port, Envelope = envelope });
                }
            }
        }

        private static string CString(byte[] buffer)
        {
            int n = 0;
            while (n < buffer.Length && buffer[n] != 0) n++;
            return Encoding.ASCII.GetString(buffer, 0, n);
        }

        internal static void Respond(ulong id, byte[] data)
        {
            if (!loaded || handle == IntPtr.Zero) return;
            if (data == null) data = new byte[0];
            int rc = NativeMethods.galaxy_client_respond(handle, id, data, (UIntPtr)data.Length);
            if (rc != 0) throw new IOException("发送服务器响应失败：" + LastError());
        }

        internal static void RespondEmpty(ulong id)
        {
            try { if (loaded && handle != IntPtr.Zero) NativeMethods.galaxy_client_respond(handle, id, new byte[0], UIntPtr.Zero); }
            catch (Exception) { }
        }

        internal static ServerStats GetStats()
        {
            if (!loaded || handle == IntPtr.Zero) return new ServerStats();
            byte[] buffer = new byte[JsonCapacity];
            UIntPtr len;
            int rc = NativeMethods.galaxy_client_stats(handle, buffer, (UIntPtr)buffer.Length, out len);
            if (rc != 0) return new ServerStats();
            try
            {
                JObject obj = JObject.Parse(ReadJson(buffer, len));
                var stats = new ServerStats();
                // ClientStats JSON from galaxy-client-ffi; keep legacy aliases too.
                stats.TxRaw = ReadLong(obj, "raw_bytes_sent", "tx_raw");
                stats.TxWire = ReadLong(obj, "wire_bytes_sent", "tx_wire");
                stats.RxRaw = ReadLong(obj, "raw_bytes_received", "rx_raw");
                stats.RxWire = ReadLong(obj, "wire_bytes_received", "rx_wire");
                stats.CompressedSaved = ReadLong(obj, "bytes_saved_sent", "compressed_saved") + ReadLong(obj, "bytes_saved_received", null);
                return stats;
            }
            catch (Exception) { return new ServerStats(); }
        }

        internal static void OnGameEnded()
        {
            if (!loaded || handle == IntPtr.Zero || !inRoom) return;
            // Leave the server room without blocking the Unity main thread for long.
            // The native layer performs the actual RPC; a short timeout keeps UI responsive.
            try { LeaveRoom(1500); } catch (Exception) { }
            if (inRoom) Disconnect();
        }

        internal static string StatsLine()
        {
            ServerStats s = GetStats();
            long wire = s.TxWire + s.RxWire;
            long raw = s.TxRaw + s.RxRaw;
            string saved = raw > 0 ? ("  压缩节省 " + Math.Min(100, s.CompressedSaved * 100 / raw) + "%") : "";
            return "收 " + FormatBytes(s.RxWire) + "  发 " + FormatBytes(s.TxWire) + saved;
        }

        private static long ReadLong(JObject obj, string name, string fallback)
        {
            JToken token = obj[name];
            if (token != null) { try { return (long)token; } catch (Exception) { } }
            if (!string.IsNullOrEmpty(fallback))
            {
                token = obj[fallback];
                if (token != null) { try { return (long)token; } catch (Exception) { } }
            }
            return 0;
        }

        private static string FormatBytes(long n)
        {
            if (n < 1024) return n + " B";
            if (n < 1024 * 1024) return (n / 1024.0).ToString("0.0") + " KiB";
            return (n / (1024.0 * 1024.0)).ToString("0.0") + " MiB";
        }

        private static class NativeMethods
        {
            [DllImport("kernel32.dll", CharSet = CharSet.Unicode, EntryPoint = "LoadLibraryW", ExactSpelling = true, SetLastError = true)]
            internal static extern IntPtr LoadLibraryW(string path);
            [DllImport("kernel32.dll", CharSet = CharSet.Unicode, EntryPoint = "SetDllDirectoryW", ExactSpelling = true, SetLastError = true)]
            internal static extern bool SetDllDirectoryW(string path);

            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern IntPtr galaxy_client_new();
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern void galaxy_client_free(IntPtr client);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_connect(IntPtr client, byte[] address, byte[] fingerprint, byte[] nickname, int timeoutMs, byte[] outJson, UIntPtr cap, out UIntPtr outLen);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_disconnect(IntPtr client);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_create_room(IntPtr client, byte[] name, byte[] password, int maxPlayers, byte[] accessKey, int timeoutMs, byte[] outJson, UIntPtr cap, out UIntPtr outLen);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_join_room(IntPtr client, byte[] code, byte[] password, int timeoutMs, byte[] outJson, UIntPtr cap, out UIntPtr outLen);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_list_rooms(IntPtr client, int timeoutMs, byte[] outJson, UIntPtr cap, out UIntPtr outLen);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_publish_seats(IntPtr client, byte[] seatsJson, int timeoutMs, byte[] outJson, UIntPtr cap, out UIntPtr outLen);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_refresh(IntPtr client, int timeoutMs, byte[] outJson, UIntPtr cap, out UIntPtr outLen);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_leave_room(IntPtr client, int timeoutMs);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_request(IntPtr client, byte[] destIp, int port, byte[] data, UIntPtr len, int timeoutMs, out IntPtr outData, out UIntPtr outLen);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern void galaxy_client_free_bytes(IntPtr ptr, UIntPtr len);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_poll_request(IntPtr client, out ulong id, byte[] sourceIp, UIntPtr ipCap, out int port, byte[] data, UIntPtr dataCap, out UIntPtr outLen);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_respond(IntPtr client, ulong id, byte[] data, UIntPtr len);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern int galaxy_client_stats(IntPtr client, byte[] outJson, UIntPtr cap, out UIntPtr outLen);
            [DllImport("galaxy_client.dll", CallingConvention = CallingConvention.Cdecl, ExactSpelling = true)]
            internal static extern UIntPtr galaxy_client_last_error(IntPtr client, byte[] buf, UIntPtr cap);
        }
    }
}
