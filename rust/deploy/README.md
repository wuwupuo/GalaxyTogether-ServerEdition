# Deploying `galaxy-server`

`galaxy-server` is the standalone QUIC relay/room server for Galaxy Together.
It is **UDP only**: there is no TCP listener, no HTTP endpoint and no admin
socket. Clients pin the server's self-signed certificate by SHA-256 fingerprint,
so no public CA certificate is needed.

Files in this directory:

| File | Purpose |
| --- | --- |
| `server.example.json` | Complete configuration with every supported field and the built-in default values |
| `Dockerfile` | Multi-stage image: builds the server, runs as non-root UID 10001, exposes **UDP 4433** |
| `galaxy-server.service` | Hardened systemd unit |
| `README.md` | This document |

Build artifacts for Windows are in `../dist/` (server exe, `galaxy_client.dll`,
example config, sample `server.info`). The client DLL links only against Windows
system DLLs; no libgcc runtime needs to be shipped with it.

---

## 1. Quick local test (empty `create_key`)

Both the built-in defaults and `server.example.json` intentionally use
`"create_key": ""` so local testing needs no secrets. When `create_key` is
empty the server logs a warning and **any** `access_key` value is accepted for
CreateRoom. This is convenient on localhost and **not suitable for a public
server** (anyone could create rooms). Set a long random key for production.

Linux/macOS from `rust/`:

```bash
cargo build --release
mkdir -p /tmp/galaxy-test
target/release/galaxy-server --listen 127.0.0.1:4433 --data-dir /tmp/galaxy-test
# stdout:
#   Galaxy Together server 0.1.0 listening on UDP 127.0.0.1:4433
#   Connection string: galaxy://127.0.0.1:4433#<64-hex-sha256>
#   Server info: /tmp/galaxy-test/server.info

# In a second terminal (the server keeps running):
cargo run --release -p galaxy-client --example smoke -- 'galaxy://127.0.0.1:4433#<64-hex-sha256>'
```

Windows from `rust/` (the exe is `galaxy-server.exe`):

```powershell
mkdir $env:TEMP\galaxy-test -Force
target\release\galaxy-server.exe --listen 127.0.0.1:4433 --data-dir $env:TEMP\galaxy-test
cargo run --release -p galaxy-client --example smoke -- 'galaxy://127.0.0.1:4433#<64-hex-sha256>'
```

The smoke client runs Hello, CreateRoom, PublishSeats, JoinRoom, a relay round
trip, a compressed large relay round trip, and prints compression stats and
`SMOKE OK`. To test with a `create_key`, either put it in the config/CLI
(`--create-key SECRET`) and edit the smoke example's CreateRoom call, or use the
C# mod/FFI (which accepts the access key).

The same flow is covered automatically by the 19 integration tests in
`galaxy-server/tests/integration.rs`, which start the real exe on an ephemeral
UDP port.

---

## 2. Production checklist

1. **Set `create_key`** (e.g. `openssl rand -hex 32` or the equivalent) via the
   config file or `--create-key`. Do not ship the empty example to the internet.
2. **Set `public_host`** to the DNS name or IP players will connect to, e.g.
   `galaxy.example.com`. If empty, the server advertises the bound IP (or
   `127.0.0.1` when bound to `0.0.0.0`), which is only useful locally.
3. **Firewall**: allow **UDP 4433** inbound only. Do not open any TCP port; the
   server never opens one. A reverse proxy (nginx/Caddy) is neither needed nor
   compatible (QUIC/UDP is not proxied by default).
4. **Persist the data directory** (`--data-dir`, default `./galaxy-data`). It
   contains the TLS key pair and `server.info`. Lose the key pair and the
   fingerprint/connection string changes (clients must update). Keep the key
   file readable only by the service user (the server creates `key.pem` with
   mode 0600 on Unix; the systemd unit uses `UMask=0077`).
5. Run as an unprivileged user. The sample systemd unit and Docker image do
   this. UDP 4433 needs no capabilities.
6. Prefer a dedicated DNS name / IP so the generated connection string
   `galaxy://<host>:<port>#<fingerprint>` is stable and shareable.
7. Tune limits (see table) for your capacity. The defaults are conservative and
   protect against abuse; lower them for small VPS instances.

The connection string printed to stdout (and stored as
`connection_string` in `<data-dir>/server.info`) is what clients need. The
fingerprint is also the SHA-256 of the leaf certificate in `<data-dir>/cert.pem`;
clients refuse any certificate with a different fingerprint.

`server.info` is JSON, written atomically after binding:

```json
{
  "connection_string": "galaxy://127.0.0.1:4433#<64 hex>",
  "host": "127.0.0.1",
  "port": 4433,
  "fingerprint": "<64 hex>",
  "alpn": "galaxy-together/1",
  "protocol": 1,
  "build": 766861,
  "server_name": "Galaxy Together Server",
  "max_members_per_room": 8,
  "create_key_required": false,
  "generated_certificate": true,
  "bound_addr": "127.0.0.1:4433"
}
```

It never contains the access key, passwords, or subject keys.

---

## 3. systemd

```bash
sudo useradd --system --home-dir /var/lib/galaxy --shell /usr/sbin/nologin galaxy
sudo install -d -o galaxy -g galaxy -m 0700 /var/lib/galaxy
sudo install -d -m 0755 /etc/galaxy
sudo cp deploy/server.example.json /etc/galaxy/server.json
sudo chmod 0640 /etc/galaxy/server.json   # edit it first: create_key, public_host
sudo install -m 0644 deploy/galaxy-server.service /etc/systemd/system/galaxy-server.service
sudo install -m 0755 target/release/galaxy-server /usr/local/bin/galaxy-server
sudo systemctl daemon-reload
sudo systemctl enable --now galaxy-server
journalctl -u galaxy-server -f       # connection string, lifecycle logs, periodic stats
```

The unit runs as `galaxy:galaxy`, uses `StateDirectory=galaxy` for
`/var/lib/galaxy`, sets `ProtectSystem=strict`, `ProtectHome=true`,
`NoNewPrivileges=true`, `MemoryDenyWriteExecute=true`, a `@system-service`
seccomp allow-list, no capabilities and `RestrictAddressFamilies=AF_INET AF_INET6`.
It passes `--config /etc/galaxy/server.json --data-dir /var/lib/galaxy`.
Put your real `create_key` and `public_host` in that config file (root-owned,
mode 0640 or 0600) so the key is not visible in `ps` command lines. Ctrl-C and
SIGTERM trigger a graceful shutdown that closes all QUIC connections.

---

## 4. Docker

Build from the `rust/` workspace directory (the build context must include all
crates; `Cargo.lock` is used with `--locked`):

```bash
docker build -f deploy/Dockerfile -t galaxy-server .
docker run -d --name galaxy-server \
  -p 4433:4433/udp \
  -e RUST_LOG=info \
  -v galaxy-data:/var/lib/galaxy \
  -v "$PWD/production-server.json:/etc/galaxy/server.json:ro" \
  galaxy-server --create-key "$(openssl rand -hex 32)"
```

Notes:

* Publish **UDP** only: `-p 4433:4433/udp`. Never publish a TCP port.
* The image runs as non-root UID/GID `10001:10001` and exposes `4433/udp`.
* The default CMD uses the baked-in example config (empty `create_key`). Mount a
  production config with `create_key` and `public_host` set, or pass
  `--create-key` as in the example. `--data-dir /var/lib/galaxy` must remain
  writable; mount a volume there to keep the certificate across container
  restarts.
* `-p 4433:4433/udp` binds UDP 4433; the server still listens on
  `0.0.0.0:4433` inside the container.
* The Dockerfile was not built in the development environment used to write
  this code (no Docker available); treat the image build as tested only by
  inspection. The server binary itself is covered by the Rust integration
  tests.

---

## 5. Configuration reference

JSON field names are snake_case. Unknown fields are rejected at startup, missing
fields take the built-in default below, and command-line flags override the
config file. `server.example.json` lists **all** fields with exactly these
default values (a unit test enforces that the example documents every field and
validates).

| Field | Default | Meaning / notes |
| --- | --- | --- |
| `listen` | `"0.0.0.0:4433"` | UDP bind address. May be `IP:port` or just `IP` (port from `--port`, else 4433). Port 0 asks the OS for an ephemeral port (useful for tests). |
| `public_host` | `""` | Host/IP written into the connection string. Empty = derive from the bound address (`127.0.0.1` if bound to a wildcard). No scheme/port/path. |
| `data_dir` | `"galaxy-data"` | Directory for generated `cert.pem`, `key.pem`, `server.info`. Relative paths are relative to the working directory. |
| `create_key` | `""` | Optional access key required by CreateRoom. Empty disables it (local testing). Compared in constant time. **Set this in production.** |
| `cert` | `""` | PEM certificate chain path. Empty = `<data_dir>/cert.pem`. Must be set together with `key`. |
| `key` | `""` | PEM private key path (PKCS#8/PKCS#1/SEC1). Empty = `<data_dir>/key.pem`. |
| `server_name` | `"Galaxy Together Server"` | Name shown to clients (Hello). 1..=64 chars, no control characters. |
| `motd` | `"Welcome to Galaxy Together!"` | Message of the day returned in Hello; max 4096 bytes. No secrets. |
| `max_members_per_room` | `8` | Maximum players per room including the host, 2..=8. Also advertised in Hello. |
| `max_rooms` | `100` | Global maximum number of live rooms. |
| `max_rooms_per_ip` | `2` | Maximum rooms one IP may host concurrently. |
| `max_connections` | `512` | Global maximum admitted QUIC connections (counted from admission through close). |
| `max_connections_per_ip` | `8` | Maximum admitted QUIC connections per IP. |
| `max_total_members` | `1024` | Global maximum room members (hosts + guests) across all rooms. |
| `auth_failures_before_ban` | `5` | Failed create/join authentications from one IP within the window before a temporary ban. Failures: bad access key, unknown/invalid room code, wrong room password. |
| `auth_failure_window_secs` | `300` | Window in which failures are counted. |
| `auth_ban_secs` | `300` | Ban duration after reaching the threshold. While banned, Create/Join return Banned from that IP. |
| `control_rate_per_sec` | `20.0` | Per-connection control RPC sustained rate (messages/second, including Hello/Ping). |
| `control_burst` | `40` | Per-connection control RPC burst. Excess requests get Error RateLimited. |
| `connection_rate_per_sec` | `2.0` | Per-IP new-connection attempt rate. Attempts beyond the burst are refused at the QUIC layer. |
| `connection_burst` | `10` | Per-IP new-connection burst. |
| `relay_messages_per_sec` | `50.0` | Per-member relay sustained message rate. Both requests sent by a member and responses it returns are charged to its bucket. |
| `relay_message_burst` | `100` | Per-member relay message burst. |
| `relay_bytes_per_sec` | `8388608.0` | Per-member relay payload bytes/second (8 MiB/s). |
| `relay_byte_burst` | `16777216` | Per-member relay payload byte burst (16 MiB). Must be at least the largest single payload you want to allow (up to the protocol's 1 MiB wire cap). |
| `relay_max_in_flight_per_member` | `16` | Max concurrent relay requests originating from one member. |
| `relay_max_in_flight_per_target` | `32` | Max concurrent relay requests targeting one member. |
| `relay_timeout_secs` | `180` | How long the server waits for a target's response before returning relay status 2 (unavailable/timeout). |
| `keep_alive_secs` | `10` | QUIC keep-alive interval. Must be smaller than `idle_timeout_secs`. |
| `idle_timeout_secs` | `60` | QUIC idle timeout. |
| `handshake_timeout_secs` | `10` | Time allowed for a TLS/QUIC handshake after admission. |
| `room_idle_timeout_secs` | `21600` | Close rooms with no control or relay activity for this long (6 h). `0` disables idle room cleanup. When a room is closed this way, guest connections are closed and the host stays connected. |
| `cleanup_interval_secs` | `30` | Cleanup sweep interval for idle rooms, expired auth bans and stale per-IP rate-limit buckets. |
| `stats_interval_secs` | `60` | Periodic stats log interval; `0` disables periodic stats. |
| `max_concurrent_streams` | `128` | QUIC bidirectional stream limit per connection (control + relay). Must be >= 4. |

Validation also requires: rates > 0; bursts >= 1; relay/in-flight limits >= 1;
`relay_timeout_secs` 1..=86400; `handshake_timeout_secs` 1..=300;
`cleanup_interval_secs` 1..=3600; `max_members_per_room` 2..=8; non-empty
`data_dir`; `cert` and `key` set together; `public_host` plain host/IP
(max 255 chars, no whitespace/`#`/`/`); `server_name` 1..=64 printable chars;
`motd` <= 4096 bytes (control characters other than newline/tab rejected).

### CLI flags

```
galaxy-server --config <PATH> --listen <ADDR> --public-host <HOST> --port <PORT>
              --data-dir <DIR> --create-key <KEY> --cert <PATH> --key <PATH>
```

`--help` and `--version` are also available. Precedence: defaults < config
JSON < command-line flags. `--listen` may include a port or just an IP;
`--port` always overrides the port. `--create-key ""` clears a key from a
config file. For production prefer putting the key in a root-readable config
file (mode 0640) rather than the command line.

---

## 6. Operation, logs and limits

* Startup prints the connection string and writes `server.info`. `RUST_LOG`
  controls verbosity (default `info`; e.g. `RUST_LOG=debug` for per-connection
  events, `RUST_LOG=warn` for quiet operation).
* Logs intentionally never contain passwords, `create_key`, full seat codes,
  room codes (only a two-character room prefix such as `AB**`), relay payloads
  or nicknames. They contain IP addresses, connection ids, seats, counters and
  error classes. Client addresses are visible to the operator as usual.
* Periodic stats (every `stats_interval_secs`) report active connections,
  rooms, members, joins, auth failures/bans, control/relay totals, rate-limit
  rejections, timeouts and relay bytes. No payload content is included.
* Ctrl-C (Windows/Linux) and SIGTERM (Linux) initiate graceful shutdown: the
  server stops accepting, sends QUIC CONNECTION_CLOSE (code 1) to every
  connection, and exits.
* Abuse handling summary: per-IP connection rate/count, global connection/room/
  member counts, per-IP room count, per-connection control RPC bucket, per-IP
  auth-failure temporary ban, per-member relay message/byte buckets, per-member
  and per-target in-flight limits, relay timeout, 1 MiB wire / 4 MiB
  decompressed relay payload caps, 16 KiB control request / 64 KiB control
  response caps, bounded bincode decoding, 64-entry client-side incoming queue
  with automatic error responses when full, idle room cleanup.
* Room isolation: a relay request is routed by virtual IP (10.77.0.`seat`) and
  only to members of the sender's own room; self-relay, non-members, invalid
  virtual IPs and other rooms are rejected. Seat codes are never reused (even
  after the occupant disconnects); the host leaving or disconnecting closes the
  room and all guest connections.
* The server terminates QUIC/TLS and can see relay payload plaintext; the mod
  applies end-to-end HMAC envelopes on top. This matches the "trusted self-hosted
  server" boundary in the design. Do not run a server you do not trust with
  payload you consider secret.
