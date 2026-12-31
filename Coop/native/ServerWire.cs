using System;
using System.Collections.Generic;
using System.IO;
using System.Net;
using System.Security.Cryptography;

namespace GalaxyCoop.Native
{
    /// <summary>
    /// End-to-end authenticated request/response envelopes used on top of the QUIC relay.
    /// The relay server never sees these HMAC keys (except seat codes explicitly published by the host)
    /// and cannot forge or modify a peer's payload without detection.
    /// </summary>
    internal static class ServerWire
    {
        internal const int MaxPayload = 1024 * 1024;
        internal const int HeaderSize = 60; // magic(4)+timestamp(8)+nonce(16)+hmac(32)
        internal const long MaxSkewMs = 300000;

        private static readonly byte[] RequestMagic = { (byte)'G', (byte)'S', (byte)'R', (byte)'1' };
        private static readonly byte[] ResponseMagic = { (byte)'G', (byte)'S', (byte)'P', (byte)'1' };
        private static readonly byte[] RequestLabel = { (byte)'G', (byte)'S', (byte)'R', (byte)'1' };
        private static readonly byte[] ResponseLabel = { (byte)'G', (byte)'S', (byte)'P', (byte)'1' };
        private static readonly DateTime Epoch = new DateTime(1970, 1, 1, 0, 0, 0, DateTimeKind.Utc);

        internal sealed class ReplayCache
        {
            private readonly Dictionary<string, long> seen = new Dictionary<string, long>();
            private int adds;

            internal bool Contains(byte[] nonce, long nowMs)
            {
                Prune(nowMs);
                return seen.ContainsKey(Convert.ToBase64String(nonce));
            }

            internal void Add(byte[] nonce, long nowMs)
            {
                seen[Convert.ToBase64String(nonce)] = nowMs;
                adds++;
                if (adds % 128 == 0 || seen.Count > 4096) Prune(nowMs);
            }

            private void Prune(long nowMs)
            {
                if (seen.Count == 0) return;
                List<string> expired = null;
                foreach (KeyValuePair<string, long> pair in seen)
                {
                    if (nowMs - pair.Value > MaxSkewMs)
                    {
                        if (expired == null) expired = new List<string>();
                        expired.Add(pair.Key);
                    }
                }
                if (expired != null) foreach (string key in expired) seen.Remove(key);
                if (seen.Count > 4096)
                {
                    // Bounded memory even under a flood: drop the oldest half.
                    List<KeyValuePair<string, long>> items = new List<KeyValuePair<string, long>>(seen);
                    items.Sort(delegate(KeyValuePair<string, long> a, KeyValuePair<string, long> b) { return a.Value.CompareTo(b.Value); });
                    for (int i = 0; i < items.Count / 2; i++) seen.Remove(items[i].Key);
                }
            }
        }

        private static long NowMs()
        {
            return (long)(DateTime.UtcNow - Epoch).TotalMilliseconds;
        }

        private static byte[] RandomBytes(int count)
        {
            byte[] data = new byte[count];
            using (RandomNumberGenerator rng = RandomNumberGenerator.Create()) rng.GetBytes(data);
            return data;
        }

        private static byte[] Key(string base64)
        {
            byte[] key;
            try { key = Convert.FromBase64String(base64 ?? ""); }
            catch (FormatException) { throw new InvalidDataException("房间密钥格式不正确"); }
            if (key.Length != 32) throw new InvalidDataException("房间密钥长度不正确");
            return key;
        }

        private static byte[] Int64(long value)
        {
            byte[] bytes = BitConverter.GetBytes(value);
            if (!BitConverter.IsLittleEndian) Array.Reverse(bytes);
            return bytes;
        }

        private static long ReadInt64(byte[] data, int offset)
        {
            byte[] bytes = new byte[8];
            Buffer.BlockCopy(data, offset, bytes, 0, 8);
            if (!BitConverter.IsLittleEndian) Array.Reverse(bytes);
            return BitConverter.ToInt64(bytes, 0);
        }

        private static bool Equal(byte[] a, int aOffset, byte[] b, int bLength)
        {
            if (a == null || b == null || bLength < 0 || aOffset + bLength > a.Length) return false;
            int diff = 0;
            for (int i = 0; i < bLength; i++) diff |= a[aOffset + i] ^ b[i];
            return diff == 0;
        }

        private static byte[] Hmac(byte[] key, params byte[][] parts)
        {
            int total = 0;
            for (int i = 0; i < parts.Length; i++)
            {
                if (parts[i] == null) throw new InvalidDataException("认证数据不完整");
                total += parts[i].Length;
            }
            byte[] all = new byte[total];
            int at = 0;
            for (int i = 0; i < parts.Length; i++)
            {
                Buffer.BlockCopy(parts[i], 0, all, at, parts[i].Length);
                at += parts[i].Length;
            }
            using (HMACSHA256 h = new HMACSHA256(key)) return h.ComputeHash(all);
        }

        private static byte[] RequestMac(byte[] key, long timestamp, byte[] nonce, byte[] payload)
        {
            return Hmac(key, RequestLabel, Int64(timestamp), nonce, payload);
        }

        private static byte[] ResponseMac(byte[] key, byte[] requestNonce, long timestamp, byte[] nonce, byte[] payload)
        {
            return Hmac(key, ResponseLabel, requestNonce, Int64(timestamp), nonce, payload);
        }

        private static byte[] Build(byte[] magic, long timestamp, byte[] nonce, byte[] mac, byte[] payload)
        {
            byte[] result = new byte[HeaderSize + payload.Length];
            Buffer.BlockCopy(magic, 0, result, 0, 4);
            Buffer.BlockCopy(Int64(timestamp), 0, result, 4, 8);
            Buffer.BlockCopy(nonce, 0, result, 12, 16);
            Buffer.BlockCopy(mac, 0, result, 28, 32);
            Buffer.BlockCopy(payload, 0, result, HeaderSize, payload.Length);
            return result;
        }

        internal static byte[] SealRequest(string keyBase64, byte[] payload)
        {
            if (payload == null) payload = new byte[0];
            if (payload.Length > MaxPayload) throw new InvalidDataException("请求数据过大");
            byte[] key = Key(keyBase64);
            long timestamp = NowMs();
            byte[] nonce = RandomBytes(16);
            byte[] mac = RequestMac(key, timestamp, nonce, payload);
            return Build(RequestMagic, timestamp, nonce, mac, payload);
        }

        internal static byte[] SealResponse(string keyBase64, byte[] requestNonce, byte[] payload)
        {
            if (payload == null) payload = new byte[0];
            if (payload.Length > MaxPayload) throw new InvalidDataException("响应数据过大");
            byte[] key = Key(keyBase64);
            long timestamp = NowMs();
            byte[] nonce = RandomBytes(16);
            byte[] mac = ResponseMac(key, requestNonce, timestamp, nonce, payload);
            return Build(ResponseMagic, timestamp, nonce, mac, payload);
        }

        internal static byte[] Exchange(IPAddress address, int port, string keyBase64, byte[] request, int replyWaitMs, int connectWaitMs)
        {
            if (address == null) throw new InvalidDataException("缺少目标地址");
            if (port <= 0 || port > 65535) throw new InvalidDataException("无效的目标端口");
            byte[] key = Key(keyBase64);
            byte[] envelope = SealRequest(keyBase64, request);
            int wait = replyWaitMs > 0 ? replyWaitMs : 20000;
            int timeout = Math.Min(195000, Math.Max(3000, wait + 5000));
            byte[] response = ServerNet.Request(address.ToString(), port, envelope, timeout);
            byte[] requestNonce = new byte[16];
            Buffer.BlockCopy(envelope, 12, requestNonce, 0, 16);
            return OpenResponse(key, requestNonce, response);
        }

        private static byte[] OpenResponse(byte[] key, byte[] requestNonce, byte[] envelope)
        {
            if (envelope == null || envelope.Length < HeaderSize) throw new InvalidDataException("服务器响应不完整");
            for (int i = 0; i < 4; i++) if (envelope[i] != ResponseMagic[i]) throw new InvalidDataException("服务器响应格式错误");
            long timestamp = ReadInt64(envelope, 4);
            long now = NowMs();
            if (Math.Abs(now - timestamp) > MaxSkewMs) throw new InvalidDataException("服务器响应已过期");
            byte[] nonce = new byte[16];
            Buffer.BlockCopy(envelope, 12, nonce, 0, 16);
            byte[] mac = new byte[32];
            Buffer.BlockCopy(envelope, 28, mac, 0, 32);
            byte[] payload = new byte[envelope.Length - HeaderSize];
            Buffer.BlockCopy(envelope, HeaderSize, payload, 0, payload.Length);
            byte[] expected = ResponseMac(key, requestNonce, timestamp, nonce, payload);
            if (!Equal(expected, 0, mac, 32)) throw new InvalidDataException("服务器响应认证失败");
            return payload;
        }

        internal static byte[] OpenRequest(string keyBase64, byte[] envelope, int maxRequest, ReplayCache replay,
            out byte[] requestNonce)
        {
            requestNonce = null;
            if (envelope == null || envelope.Length < HeaderSize) throw new InvalidDataException("请求数据不完整");
            for (int i = 0; i < 4; i++) if (envelope[i] != RequestMagic[i]) throw new InvalidDataException("请求格式错误");
            long timestamp = ReadInt64(envelope, 4);
            long now = NowMs();
            if (Math.Abs(now - timestamp) > MaxSkewMs) throw new InvalidDataException("请求已过期");
            byte[] nonce = new byte[16];
            Buffer.BlockCopy(envelope, 12, nonce, 0, 16);
            byte[] mac = new byte[32];
            Buffer.BlockCopy(envelope, 28, mac, 0, 32);
            byte[] payload = new byte[envelope.Length - HeaderSize];
            Buffer.BlockCopy(envelope, HeaderSize, payload, 0, payload.Length);
            if (payload.Length > maxRequest || payload.Length > MaxPayload) throw new InvalidDataException("请求数据过大");
            byte[] key = Key(keyBase64);
            byte[] expected = RequestMac(key, timestamp, nonce, payload);
            if (!Equal(expected, 0, mac, 32)) throw new InvalidDataException("请求认证失败");
            if (replay != null)
            {
                if (replay.Contains(nonce, now)) throw new InvalidDataException("重复的请求");
                replay.Add(nonce, now);
            }
            requestNonce = nonce;
            return payload;
        }
    }
}
