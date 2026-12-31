//! Reusable QUIC client for the Galaxy Together relay/room server.
//!
//! Built on quinn 0.11 + rustls 0.23 (ring). Features:
//! * certificate SHA-256 fingerprint pinning (self-signed servers are safe),
//! * control RPCs (Hello/Create/Join/List/PublishSeats/Status/Leave/Ping),
//! * request/response relay streams with server-pushed inbound requests,
//! * zstd compression (threshold 128 bytes) with a hard decompression cap,
//! * byte/compression statistics and connection/room state,
//! * concurrent requests and concurrent incoming relay streams.
//!
//! The FFI crate wraps this library; integration tests in `galaxy-server` use it
//! directly against a real server process.

pub mod compress;
pub mod error;
pub mod stats;
pub mod tls;

pub use compress::{prepare_payload, restore_payload, PreparedPayload, COMPRESSION_THRESHOLD};
pub use error::ClientError;
pub use stats::{ClientStats, StatsCounters};
pub use tls::{build_client_config, SNI_SERVER_NAME};

use std::collections::{HashMap, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use galaxy_proto::{
    decode_control_response_body, encode_control_request, encode_relay_request,
    encode_relay_response, normalize_room_code, sanitize_nickname, ClientMsg, ErrorCode,
    RelayResponse, RoomInfo, RoomListing, SeatCode, ServerMsg, ALPN, GAME_BUILD,
    KIND_CONTROL_RESPONSE, KIND_RELAY_INBOUND, KIND_RELAY_RESPONSE, MAX_CONTROL_RESPONSE_BODY,
    MAX_FRAME_TOTAL_LEN, PROTOCOL_VERSION, RELAY_FLAG_ZSTD, RELAY_STATUS_ERROR, RELAY_STATUS_OK,
    RELAY_STATUS_UNAVAILABLE,
};
use quinn::{Connection, Endpoint, RecvStream, SendStream};
use tokio::sync::oneshot;

/// Maximum number of server-pushed relay requests waiting for `poll_incoming`.
pub const INCOMING_QUEUE_CAP: usize = 64;
/// How long the client keeps an inbound request alive while waiting for the
/// application to call `respond`. Slightly below the server's 180 s default so
/// the server timeout normally wins.
pub const INCOMING_RESPONSE_TIMEOUT: Duration = Duration::from_secs(175);
/// Default timeout for control RPCs when a caller does not care to choose one.
pub const DEFAULT_CONTROL_TIMEOUT: Duration = Duration::from_secs(10);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn read<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|p| p.into_inner())
}

fn write<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|p| p.into_inner())
}

// ---------------------------------------------------------------------------
// Connection target parsing
// ---------------------------------------------------------------------------

/// Parsed server address + pinned fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectTarget {
    pub host: String,
    pub port: u16,
    pub fingerprint: [u8; 32],
    pub fingerprint_hex: String,
    /// Normalized `host:port` (without scheme or #fingerprint).
    pub display_address: String,
}

impl ConnectTarget {
    /// Parse the accepted address forms:
    /// `host:port`, `host:port#fingerprint`, `galaxy://host:port#fingerprint`, and
    /// `host` (port defaults to 4433). A non-empty `fingerprint_override` takes
    /// priority over the URL fragment.
    pub fn parse(address: &str, fingerprint_override: &str) -> Result<Self, ClientError> {
        let raw = address.trim();
        if raw.is_empty() {
            return Err(ClientError::InvalidArgument(
                "address must not be empty".into(),
            ));
        }
        // Strip an optional galaxy:// scheme (case-insensitive).
        let rest = if raw.len() >= 9 && raw[..9].eq_ignore_ascii_case("galaxy://") {
            &raw[9..]
        } else {
            raw
        };
        let (hostport_raw, fragment) = match rest.split_once('#') {
            Some((a, b)) => (a, Some(b)),
            None => (rest, None),
        };
        let hostport = hostport_raw.trim().trim_end_matches('/');
        if hostport.is_empty() {
            return Err(ClientError::InvalidArgument("address has no host".into()));
        }
        let override_fp = fingerprint_override.trim();
        let fp_text = if !override_fp.is_empty() {
            override_fp.to_string()
        } else if let Some(frag) = fragment {
            percent_decode(frag.trim())
        } else {
            return Err(ClientError::InvalidArgument(
                "fingerprint is required (pass it as a parameter or after '#' in the address)"
                    .into(),
            ));
        };
        let fingerprint = parse_fingerprint(&fp_text)?;
        let fingerprint_hex = hex::encode(fingerprint);

        let (host, port) = parse_host_port(hostport)?;
        let display_address = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        Ok(ConnectTarget {
            host,
            port,
            fingerprint,
            fingerprint_hex,
            display_address,
        })
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_host_port(hostport: &str) -> Result<(String, u16), ClientError> {
    if let Some(rest) = hostport.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| ClientError::InvalidArgument("unterminated '[' in address".into()))?;
        if host.is_empty() {
            return Err(ClientError::InvalidArgument("empty host in address".into()));
        }
        let after = after.trim();
        let port = if after.is_empty() {
            galaxy_proto::DEFAULT_PORT
        } else if let Some(p) = after.strip_prefix(':') {
            parse_port(p)?
        } else {
            return Err(ClientError::InvalidArgument(
                "unexpected text after ']' in address".into(),
            ));
        };
        Ok((host.to_string(), port))
    } else {
        let colons = hostport.bytes().filter(|b| *b == b':').count();
        if colons == 0 {
            Ok((hostport.to_string(), galaxy_proto::DEFAULT_PORT))
        } else if colons == 1 {
            let (host, p) = hostport
                .split_once(':')
                .ok_or_else(|| ClientError::InvalidArgument("bad address".into()))?;
            if host.is_empty() {
                return Err(ClientError::InvalidArgument("empty host in address".into()));
            }
            Ok((host.to_string(), parse_port(p)?))
        } else {
            Err(ClientError::InvalidArgument(
                "IPv6 addresses must be written in brackets, e.g. [::1]:4433".into(),
            ))
        }
    }
}

fn parse_port(p: &str) -> Result<u16, ClientError> {
    let port: u16 = p
        .trim()
        .parse()
        .map_err(|_| ClientError::InvalidArgument(format!("invalid port '{p}'")))?;
    if port == 0 {
        return Err(ClientError::InvalidArgument(
            "port must be in 1..=65535".into(),
        ));
    }
    Ok(port)
}

/// Parse a SHA-256 fingerprint written as hex, optionally with ':' separators
/// or whitespace (e.g. `AA:BB:...`). Case-insensitive.
pub fn parse_fingerprint(text: &str) -> Result<[u8; 32], ClientError> {
    let mut cleaned = String::with_capacity(64);
    for ch in text.chars() {
        if ch == ':' || ch == '-' || ch.is_whitespace() {
            continue;
        }
        if !ch.is_ascii_hexdigit() {
            return Err(ClientError::InvalidArgument(
                "fingerprint must be a 64-character SHA-256 hex string".into(),
            ));
        }
        cleaned.push(ch);
    }
    if cleaned.len() != 64 {
        return Err(ClientError::InvalidArgument(format!(
            "fingerprint must contain 64 hex characters (got {})",
            cleaned.len()
        )));
    }
    let bytes = hex::decode(&cleaned)
        .map_err(|_| ClientError::InvalidArgument("fingerprint is not valid hex".into()))?;
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

// ---------------------------------------------------------------------------
// Public data structures
// ---------------------------------------------------------------------------

/// Server identity returned by the Hello RPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerHello {
    pub server_name: String,
    pub protocol: u16,
    pub build: u32,
    pub motd: String,
    pub max_members_per_room: u8,
    pub create_key_required: bool,
}

/// Result of `refresh()`.
#[derive(Debug, Clone)]
pub enum RefreshResult {
    Disconnected,
    Connected {
        in_room: bool,
        room: Option<RoomInfo>,
    },
}

/// Preview of the oldest queued inbound relay request (does not dequeue it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncomingPreview {
    pub id: u64,
    pub source_ip: Ipv4Addr,
    pub port: u16,
    pub len: usize,
}

/// A server-pushed relay request after it has been taken from the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingRequest {
    pub id: u64,
    pub source_ip: Ipv4Addr,
    pub port: u16,
    pub data: Vec<u8>,
}

struct PreparedResponse {
    flags: u8,
    wire: Vec<u8>,
    raw_len: usize,
}

struct QueueEntry {
    id: u64,
    source_ip: Ipv4Addr,
    port: u16,
    data: Vec<u8>,
    responder: oneshot::Sender<PreparedResponse>,
}

struct SessionState {
    endpoint: Option<Endpoint>,
    conn: Option<Connection>,
    connected: bool,
    hello: Option<ServerHello>,
    room: Option<RoomInfo>,
    in_room: bool,
    address: Option<String>,
    fingerprint: Option<String>,
}

struct Inner {
    state: RwLock<SessionState>,
    stats: StatsCounters,
    incoming: Mutex<VecDeque<QueueEntry>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<PreparedResponse>>>,
    next_id: AtomicU64,
}

/// Cloneable handle to a connected server session.
#[derive(Clone)]
pub struct GalaxyClient {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for GalaxyClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GalaxyClient")
            .field("connected", &self.is_connected())
            .field("in_room", &self.in_room())
            .field("address", &self.address())
            .finish()
    }
}

impl GalaxyClient {
    /// Connect, pin the server certificate, perform the QUIC handshake and
    /// complete the Hello RPC, all within `timeout`.
    pub async fn connect(
        target: ConnectTarget,
        nickname: &str,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        if timeout.is_zero() {
            return Err(ClientError::InvalidArgument(
                "timeout must be positive".into(),
            ));
        }
        let nickname = sanitize_nickname(nickname);
        let (quic_config, pin_mismatch) = build_client_config(target.fingerprint)?;

        let attempt = async {
            let addrs = resolve_target(&target).await?;
            let mut last_error: Option<ClientError> = None;
            for addr in addrs {
                let bind: SocketAddr = if addr.is_ipv6() {
                    SocketAddr::from(([0u16; 8], 0))
                } else {
                    SocketAddr::from(([0u8; 4], 0))
                };
                let endpoint = match Endpoint::client(bind) {
                    Ok(e) => e,
                    Err(e) => {
                        last_error = Some(ClientError::Transport(format!(
                            "could not create UDP socket: {e}"
                        )));
                        continue;
                    }
                };
                let connecting =
                    match endpoint.connect_with(quic_config.clone(), addr, SNI_SERVER_NAME) {
                        Ok(c) => c,
                        Err(e) => {
                            last_error = Some(ClientError::Transport(format!(
                                "could not start QUIC connection to {addr}: {e}"
                            )));
                            continue;
                        }
                    };
                let conn = match connecting.await {
                    Ok(c) => c,
                    Err(e) => {
                        if pin_mismatch.load(Ordering::SeqCst) {
                            return Err(ClientError::PinMismatch);
                        }
                        last_error = Some(ClientError::Transport(format!(
                            "QUIC handshake with {addr} failed: {e}"
                        )));
                        continue;
                    }
                };
                // Verify ALPN was negotiated as expected.
                match conn.handshake_data() {
                    Some(data) => match data.downcast::<quinn::crypto::rustls::HandshakeData>() {
                        Ok(hd) if hd.protocol.as_deref() == Some(ALPN) => {}
                        Ok(hd) => {
                            conn.close(quinn::VarInt::from_u32(0), b"alpn mismatch");
                            return Err(ClientError::Protocol(format!(
                                "server did not negotiate ALPN {} (got {:?})",
                                String::from_utf8_lossy(ALPN),
                                hd.protocol
                            )));
                        }
                        Err(_) => {
                            conn.close(quinn::VarInt::from_u32(0), b"handshake data");
                            return Err(ClientError::Protocol(
                                "unexpected TLS handshake data type".into(),
                            ));
                        }
                    },
                    None => {
                        conn.close(quinn::VarInt::from_u32(0), b"no handshake data");
                        return Err(ClientError::Protocol("missing TLS handshake data".into()));
                    }
                }

                let hello_msg = ClientMsg::Hello {
                    protocol: PROTOCOL_VERSION,
                    build: GAME_BUILD,
                    nickname: nickname.clone(),
                };
                let hello = match rpc_on(&conn, &hello_msg, timeout).await {
                    Ok(ServerMsg::Hello {
                        server_name,
                        protocol,
                        build,
                        motd,
                        max_members_per_room,
                        create_key_required,
                    }) => {
                        if protocol != PROTOCOL_VERSION || build != GAME_BUILD {
                            conn.close(quinn::VarInt::from_u32(0), b"protocol mismatch");
                            return Err(ClientError::Protocol(format!(
                                "server protocol/build {protocol}/{build} does not match client {PROTOCOL_VERSION}/{GAME_BUILD}"
                            )));
                        }
                        ServerHello {
                            server_name,
                            protocol,
                            build,
                            motd,
                            max_members_per_room,
                            create_key_required,
                        }
                    }
                    Ok(ServerMsg::Error { code, message }) => {
                        conn.close(quinn::VarInt::from_u32(0), b"hello rejected");
                        return Err(ClientError::Server { code, message });
                    }
                    Ok(other) => {
                        conn.close(quinn::VarInt::from_u32(0), b"bad hello response");
                        return Err(ClientError::Protocol(format!(
                            "unexpected response to Hello: {}",
                            server_msg_name(&other)
                        )));
                    }
                    Err(e) => {
                        conn.close(quinn::VarInt::from_u32(0), b"hello failed");
                        return Err(e);
                    }
                };

                let inner = Arc::new(Inner {
                    state: RwLock::new(SessionState {
                        endpoint: Some(endpoint),
                        conn: Some(conn.clone()),
                        connected: true,
                        hello: Some(hello),
                        room: None,
                        in_room: false,
                        address: Some(target.display_address.clone()),
                        fingerprint: Some(target.fingerprint_hex.clone()),
                    }),
                    stats: StatsCounters::default(),
                    incoming: Mutex::new(VecDeque::new()),
                    pending: Mutex::new(HashMap::new()),
                    next_id: AtomicU64::new(1),
                });
                let client = GalaxyClient {
                    inner: inner.clone(),
                };
                tokio::spawn(close_watcher(inner.clone(), conn.clone()));
                tokio::spawn(incoming_loop(inner, conn));
                return Ok(client);
            }
            Err(last_error
                .unwrap_or_else(|| ClientError::Transport("no usable address resolved".into())))
        };

        match tokio::time::timeout(timeout, attempt).await {
            Ok(result) => result,
            Err(_) => Err(ClientError::Timeout),
        }
    }

    /// Explicitly close the connection and clear room state. Idempotent.
    pub fn disconnect(&self) {
        let (conn, endpoint) = {
            let mut s = write(&self.inner.state);
            let conn = s.conn.take();
            let endpoint = s.endpoint.take();
            s.connected = false;
            s.in_room = false;
            s.room = None;
            s.hello = None;
            (conn, endpoint)
        };
        lock(&self.inner.incoming).clear();
        lock(&self.inner.pending).clear();
        if let Some(conn) = conn {
            conn.close(quinn::VarInt::from_u32(0), b"client disconnect");
        }
        drop(endpoint);
    }

    /// True while the QUIC connection is open.
    pub fn is_connected(&self) -> bool {
        let s = read(&self.inner.state);
        s.connected
            && s.conn
                .as_ref()
                .map(|c| c.close_reason().is_none())
                .unwrap_or(false)
    }

    pub fn in_room(&self) -> bool {
        let s = read(&self.inner.state);
        s.connected && s.in_room
    }

    pub fn server_hello(&self) -> Option<ServerHello> {
        read(&self.inner.state).hello.clone()
    }

    pub fn room_info(&self) -> Option<RoomInfo> {
        read(&self.inner.state).room.clone()
    }

    /// Normalized host:port used for the successful connection.
    pub fn address(&self) -> Option<String> {
        read(&self.inner.state).address.clone()
    }

    /// Lower-case hex SHA-256 the connection is pinned to.
    pub fn fingerprint(&self) -> Option<String> {
        read(&self.inner.state).fingerprint.clone()
    }

    /// Snapshot of byte/compression counters.
    pub fn stats(&self) -> ClientStats {
        let incoming_queue = self.incoming_len();
        let pending_responses = self.pending_len();
        self.inner.stats.snapshot(
            self.is_connected(),
            self.in_room(),
            incoming_queue,
            pending_responses,
        )
    }

    pub fn incoming_len(&self) -> usize {
        lock(&self.inner.incoming).len()
    }

    pub fn pending_len(&self) -> usize {
        lock(&self.inner.pending).len()
    }

    // -- control RPCs -------------------------------------------------------

    async fn rpc(&self, msg: ClientMsg, timeout: Duration) -> Result<ServerMsg, ClientError> {
        if timeout.is_zero() {
            return Err(ClientError::InvalidArgument(
                "timeout must be positive".into(),
            ));
        }
        let conn = self.require_conn()?;
        self.inner
            .stats
            .control_rpcs
            .fetch_add(1, Ordering::Relaxed);
        let result = rpc_on(&conn, &msg, timeout)
            .await
            .map_err(|e| refine_closed(&conn, e));
        if result.is_err() {
            self.inner
                .stats
                .control_rpc_errors
                .fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    fn require_conn(&self) -> Result<Connection, ClientError> {
        let s = read(&self.inner.state);
        match s.conn.as_ref() {
            None => Err(ClientError::NotConnected),
            Some(c) => {
                if c.close_reason().is_some() || !s.connected {
                    Err(ClientError::Closed)
                } else {
                    Ok(c.clone())
                }
            }
        }
    }

    fn set_room(&self, room: Option<RoomInfo>) {
        let mut s = write(&self.inner.state);
        s.in_room = room.is_some();
        s.room = room;
    }

    /// Create a room. The caller becomes host (seat 1, 10.77.0.1).
    pub async fn create_room(
        &self,
        name: &str,
        password: &str,
        max_players: u8,
        access_key: &str,
        timeout: Duration,
    ) -> Result<RoomInfo, ClientError> {
        let msg = ClientMsg::CreateRoom {
            protocol: PROTOCOL_VERSION,
            build: GAME_BUILD,
            name: name.to_string(),
            password: password.to_string(),
            max_players,
            access_key: access_key.to_string(),
        };
        match self.rpc(msg, timeout).await? {
            ServerMsg::Room(info) => {
                self.set_room(Some(info.clone()));
                Ok(info)
            }
            ServerMsg::Error { code, message } => Err(ClientError::Server { code, message }),
            other => Err(ClientError::Protocol(format!(
                "unexpected response to CreateRoom: {}",
                server_msg_name(&other)
            ))),
        }
    }

    /// Join a room by code (case-insensitive) and password. The server assigns
    /// the lowest free seat and returns its seat code in the RoomInfo.
    pub async fn join_room(
        &self,
        code: &str,
        password: &str,
        timeout: Duration,
    ) -> Result<RoomInfo, ClientError> {
        let msg = ClientMsg::JoinRoom {
            protocol: PROTOCOL_VERSION,
            build: GAME_BUILD,
            code: normalize_room_code(code),
            password: password.to_string(),
        };
        match self.rpc(msg, timeout).await? {
            ServerMsg::Room(info) => {
                self.set_room(Some(info.clone()));
                Ok(info)
            }
            ServerMsg::Error { code, message } => Err(ClientError::Server { code, message }),
            other => Err(ClientError::Protocol(format!(
                "unexpected response to JoinRoom: {}",
                server_msg_name(&other)
            ))),
        }
    }

    pub async fn list_rooms(&self, timeout: Duration) -> Result<Vec<RoomListing>, ClientError> {
        let msg = ClientMsg::ListRooms {
            protocol: PROTOCOL_VERSION,
            build: GAME_BUILD,
        };
        match self.rpc(msg, timeout).await? {
            ServerMsg::RoomList { rooms } => Ok(rooms),
            ServerMsg::Error { code, message } => Err(ClientError::Server { code, message }),
            other => Err(ClientError::Protocol(format!(
                "unexpected response to ListRooms: {}",
                server_msg_name(&other)
            ))),
        }
    }

    /// Host only: publish the complete seat -> seat-code map.
    pub async fn publish_seats(
        &self,
        seats: &[SeatCode],
        timeout: Duration,
    ) -> Result<RoomInfo, ClientError> {
        let msg = ClientMsg::PublishSeats {
            protocol: PROTOCOL_VERSION,
            build: GAME_BUILD,
            seats: seats.to_vec(),
        };
        match self.rpc(msg, timeout).await? {
            ServerMsg::Room(info) => {
                self.set_room(Some(info.clone()));
                Ok(info)
            }
            ServerMsg::Error { code, message } => Err(ClientError::Server { code, message }),
            other => Err(ClientError::Protocol(format!(
                "unexpected response to PublishSeats: {}",
                server_msg_name(&other)
            ))),
        }
    }

    /// Fetch the current RoomInfo (members sorted by seat).
    pub async fn room_status(&self, timeout: Duration) -> Result<RoomInfo, ClientError> {
        let msg = ClientMsg::RoomStatus {
            protocol: PROTOCOL_VERSION,
            build: GAME_BUILD,
        };
        match self.rpc(msg, timeout).await? {
            ServerMsg::Room(info) => {
                self.set_room(Some(info.clone()));
                Ok(info)
            }
            ServerMsg::Error { code, message } => {
                if code == ErrorCode::NotInRoom {
                    self.set_room(None);
                }
                Err(ClientError::Server { code, message })
            }
            other => Err(ClientError::Protocol(format!(
                "unexpected response to RoomStatus: {}",
                server_msg_name(&other)
            ))),
        }
    }

    /// Leave the current room. For the host this closes the room (the server
    /// then closes every guest connection); the host connection itself stays
    /// usable for creating/joining another room.
    pub async fn leave_room(&self, timeout: Duration) -> Result<(), ClientError> {
        let msg = ClientMsg::LeaveRoom {
            protocol: PROTOCOL_VERSION,
            build: GAME_BUILD,
        };
        match self.rpc(msg, timeout).await? {
            ServerMsg::Left => {
                self.set_room(None);
                Ok(())
            }
            ServerMsg::Error { code, message } => {
                if code == ErrorCode::NotInRoom {
                    self.set_room(None);
                }
                Err(ClientError::Server { code, message })
            }
            other => Err(ClientError::Protocol(format!(
                "unexpected response to LeaveRoom: {}",
                server_msg_name(&other)
            ))),
        }
    }

    pub async fn ping(&self, nonce: u64, timeout: Duration) -> Result<(), ClientError> {
        let msg = ClientMsg::Ping {
            protocol: PROTOCOL_VERSION,
            build: GAME_BUILD,
            nonce,
        };
        match self.rpc(msg, timeout).await? {
            ServerMsg::Pong { nonce: got } if got == nonce => Ok(()),
            ServerMsg::Pong { .. } => Err(ClientError::Protocol("Pong nonce mismatch".into())),
            ServerMsg::Error { code, message } => Err(ClientError::Server { code, message }),
            other => Err(ClientError::Protocol(format!(
                "unexpected response to Ping: {}",
                server_msg_name(&other)
            ))),
        }
    }

    /// Refresh room state. Never returns an error for a disconnected client;
    /// use `RefreshResult::Disconnected` in that case.
    pub async fn refresh(&self, timeout: Duration) -> Result<RefreshResult, ClientError> {
        match self.require_conn() {
            Ok(_) => {}
            Err(ClientError::NotConnected) | Err(ClientError::Closed) => {
                return Ok(RefreshResult::Disconnected)
            }
            Err(e) => return Err(e),
        }
        let msg = ClientMsg::RoomStatus {
            protocol: PROTOCOL_VERSION,
            build: GAME_BUILD,
        };
        match self.rpc(msg, timeout).await {
            Ok(ServerMsg::Room(info)) => {
                self.set_room(Some(info.clone()));
                Ok(RefreshResult::Connected {
                    in_room: true,
                    room: Some(info),
                })
            }
            Ok(ServerMsg::Error {
                code: ErrorCode::NotInRoom,
                ..
            }) => {
                self.set_room(None);
                Ok(RefreshResult::Connected {
                    in_room: false,
                    room: None,
                })
            }
            Ok(ServerMsg::Error { code, message }) => Err(ClientError::Server { code, message }),
            Ok(other) => Err(ClientError::Protocol(format!(
                "unexpected response to RoomStatus: {}",
                server_msg_name(&other)
            ))),
            Err(ClientError::NotConnected) | Err(ClientError::Closed) => {
                Ok(RefreshResult::Disconnected)
            }
            Err(e) => Err(e),
        }
    }

    // -- relay --------------------------------------------------------------

    /// Send a relay request to `dest_ip:dest_port` and wait for the peer's
    /// response. The payload is zstd-compressed by the native layer when that
    /// helps. Concurrent calls are supported.
    pub async fn request(
        &self,
        dest_ip: Ipv4Addr,
        dest_port: u16,
        data: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, ClientError> {
        if timeout.is_zero() {
            return Err(ClientError::InvalidArgument(
                "timeout must be positive".into(),
            ));
        }
        if dest_port == 0 {
            return Err(ClientError::InvalidArgument(
                "dest port must be in 1..=65535".into(),
            ));
        }
        let conn = self.require_conn()?;
        let prepared = match prepare_payload(data) {
            Ok(p) => p,
            Err(e) => {
                if matches!(e, ClientError::PayloadTooLarge(_)) {
                    self.inner
                        .stats
                        .payloads_rejected
                        .fetch_add(1, Ordering::Relaxed);
                }
                return Err(e);
            }
        };
        let frame = encode_relay_request(dest_ip, dest_port, prepared.flags, &prepared.wire)
            .map_err(|e| ClientError::Protocol(format!("could not encode relay request: {e}")))?;
        let compressed = prepared.flags & RELAY_FLAG_ZSTD != 0;
        let stats = &self.inner.stats;

        let fut = async {
            let (mut send, mut recv) = conn.open_bi().await.map_err(|e| map_conn_err(&conn, e))?;
            send.write_all(&frame)
                .await
                .map_err(|e| map_stream_err(&conn, e))?;
            send.finish().map_err(|e| map_stream_err(&conn, e))?;
            stats.requests_sent.fetch_add(1, Ordering::Relaxed);
            stats.add_raw_sent(
                prepared.raw_len as u64,
                prepared.wire.len() as u64,
                compressed,
            );

            let (kind, body) = read_frame(&mut recv)
                .await
                .map_err(|e| refine_closed(&conn, e))?;
            if kind != KIND_RELAY_RESPONSE {
                return Err(ClientError::Protocol(format!(
                    "unexpected frame kind 0x{kind:02x} on relay request stream"
                )));
            }
            let resp: RelayResponse = galaxy_proto::decode_relay_response_body(&body)
                .map_err(|e| ClientError::Protocol(format!("invalid relay response: {e}")))?;
            stats.responses_received.fetch_add(1, Ordering::Relaxed);
            match resp.status {
                RELAY_STATUS_OK => {
                    let wire_len = resp.payload.len();
                    let raw = restore_payload(&resp.payload, resp.flags)?;
                    stats.add_raw_received(
                        raw.len() as u64,
                        wire_len as u64,
                        resp.flags & RELAY_FLAG_ZSTD != 0,
                    );
                    Ok(raw)
                }
                RELAY_STATUS_ERROR => {
                    let message = String::from_utf8_lossy(&resp.payload).into_owned();
                    stats.add_raw_received(
                        resp.payload.len() as u64,
                        resp.payload.len() as u64,
                        false,
                    );
                    Err(ClientError::RelayRejected(message))
                }
                RELAY_STATUS_UNAVAILABLE => {
                    let message = String::from_utf8_lossy(&resp.payload).into_owned();
                    stats.add_raw_received(
                        resp.payload.len() as u64,
                        resp.payload.len() as u64,
                        false,
                    );
                    Err(ClientError::RelayUnavailable(message))
                }
                other => Err(ClientError::Protocol(format!(
                    "invalid relay status {other}"
                ))),
            }
        };
        match tokio::time::timeout(timeout, fut).await {
            Ok(r) => r,
            Err(_) => Err(ClientError::Timeout),
        }
    }

    /// Peek at the oldest queued inbound relay request without removing it.
    pub fn incoming_preview(&self) -> Option<IncomingPreview> {
        let q = lock(&self.inner.incoming);
        q.front().map(|e| IncomingPreview {
            id: e.id,
            source_ip: e.source_ip,
            port: e.port,
            len: e.data.len(),
        })
    }

    /// Pop the oldest inbound relay request. The returned `id` must be passed
    /// to `respond` (or allowed to expire).
    pub fn poll_incoming(&self) -> Option<IncomingRequest> {
        let entry = {
            let mut q = lock(&self.inner.incoming);
            q.pop_front()?
        };
        let QueueEntry {
            id,
            source_ip,
            port,
            data,
            responder,
        } = entry;
        lock(&self.inner.pending).insert(id, responder);
        Some(IncomingRequest {
            id,
            source_ip,
            port,
            data,
        })
    }

    /// Send the (not yet compressed) response for a previously polled request.
    /// Compression happens here; the response is then written to the relay
    /// stream by the background task.
    pub fn respond(&self, id: u64, raw: &[u8]) -> Result<(), ClientError> {
        self.require_conn()?;
        let prepared = match prepare_payload(raw) {
            Ok(p) => p,
            Err(e) => {
                if matches!(e, ClientError::PayloadTooLarge(_)) {
                    self.inner
                        .stats
                        .payloads_rejected
                        .fetch_add(1, Ordering::Relaxed);
                }
                return Err(e);
            }
        };
        let responder = lock(&self.inner.pending)
            .remove(&id)
            .ok_or(ClientError::RelayNotFound)?;
        responder
            .send(PreparedResponse {
                flags: prepared.flags,
                wire: prepared.wire,
                raw_len: prepared.raw_len,
            })
            .map_err(|_| ClientError::RelayNotFound)
    }
}

// ---------------------------------------------------------------------------
// Internal networking helpers
// ---------------------------------------------------------------------------

async fn resolve_target(target: &ConnectTarget) -> Result<Vec<SocketAddr>, ClientError> {
    let iter = tokio::net::lookup_host((target.host.as_str(), target.port))
        .await
        .map_err(|e| {
            ClientError::Transport(format!("DNS lookup failed for {}: {e}", target.host))
        })?;
    let mut addrs: Vec<SocketAddr> = iter.collect();
    if addrs.is_empty() {
        return Err(ClientError::Transport(format!(
            "DNS lookup for {} returned no addresses",
            target.host
        )));
    }
    // Prefer IPv4 so "localhost" works against 127.0.0.1 servers.
    addrs.sort_by_key(|a| a.is_ipv6());
    addrs.dedup();
    addrs.truncate(4);
    Ok(addrs)
}

fn map_conn_err(conn: &Connection, e: impl std::fmt::Display) -> ClientError {
    if conn.close_reason().is_some() {
        ClientError::Closed
    } else {
        ClientError::Transport(format!("connection error: {e}"))
    }
}

fn map_stream_err(conn: &Connection, e: impl std::fmt::Display) -> ClientError {
    if conn.close_reason().is_some() {
        ClientError::Closed
    } else {
        ClientError::Transport(format!("stream error: {e}"))
    }
}

fn refine_closed(conn: &Connection, err: ClientError) -> ClientError {
    match err {
        ClientError::Transport(_) | ClientError::Timeout if conn.close_reason().is_some() => {
            ClientError::Closed
        }
        other => other,
    }
}

async fn read_frame(recv: &mut RecvStream) -> Result<(u8, Vec<u8>), ClientError> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .map_err(|e| ClientError::Transport(format!("could not read frame length: {e}")))?;
    let total = u32::from_le_bytes(len_buf) as usize;
    if total == 0 || total > MAX_FRAME_TOTAL_LEN {
        return Err(ClientError::Protocol(format!(
            "invalid frame length prefix {total}"
        )));
    }
    let mut kind = [0u8; 1];
    recv.read_exact(&mut kind)
        .await
        .map_err(|e| ClientError::Transport(format!("could not read frame kind: {e}")))?;
    let mut body = vec![0u8; total - 1];
    if !body.is_empty() {
        recv.read_exact(&mut body)
            .await
            .map_err(|e| ClientError::Transport(format!("could not read frame body: {e}")))?;
    }
    Ok((kind[0], body))
}

async fn rpc_on(
    conn: &Connection,
    msg: &ClientMsg,
    timeout: Duration,
) -> Result<ServerMsg, ClientError> {
    let frame = encode_control_request(msg)
        .map_err(|e| ClientError::Protocol(format!("could not encode control request: {e}")))?;
    let fut = async {
        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| map_conn_err(conn, e))?;
        send.write_all(&frame)
            .await
            .map_err(|e| map_stream_err(conn, e))?;
        send.finish().map_err(|e| map_stream_err(conn, e))?;
        let (kind, body) = read_frame(&mut recv)
            .await
            .map_err(|e| refine_closed(conn, e))?;
        if kind != KIND_CONTROL_RESPONSE {
            return Err(ClientError::Protocol(format!(
                "unexpected frame kind 0x{kind:02x} on control stream"
            )));
        }
        if body.len() > MAX_CONTROL_RESPONSE_BODY {
            return Err(ClientError::Protocol(
                "control response exceeds 64 KiB".into(),
            ));
        }
        decode_control_response_body(&body)
            .map_err(|e| ClientError::Protocol(format!("invalid control response: {e}")))
    };
    match tokio::time::timeout(timeout, fut).await {
        Ok(r) => r,
        Err(_) => Err(ClientError::Timeout),
    }
}

fn clear_session(inner: &Inner) {
    lock(&inner.incoming).clear();
    lock(&inner.pending).clear();
    let mut s = write(&inner.state);
    s.connected = false;
    s.in_room = false;
    s.room = None;
    s.hello = None;
    s.endpoint = None;
}

async fn close_watcher(inner: Arc<Inner>, conn: Connection) {
    let _ = conn.closed().await;
    // Only tear down state if this is still the active connection.
    let is_current = {
        let s = read(&inner.state);
        s.conn
            .as_ref()
            .map(|c| c.stable_id() == conn.stable_id())
            .unwrap_or(false)
    };
    if is_current {
        clear_session(&inner);
    }
}

async fn incoming_loop(inner: Arc<Inner>, conn: Connection) {
    loop {
        match conn.accept_bi().await {
            Ok((send, recv)) => {
                let inner = inner.clone();
                let conn = conn.clone();
                tokio::spawn(async move {
                    handle_incoming_stream(inner, conn, send, recv).await;
                });
            }
            Err(_) => break,
        }
    }
}

async fn write_auto_error(send: &mut SendStream, message: &str) {
    if let Ok(frame) = encode_relay_response(RELAY_STATUS_ERROR, 0, message.as_bytes()) {
        if send.write_all(&frame).await.is_ok() {
            let _ = send.finish();
        }
    }
}

async fn handle_incoming_stream(
    inner: Arc<Inner>,
    _conn: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
) {
    // The server writes the whole inbound frame immediately and then waits for
    // our response. Bound the read so a stuck peer cannot pin the task forever.
    let frame = match tokio::time::timeout(Duration::from_secs(30), read_frame(&mut recv)).await {
        Ok(Ok(f)) => f,
        _ => {
            let _ = send.reset(quinn::VarInt::from_u32(0));
            return;
        }
    };
    let (kind, body) = frame;
    if kind != KIND_RELAY_INBOUND {
        write_auto_error(&mut send, "unexpected frame on inbound relay stream").await;
        return;
    }
    let inbound = match galaxy_proto::decode_relay_inbound_body(&body) {
        Ok(i) => i,
        Err(_) => {
            write_auto_error(&mut send, "malformed relay request").await;
            return;
        }
    };
    let raw = match restore_payload(&inbound.payload, inbound.flags) {
        Ok(r) => r,
        Err(_) => {
            write_auto_error(&mut send, "invalid compressed relay request").await;
            return;
        }
    };
    let compressed = inbound.flags & RELAY_FLAG_ZSTD != 0;
    let wire_len = inbound.payload.len();
    inner
        .stats
        .requests_received
        .fetch_add(1, Ordering::Relaxed);
    inner
        .stats
        .add_raw_received(raw.len() as u64, wire_len as u64, compressed);

    let id = inner.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel::<PreparedResponse>();
    let queue_full = {
        let mut q = lock(&inner.incoming);
        if q.len() >= INCOMING_QUEUE_CAP {
            true
        } else {
            q.push_back(QueueEntry {
                id,
                source_ip: inbound.source_ip,
                port: inbound.dest_port,
                data: raw,
                responder: tx,
            });
            false
        }
    };
    if queue_full {
        inner
            .stats
            .payloads_rejected
            .fetch_add(1, Ordering::Relaxed);
        write_auto_error(&mut send, "relay queue full").await;
        return;
    }

    let response = match tokio::time::timeout(INCOMING_RESPONSE_TIMEOUT, rx).await {
        Ok(Ok(resp)) => resp,
        _ => {
            // The application never responded (or the connection went away).
            lock(&inner.incoming).retain(|e| e.id != id);
            lock(&inner.pending).remove(&id);
            // Drop the stream; the server will treat this as target timeout.
            return;
        }
    };

    let frame = match encode_relay_response(RELAY_STATUS_OK, response.flags, &response.wire) {
        Ok(f) => f,
        Err(_) => {
            write_auto_error(&mut send, "response too large").await;
            return;
        }
    };
    inner.stats.responses_sent.fetch_add(1, Ordering::Relaxed);
    inner.stats.add_raw_sent(
        response.raw_len as u64,
        response.wire.len() as u64,
        response.flags & RELAY_FLAG_ZSTD != 0,
    );
    if send.write_all(&frame).await.is_ok() {
        let _ = send.finish();
    }
}

fn server_msg_name(msg: &ServerMsg) -> &'static str {
    match msg {
        ServerMsg::Hello { .. } => "Hello",
        ServerMsg::Room(_) => "Room",
        ServerMsg::RoomList { .. } => "RoomList",
        ServerMsg::Left => "Left",
        ServerMsg::Pong { .. } => "Pong",
        ServerMsg::Error { .. } => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp_hex() -> String {
        (0..64)
            .map(|i| char::from(b"0123456789abcdef"[i % 16]))
            .collect()
    }

    #[test]
    fn client_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<GalaxyClient>();
    }

    #[test]
    fn parse_fingerprint_accepts_colons_spaces_and_case() {
        let hex = fp_hex();
        let a = parse_fingerprint(&hex).unwrap();
        let spaced: String = hex
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap().to_uppercase())
            .collect::<Vec<_>>()
            .join(": ");
        let b = parse_fingerprint(&spaced).unwrap();
        assert_eq!(a, b);
        assert_eq!(hex::encode(a), fp_hex());
        assert!(parse_fingerprint("abc").is_err());
        assert!(parse_fingerprint(&"g".repeat(64)).is_err());
        assert!(parse_fingerprint(&"a".repeat(63)).is_err());
        assert!(parse_fingerprint(&"a".repeat(65)).is_err());
    }

    #[test]
    fn parse_target_forms() {
        let hex = fp_hex();
        let expect = parse_fingerprint(&hex).unwrap();

        let t = ConnectTarget::parse("127.0.0.1:4433", &hex).unwrap();
        assert_eq!((t.host.as_str(), t.port), ("127.0.0.1", 4433));
        assert_eq!(t.fingerprint, expect);
        assert_eq!(t.display_address, "127.0.0.1:4433");
        assert_eq!(t.fingerprint_hex, hex);

        let t = ConnectTarget::parse(&format!("galaxy://example.com:5555#{hex}"), "").unwrap();
        assert_eq!((t.host.as_str(), t.port), ("example.com", 5555));
        assert_eq!(t.fingerprint, expect);

        let t = ConnectTarget::parse(
            "galaxy://example.com#AA:BB",
            &format!(" {} ", hex.to_uppercase()),
        )
        .unwrap();
        assert_eq!(t.port, galaxy_proto::DEFAULT_PORT);
        assert_eq!(t.host, "example.com");
        assert_eq!(t.fingerprint, expect);

        let t = ConnectTarget::parse("example.com", &hex).unwrap();
        assert_eq!(t.port, 4433);
        assert_eq!(t.display_address, "example.com:4433");

        let t = ConnectTarget::parse("[::1]:6000", &hex).unwrap();
        assert_eq!(t.host, "::1");
        assert_eq!(t.port, 6000);
        assert_eq!(t.display_address, "[::1]:6000");

        let t = ConnectTarget::parse(
            "example.com:4433#AA%3ABB",
            &format!("{}:{}", &hex[..62], "AA"),
        )
        .unwrap();
        assert_eq!(t.port, 4433);
    }

    #[test]
    fn parse_target_rejections() {
        let hex = fp_hex();
        assert!(ConnectTarget::parse("", &hex).is_err());
        assert!(ConnectTarget::parse("host:1234", "").is_err());
        assert!(ConnectTarget::parse("host:1234#nothex", "").is_err());
        assert!(ConnectTarget::parse("host:0", &hex).is_err());
        assert!(ConnectTarget::parse("host:99999", &hex).is_err());
        assert!(ConnectTarget::parse(":1234", &hex).is_err());
        assert!(ConnectTarget::parse("galaxy://", &hex).is_err());
        assert!(ConnectTarget::parse("[::1:1234", &hex).is_err());
        assert!(ConnectTarget::parse("a:b:c", &hex).is_err());
    }
}
