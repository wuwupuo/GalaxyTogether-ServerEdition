# Galaxy Together Rust workspace

Rust implementation of the dedicated QUIC relay/room server and the native
client library used by the C# mod (`galaxy_client.dll`). The authoritative
contract is `../docs/SERVER_DESIGN.md`; this file covers building, testing,
the FFI conventions and the deliberate deviations.

```
rust/
├── galaxy-proto/        protocol constants, messages, bounded bincode + frame codecs, validation
├── galaxy-client/       reusable async QUIC client (quinn 0.11 + rustls 0.23 ring)
├── galaxy-client-ffi/   C ABI cdylib, output name galaxy_client.dll (lib name galaxy_client)
├── galaxy-server/       QUIC UDP server binary galaxy-server (+ lib for unit tests)
├── deploy/              Dockerfile, systemd unit, server.example.json, deployment README
├── dist/                ready-to-ship Windows artifacts + example config + sample server.info
└── Cargo.toml / Cargo.lock
```

No TCP listener exists anywhere in the workspace: the server binds one UDP
socket through quinn and the client uses QUIC (UDP) only.

---

## 1. Build and test

Toolchain: Rust `1.100.0` with the Windows GNU target is what was used here.
`ring` and `zstd-sys` compile C/assembly; on Windows the default
`%TEMP%` can make the `cc` crate fail, so point the temp variables at a short
writable directory before building:

```bash
export PATH="$HOME/.cargo/bin:$PATH"
mkdir -p /f/888/tmp
export TMP='F:\888\tmp' TEMP='F:\888\tmp' TMPDIR='F:\888\tmp'   # MSYS bash; or any short path

cd rust
cargo build --release                 # galaxy-client.dll + galaxy-server.exe (+ examples)
cargo test --release                  # unit + integration tests (spawns the real server exe)
cargo fmt --check
```

Release artifacts:

| Artifact | Path |
| --- | --- |
| Server binary | `target/release/galaxy-server.exe` |
| Client DLL | `target/release/galaxy_client.dll` |
| Distribution copies | `dist/galaxy-server.exe`, `dist/galaxy_client.dll` (+ `server.example.json`, sample `server.info`) |

The DLL imports only Windows system DLLs (KERNEL32, USERENV, WS2_32, ADVAPI32,
bcrypt, bcryptprimitives, ntdll and the UCRT `api-ms-win-crt-*` set). It does
**not** depend on `libgcc_s_seh-1.dll`, `libstdc++` or `vcruntime`; no extra
runtime DLLs need to be copied beside it.

### Tests

* `galaxy-proto` unit tests: message round trips, size/trailing-byte rejection,
  relay frame layouts, IPv4/virtual IP conversion, room ID (2 letters + 9 digits) normalization/validation,
  sanitizers, seat validation.
* `galaxy-client` unit tests: fingerprint/address parsing, compression
  round-trip, incompressible fallback, 4 MiB decompression cap / 1 MiB wire cap,
  zip-bomb rejection, `Send + Sync`.
* `galaxy-client-ffi` unit tests: null handles, buffer-too-small semantics,
  last_error truncation, disconnect snapshot, error-code mapping, seat JSON
  parsing, allocation/free/double-free safety.
* `galaxy-server` unit tests: config defaults/validation/CLI precedence,
  token bucket and auth-ban limiter, admission limits, room info/code masking,
  seat retirement, in-flight guard, Argon2 round trip, certificate
  generation/persistence/server.info, example config completeness.
* `galaxy-server/tests/integration.rs`: **19 end-to-end tests** that spawn the
  real `galaxy-server` binary on an ephemeral localhost UDP port and drive it
  with `galaxy-client`, plus one test that drives the C ABI (the same code in
  `galaxy_client.dll`) through connect/create/publish/join/poll/respond/request/
  buffers/free. Covered scenarios: Hello + create + list + publish + join +
  relay in both directions, seat retirement/room full/SeatsNotReady, wrong code
  and wrong Argon2 password, auth-failure per-IP ban and create_key, oversized
  frames on raw QUIC streams (1 MiB relay, 16 KiB control, malformed bincode,
  protocol mismatch), self/non-member/invalid-destination relay rejection,
  relay message rate limiting with refill, zstd compression savings and stats,
  host disconnect and host LeaveRoom closing guests, TLS pin mismatch, guest
  disconnect cleanup, 8 concurrent requests, control RPC rate limit, per-IP
  connection limit, global/per-IP room and global member limits, idle room
  cleanup, and the full FFI flow.

A manual smoke client is included:

```bash
# terminal 1 (from rust/)
target/release/galaxy-server --listen 127.0.0.1:4433 --data-dir /tmp/galaxy-test
# terminal 2: use the printed connection string
cargo run --release -p galaxy-client --example smoke -- 'galaxy://127.0.0.1:4433#<fingerprint>'
```

---

## 2. Client library (`galaxy-client`)

`GalaxyClient::connect(ConnectTarget, nickname, timeout)` resolves the host,
pins the server certificate by SHA-256 fingerprint (custom rustls verifier; the
TLS 1.3 handshake signature is still verified with the certificate key),
negotiates ALPN `galaxy-together/1`, refuses 0-RTT and performs the Hello RPC.
The overall timeout covers DNS, handshake and Hello.

Address forms accepted by `ConnectTarget::parse(address, fingerprint_override)`:
`host:port`, `host`, `host:port#fingerprint`, and
`galaxy://host:port#fingerprint` (default port 4433). A non-empty override
fingerprint wins over the fragment. Fingerprints are 64 hex characters,
case-insensitive, and may include `:` or whitespace. IPv6 literals must be
bracketed. There is no insecure (unpinned) mode.

Methods: `disconnect` (idempotent), `create_room`, `join_room`, `list_rooms`,
`publish_seats`, `room_status`, `leave_room`, `ping`, `refresh`, `request`,
`poll_incoming`, `incoming_preview`, `respond`, `stats`, plus state accessors.
`request` is `Send` and supports concurrent calls on one connection; each call
uses its own bidirectional stream. Server-pushed relay streams are accepted by
a background task. Incoming requests wait in a 64-entry FIFO
(`INCOMING_QUEUE_CAP`); when it is full the library immediately writes a relay
error response for the new request. A polled request waits up to 175 s for
`respond` (the server's default relay timeout is 180 s); after that, or if the
application never polls it, the response is dropped and the server reports the
target as unavailable/timed out.

Congestion control: both the client and the server configure quinn's BBR
congestion controller (`quinn::congestion::BbrConfig::default()`) instead of the
default Cubic, for better behaviour on lossy/high-RTT links. Keep-alive (10 s),
idle timeout (60 s), stream limits and 0-RTT-off are unchanged.

Compression: relay payloads of at least 128 bytes are zstd-compressed with
level 1; the compressed form is used only if it is strictly smaller. The wire
payload cap is 1 MiB and the decompressed cap is 4 MiB (enforced while reading
with a hard `take` limit, so a zip bomb cannot allocate beyond the cap). The
server only routes the opaque payload and flags.

Stats count relay payload bytes (not frame headers or control RPCs):
`requests_sent/received`, `responses_sent/received`, `raw_bytes_sent/received`,
`wire_bytes_sent/received`, `bytes_saved_sent/received`,
`compressed_sent/received`, `control_rpcs`, `control_rpc_errors`,
`payloads_rejected`, queue/pending lengths and sent/received compression ratios.

---

## 3. FFI (`galaxy-client-ffi` → `galaxy_client.dll`)

All 16 functions from section 5 of the design are exported with C linkage
(`#[no_mangle] pub extern "C"`), verified in the PE export table:

```
galaxy_client_new, galaxy_client_free, galaxy_client_connect,
galaxy_client_disconnect, galaxy_client_create_room, galaxy_client_join_room,
galaxy_client_list_rooms, galaxy_client_publish_seats, galaxy_client_refresh,
galaxy_client_leave_room, galaxy_client_request, galaxy_client_free_bytes,
galaxy_client_poll_request, galaxy_client_respond, galaxy_client_stats,
galaxy_client_last_error
```

Every entry point is wrapped in `catch_unwind`; a panic is reported as `-99`
and never crosses the ABI. Each handle owns a one-worker Tokio runtime, so
server-pushed relay requests keep arriving while the C# main thread only pumps
`galaxy_client_poll_request`. Control-plane functions are serialised per handle
by a mutex; `request` may be called concurrently from worker threads.

### Error codes and mapping

| Code | Meaning | Produced when |
| --- | --- | --- |
| `-1` | bad argument | null handle/required pointer, invalid UTF-8, bad address/fingerprint/timeout/port/JSON, null data with len > 0 |
| `-2` | not connected | no successful connect (or after explicit disconnect) |
| `-3` | timeout / target unavailable | connect or request timeout; relay status 2 (target unavailable/timed out); unknown/expired relay request id in `respond` |
| `-4` | network/protocol | QUIC/TLS transport or handshake failure, certificate fingerprint mismatch, ALPN failure, protocol mismatch (ServerMsg ProtocolMismatch), malformed server frame |
| `-5` | server rejected | ServerMsg::Error other than the special cases below; relay status 1 (including "not in a room", "cannot relay to self", "relay rate limit exceeded", "target unavailable" only for status 1) |
| `-6` | not in room | ServerMsg::Error NotInRoom (e.g. `leave_room` when not in a room) |
| `-7` | busy | ServerMsg::Error RateLimited or Busy (control rate limit, room limits, member limit, auth ban is `-5`) |
| `-8` | buffer too small | JSON/IP/data output buffer too small (see below) |
| `-9` | payload too large | local raw payload > 4 MiB, compressed wire payload > 1 MiB, local respond > 4 MiB / > 1 MiB wire, oversized `request`/`respond` lengths |
| `-10` | closed | operation on a connection the peer closed (e.g. host closed the room, guest's connection closed by server) |
| `-99` | internal | caught panic, Argon2/TLS-config/runtime internal errors, unexpected state |

Notes:
* `Banned` maps to `-5` and is detectable from `last_error` text
  (`server rejected request: Banned: ...`). `AlreadyInRoom`, `Full`,
  `SeatsNotReady`, `SeatsInvalid`, `NotHost`, `Unauthorized`,
  `InvalidCredentials`, `RoomClosed`, `PayloadTooLarge` and `Internal` also
  map to `-5`. `ProtocolMismatch` maps to `-4`.
* `galaxy_client_request` to an empty seat returns `-3` (relay status 2), while
  self/invalid/rate-limited relay requests return `-5` (relay status 1).
* A non-empty `last_error` is set for every failure; it is not cleared by
  subsequent success. `galaxy_client_last_error` returns the full UTF-8 byte
  length (excluding NUL) and writes a NUL-terminated, possibly truncated copy
  when the buffer has room.

### Output-buffer conventions

* String/JSON outputs (`out_json`): on success the buffer holds NUL-terminated
  UTF-8 and `*out_len` is the JSON **byte length excluding the NUL**. If the
  buffer is too small (or null) the function returns `-8`, writes no partial
  JSON (first byte cleared when capacity > 0), sets `*out_len` to the **required
  capacity including the NUL**, and sets `last_error`. `out_len` may be null
  (then a small buffer still returns `-8` but cannot report the size).
  Blocking-call failures set `*out_len = 0`.
* `galaxy_client_request`: initialize `*out_data = NULL`, `*out_len = 0` on
  entry. On success `*out_data` is an owned, non-null buffer (even for an empty
  payload) and `*out_len` is its byte length. Release it with
  `galaxy_client_free_bytes(ptr, len)`; the implementation tracks allocations
  itself, so `len` is accepted for C compatibility but ignored and a wrong
  `len` cannot corrupt the heap. Double frees are ignored. On failure the
  outputs are NULL/0.
* `galaxy_client_free_bytes(NULL, n)` is a no-op.
* `galaxy_client_poll_request`: returns `1` and fills all outputs when a request
  was dequeued; returns `0` when the queue is empty (outputs zeroed); returns
  `-2` when the handle is not connected. `out_source_ip` is the peer's virtual
  IPv4 string (NUL-terminated, `ip_cap` bytes); `out_port` is the local virtual
  port the peer addressed (forwarded by the server in the inbound relay frame);
  `out_data`/`*out_len` are the decompressed C# request envelope. If
  `data_cap` is too small the function returns `-8`, sets `*out_len` to the
  required data length and **does not dequeue** the request. If `ip_cap` is too
  small it returns `-8` with `*out_len = 0` (do not dequeue either). `out_data`
  may be NULL only when the request is empty.
* `galaxy_client_respond`: id comes from `poll_request`. The data is the raw C#
  response envelope; the native layer compresses if beneficial and writes the
  relay response asynchronously. Returns `0` once queued, `-9` if too large
  (the id stays valid until expiry), `-3` if the id is unknown/expired, `-2` /
  `-10` if disconnected.
* `galaxy_client_disconnect` closes the connection and clears room state, but
  keeps the handle usable for `refresh` (`{"connected":false,"in_room":false}`),
  `stats` and reconnecting via `galaxy_client_connect`. Reconnect replaces the
  old session. `refresh` never fails merely because the client is or became
  disconnected: it returns `{"connected":false,"in_room":false}` with return
  code 0. Other JSON calls still require a connection.

### JSON shapes

Exactly as in the design (field names snake_case):

* connect: `{"connected":true,"server_name":...,"protocol":1,"build":766861,"motd":...,"max_members_per_room":8,"create_key_required":false,"address":"host:port","fingerprint":"<64 hex>"}`
* create/join/publish/refresh-in-room: `{"connected":true,"in_room":true,"room":<RoomInfo>}`
* refresh connected but not in room: `{"connected":true,"in_room":false}`
* refresh disconnected: `{"connected":false,"in_room":false}`
* list_rooms: `{"rooms":[<RoomListing>...]}`
* `RoomInfo`: `room_code, room_name, max_players, host_ip, my_ip, my_seat,
  my_seat_code, seats_ready, members[{seat,nickname,ip,host}]`. The host's
  `my_seat_code` is `""` (host seat 1 has no server-published code); guests get
  the assigned seat's published code. Members are sorted by seat.
* `publish_seats` input: `{"seats":[{"seat":2,"code":"2-..."},...]}` (JSON
  parsed by the native layer; malformed input returns `-1`).
* `galaxy_client_stats` JSON (all fields always present):
  `connected, in_room, requests_sent, requests_received, responses_sent,
  responses_received, raw_bytes_sent, wire_bytes_sent, raw_bytes_received,
  wire_bytes_received, bytes_saved_sent, bytes_saved_received, compressed_sent,
  compressed_received, control_rpcs, control_rpc_errors, payloads_rejected,
  incoming_queue, pending_responses, compression_ratio_sent,
  compression_ratio_received`. Byte counters count relay payload bytes only
  (raw = before compression, wire = on the wire after compression); ratios are
  wire/raw (1.0 = no compression). For a handle that never connected the JSON
  contains zeros and `connected:false`.

---

## 4. Server (`galaxy-server`)

`galaxy-server` binds one UDP socket with quinn, serves 0x01 control RPCs and
0x10/0x11/0x12 relay frames, and manages rooms. Runtime layout: one accept
loop, a per-connection accept-stream loop, a task per bidirectional stream, a
periodic cleanup/stats task. Room/membership bookkeeping is behind a single hub
mutex held only for short non-async critical sections; password hashing and
verification use Tokio's blocking pool. See `deploy/README.md` for every config
field, defaults, CLI flags, systemd/Docker deployment and the production
checklist. Summary of behaviour:

* **Admission**: per-IP connection-rate token bucket, global and per-IP
  connection caps, then QUIC handshake (with timeout) and connection
  registration. Rejected handshakes are refused at the QUIC layer.
* **Hello**: sanitises the nickname; returns server name, protocol/build,
  MOTD, max members per room, create_key_required.
* **CreateRoom**: requires the create_key (constant-time comparison of SHA-256
  digests) when configured; validates/sanitises name (1..=32 chars), password
  (0..=64 chars) and max_players (2..=min(8, max_members_per_room)); checks
  already-in-room, per-IP room cap, global room cap and global member cap;
  Argon2id-hashes non-empty passwords; allocates a unique 11-character room ID
  (2 random uppercase letters + 9 random digits, e.g. `AB123456789`) and seat 1 /
  10.77.0.1 for the host.
* **PublishSeats**: host only, complete/unique/valid codes for every seat
  2..=max_players; sets seats_ready. Re-publishing is only allowed while no
  guest has ever joined (changing keys already handed out would break them).
* **JoinRoom**: case-insensitive code (whitespace/hyphens stripped), generic
  InvalidCredentials for bad format/unknown room/wrong password (Argon2id
  verify), SeatsNotReady / Full, assigns the lowest **never-used** published
  seat, returns that seat's code; occupied seats are retired forever even after
  the member leaves or disconnects. Per-IP auth failures are counted in a
  window and trigger a temporary ban (Banned) after the configured threshold;
  successful auth clears the counter. Unknown-room/invalid-code joins perform a
  dummy Argon2 verification so timing does not trivially reveal room existence.
* **ListRooms**: all live rooms with room_code (public room ID for list/search/direct join), name, host nickname, active player count,
  max_players, has_password, seats_ready; sorted case-insensitively by name/host.
* **RoomStatus / Refresh**: current RoomInfo for members; NotInRoom otherwise.
  RoomStatus updates the room's idle timer.
* **LeaveRoom / disconnect**: guests leave immediately (seat stays retired);
  the host leaving via LeaveRoom or disconnecting closes the room, clears all
  memberships, and sends QUIC CONNECTION_CLOSE (code 4) to every guest. The host
  connection itself survives an explicit `leave_room` and can create/join again.
* **Relay**: sender must be a member; destination must be a virtual IP
  10.77.0.2..8 of another active member in the same room; port 1..=65535; flags
  only bit0. Source message/byte buckets are charged atomically, per-member and
  per-target in-flight limits are enforced, and a timeout (default 180 s) covers
  opening the target stream, writing the inbound frame and reading the
  target's response. The target's response charges the target's own buckets.
  Invalid/self/non-member/rate-limited requests get relay status 1; unavailable
  or timed-out targets get status 2. The server never reads or modifies relay
  payload bytes (only headers).
* **Cleanup**: idle rooms (no control/relay activity for
  `room_idle_timeout_secs`, default 6 h, 0 disables) have their guests
  disconnected and membership cleared; the host connection stays up. Expired
  auth bans and stale rate buckets are pruned by the same sweep. QUIC idle
  timeout (60 s) and keep-alive (10 s) handle dead connections.
* **Logs**: startup prints the connection string and writes
  `<data_dir>/server.info`; tracing logs never include passwords, the access
  key, seat codes, payloads, or full room codes (room logs use a two-character
  prefix plus `**`). IPs, connection ids, seats, counters and error classes are
  logged. Periodic stats every `stats_interval_secs` (0 disables).
* **Shutdown**: Ctrl-C (all platforms) / SIGTERM (Unix) stop accepting, close
  the endpoint (CONNECTION_CLOSE code 1), and exit. The server never opens a
  TCP socket.

---

## 5. Deliberate deviations from / clarifications of the design doc

1. **Hello carries a nickname** (`ClientMsg::Hello { protocol, build, nickname }`).
   The v1 message list has no field for the nickname anywhere, yet
   `MemberInfo.nickname` and the FFI `connect(..., nickname, ...)` require one.
   The nickname is appended to Hello, sanitised server-side (control characters
   removed, trimmed, max 24 chars, empty becomes `Player`). The C ABI is
   unchanged.
2. **Relay inbound frame 0x11 includes `dest_port`**: layout is
   `source_ip:u32 BE | dest_port:u16 BE | flags:u8 | payload_len:u32 LE | payload`.
   The design's 0x11 omitted the port even though the FFI `poll_request`
   contract requires the addressed local virtual port. Relay request (0x10) and
   response (0x12) layouts follow the design.
3. **Binary spelling**: the design names the binary `galaxy-server`; Cargo
   therefore produces `target/release/galaxy-server.exe`. `dist/` contains it
   under that canonical name (and a byte-identical `galaxy_server.exe` alias for
   scripts expecting the spelling in the task brief). The DLL is exactly
   `galaxy_client.dll`.
4. **Seat re-publishing** after a guest has joined returns `BadRequest`; the
   design only defines initial publishing. This protects seat codes already
   handed to guests. Re-publishing before any guest joins is allowed.
5. **Extra configuration knobs** (all optional, defaults shown in
   `deploy/server.example.json`): `server_name`, `motd`,
   `max_total_members`, `handshake_timeout_secs`, `room_idle_timeout_secs`,
   `cleanup_interval_secs`, `stats_interval_secs`, `max_concurrent_streams`,
   `max_rooms_per_ip`, `max_members_per_room`. They implement the design's
   "see config" limits and idle cleanup.
6. **Timing-equalised join failures** (dummy Argon2 verification for unknown
   rooms) is an addition beyond the uniform `InvalidCredentials` error text.
7. **FFI output/error conventions** fill gaps in section 5 (out_len semantics,
   `-8` details, which ServerMsg error maps to which code, empty host seat
   code, stats JSON shape). They are documented in this README and asserted by
   tests.
8. **Client-side local enforcement**: `request` rejects raw > 4 MiB and
   compressed > 1 MiB before sending (reported as `-9`), and the server
   additionally rejects oversized frames by header without allocating the body.
9. **Relay response charging**: both requests (charged to the sender) and
   relayed responses (charged to the responding target) consume the
   per-member message/byte buckets. A controlled test can therefore observe
   that a member that just responded has also spent budget.
10. **BBR congestion control** (`quinn::congestion::BbrConfig::default()`) is
    enabled on both ends instead of quinn's default Cubic; this is a transport
    tuning choice, not a protocol change.
11. **Empty `create_key`** is the built-in default and the example config, so
    local testing needs no secret; the server logs a warning at startup and
    `deploy/README.md` instructs setting a strong key for production.

---

## 6. Known limitations

* **No end-to-end-hidden payloads**: TLS terminates at the server, which can
  observe relay payload plaintext while routing it. The C# layer's HMAC
  envelopes protect integrity/authenticity, and the design's threat model is a
  trusted self-hosted server.
* **No persistence/accounts**: rooms and seats do not survive a restart; there
  is no room recovery, login or cross-restart identity. Hosts recreate rooms.
* **One room per connection**, seats never reused, host-authoritative gameplay
  (server does not run the game) — as designed.
* **Docker and systemd artifacts were not executed in the development
  environment** (Windows, no Docker). The Dockerfile/systemd unit are written to
  the standard patterns; the Linux build itself was not compiled here (only the
  Windows GNU target was built and tested).
* **Graceful Ctrl-C/SIGTERM** is implemented with `tokio::signal` and is not
  covered by the automated tests (the tests kill the server process); the Unix
  SIGTERM branch compiles only on Unix and was not run on Windows.
* **Relay task lifetime**: a relay task waits for the target's response until
  the target answers, the target fails, or the 180 s relay timeout elapses, even
  if the source already gave up. In-flight limits and per-member buckets bound
  the resource usage; cancellation on source reset is not implemented.
* **Per-IP limits** apply to the canonical peer IP; users behind one NAT share
  the connection/auth-failure limits. The auth ban blocks Create/Join from that
  IP for the ban duration, not the QUIC transport itself.
* **Argon2 CPU cost** is bounded only by the per-IP ban/control rate limits and
  Tokio's blocking pool; there is no global password-hashing semaphore.
* **Client stats** cover relay payload bytes only (no QUIC framing/header
  overhead) and are per handle/session (reset on reconnect with a new handle).
* **Frames are processed one request per bidirectional stream**; there is no
  request pipelining within a single stream (each request/response is its own
  stream, as designed).
* **Windows GNU build only** was verified. The client DLL is x86_64; the C# host
  must be 64-bit.
