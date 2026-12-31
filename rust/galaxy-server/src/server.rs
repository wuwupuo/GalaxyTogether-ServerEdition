//! QUIC server: connection admission, control-plane handlers, room registry
//! and the relay data plane. UDP only (quinn); there is no TCP listener.
//!
//! Concurrency model: all room/membership bookkeeping is protected by a single
//! `Hub` mutex (short critical sections, never held across an await), with a
//! per-room state mutex. Per-connection control requests are additionally
//! serialised by `Conn::control_lock` so Create/Join/Publish cannot race on the
//! same connection. Password hashing/verification (Argon2id) runs on the
//! blocking pool outside the hub lock.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use galaxy_proto::{
    decode_control_request_body, decode_relay_request_body, decode_relay_response_body,
    encode_control_response, encode_relay_inbound, encode_relay_response, generate_room_code,
    host_virtual_ip, is_valid_room_code, max_allowed_players, normalize_room_code,
    sanitize_nickname, sanitize_room_name, seat_from_ip, seat_ip, valid_max_players,
    valid_password, validate_published_seats, ClientMsg, ErrorCode, MemberInfo, ProtoError,
    RelayRequest, RelayResponse, RoomInfo, RoomListing, SeatCode, ServerMsg, ALPN,
    FIRST_GUEST_SEAT, GAME_BUILD, HOST_SEAT, KIND_CONTROL_REQUEST, KIND_RELAY_REQUEST,
    KIND_RELAY_RESPONSE, MAX_CONTROL_REQUEST_BODY, MAX_RELAY_REQUEST_BODY, MAX_RELAY_RESPONSE_BODY,
    PROTOCOL_VERSION, RELAY_STATUS_ERROR, RELAY_STATUS_UNAVAILABLE,
};
use quinn::{Connection, Endpoint, RecvStream, SendStream, VarInt};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::cert::{build_quinn_server_config, ensure_identity, write_server_info, ServerInfoDoc};
use crate::config::{load_config, Cli, Config};
use crate::ratelimit::{AuthLimiter, TokenBucket};

/// Application close codes sent to peers.
pub const CLOSE_SERVER_SHUTDOWN: u32 = 1;
pub const CLOSE_ROOM_CLOSED: u32 = 4;

/// How long a client may take to send a request frame header/body.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);

pub type ConnId = u64;

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

struct MemberSlot {
    conn_id: ConnId,
    seat: u8,
    nickname: String,
    budget_msg: TokenBucket,
    budget_bytes: TokenBucket,
}

struct RoomState {
    /// Active members by seat (host at seat 1).
    seats: BTreeMap<u8, MemberSlot>,
    /// Published seat codes by seat (seats 2..=max_players).
    codes: BTreeMap<u8, String>,
    /// Seats that have ever been occupied; never reused.
    used_seats: BTreeSet<u8>,
    seats_ready: bool,
    last_activity: Instant,
    /// In-flight relay requests keyed by member connection id.
    in_flight: HashMap<ConnId, u32>,
}

struct Room {
    code: String,
    name: String,
    /// Argon2id PHC string; empty means no password.
    password_hash: String,
    max_players: u8,
    host_conn_id: ConnId,
    host_ip: IpAddr,
    state: Mutex<RoomState>,
}

#[derive(Debug, Clone)]
struct Membership {
    room_code: String,
}

struct Conn {
    id: ConnId,
    ip: IpAddr,
    conn: Connection,
    nickname: Mutex<String>,
    control_bucket: Mutex<TokenBucket>,
    control_lock: tokio::sync::Mutex<()>,
    membership: Mutex<Option<Membership>>,
}

struct Hub {
    rooms: HashMap<String, Arc<Room>>,
    conns: HashMap<ConnId, Arc<Conn>>,
    conns_per_ip: HashMap<IpAddr, usize>,
    rooms_per_ip: HashMap<IpAddr, usize>,
    total_conns: usize,
    total_members: usize,
    next_conn_id: ConnId,
    conn_rate: HashMap<IpAddr, TokenBucket>,
    auth: AuthLimiter,
}

impl Hub {
    fn new(cfg: &Config) -> Self {
        Self {
            rooms: HashMap::new(),
            conns: HashMap::new(),
            conns_per_ip: HashMap::new(),
            rooms_per_ip: HashMap::new(),
            total_conns: 0,
            total_members: 0,
            next_conn_id: 1,
            conn_rate: HashMap::new(),
            auth: AuthLimiter::new(
                cfg.auth_failures_before_ban,
                Duration::from_secs(cfg.auth_failure_window_secs),
                Duration::from_secs(cfg.auth_ban_secs),
            ),
        }
    }
}

#[derive(Default)]
struct ServerStats {
    connections_total: AtomicU64,
    connections_rejected: AtomicU64,
    auth_failures: AtomicU64,
    auth_bans: AtomicU64,
    protocol_errors: AtomicU64,
    control_requests: AtomicU64,
    control_errors: AtomicU64,
    control_rate_limited: AtomicU64,
    rooms_created: AtomicU64,
    rooms_closed_host: AtomicU64,
    rooms_idle_closed: AtomicU64,
    joins_succeeded: AtomicU64,
    members_left: AtomicU64,
    relay_requests: AtomicU64,
    relay_forwarded: AtomicU64,
    relay_rate_limited: AtomicU64,
    relay_invalid: AtomicU64,
    relay_timeouts: AtomicU64,
    relay_unavailable: AtomicU64,
    relay_self: AtomicU64,
    relay_not_in_room: AtomicU64,
    relay_inflight_limited: AtomicU64,
    relay_bytes_forwarded: AtomicU64,
}

struct AppState {
    cfg: Config,
    started: Instant,
    hub: Mutex<Hub>,
    stats: ServerStats,
    shutdown_tx: watch::Sender<bool>,
    /// Argon2id hash of a throwaway value. Verifying against it when a room does
    /// not exist keeps the timing of invalid-code joins close to that of
    /// wrong-password joins, so error timing does not reveal room existence.
    dummy_password_hash: String,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Conn {
    fn new(id: ConnId, ip: IpAddr, conn: Connection, cfg: &Config) -> Self {
        Self {
            id,
            ip,
            conn,
            nickname: Mutex::new(galaxy_proto::DEFAULT_NICKNAME.to_string()),
            control_bucket: Mutex::new(TokenBucket::new(
                cfg.control_rate_per_sec,
                cfg.control_burst as f64,
            )),
            control_lock: tokio::sync::Mutex::new(()),
            membership: Mutex::new(None),
        }
    }
}

fn new_member_slot(conn_id: ConnId, seat: u8, nickname: String, cfg: &Config) -> MemberSlot {
    MemberSlot {
        conn_id,
        seat,
        nickname,
        budget_msg: TokenBucket::new(cfg.relay_messages_per_sec, cfg.relay_message_burst as f64),
        budget_bytes: TokenBucket::new(cfg.relay_bytes_per_sec, cfg.relay_byte_burst as f64),
    }
}

/// Short, non-reversible room identifier safe for logs (never log full codes).
fn short_room(code: &str) -> String {
    let prefix: String = code.chars().take(2).collect();
    format!("{prefix}**")
}

fn format_host_port(host: &str, port: u16) -> String {
    let h = host.trim();
    if h.starts_with('[') && h.ends_with(']') {
        format!("{h}:{port}")
    } else if h.contains(':') {
        format!("[{h}]:{port}")
    } else {
        format!("{h}:{port}")
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    // Hash both sides first so neither length nor content leaks through timing.
    let da = Sha256::digest(a);
    let db = Sha256::digest(b);
    bool::from(da.as_slice().ct_eq(db.as_slice()))
}

async fn hash_password(password: String) -> std::result::Result<String, String> {
    tokio::task::spawn_blocking(move || -> std::result::Result<String, String> {
        let salt = SaltString::generate(&mut OsRng);
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("hashing task failed: {e}"))?
}

async fn verify_password(password: String, phc: String) -> bool {
    tokio::task::spawn_blocking(move || {
        let Ok(parsed) = PasswordHash::new(&phc) else {
            return false;
        };
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
    .await
    .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Room info / membership helpers (hub lock must be held)
// ---------------------------------------------------------------------------

fn build_room_info(room: &Room, rs: &RoomState, conn_id: ConnId) -> Option<RoomInfo> {
    let me = rs.seats.values().find(|s| s.conn_id == conn_id)?;
    let seat = me.seat;
    let my_ip = seat_ip(seat)?;
    let members = rs
        .seats
        .values()
        .map(|slot| MemberInfo {
            seat: slot.seat,
            nickname: slot.nickname.clone(),
            ip: seat_ip(slot.seat)
                .map(|ip| ip.to_string())
                .unwrap_or_default(),
            host: slot.seat == HOST_SEAT,
        })
        .collect();
    let my_seat_code = if seat == HOST_SEAT {
        String::new()
    } else {
        rs.codes.get(&seat).cloned().unwrap_or_default()
    };
    Some(RoomInfo {
        room_code: room.code.clone(),
        room_name: room.name.clone(),
        max_players: room.max_players,
        host_ip: host_virtual_ip().to_string(),
        my_ip: my_ip.to_string(),
        my_seat: seat,
        my_seat_code,
        seats_ready: rs.seats_ready,
        members,
    })
}

fn membership_of(conn: &Conn) -> Option<Membership> {
    lock(&conn.membership).clone()
}

fn dec_in_flight(map: &mut HashMap<ConnId, u32>, id: ConnId) {
    if let Some(v) = map.get_mut(&id) {
        *v = v.saturating_sub(1);
        if *v == 0 {
            map.remove(&id);
        }
    }
}

struct InFlightGuard {
    room: Arc<Room>,
    source: ConnId,
    target: ConnId,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut rs = lock(&self.room.state);
        dec_in_flight(&mut rs.in_flight, self.source);
        dec_in_flight(&mut rs.in_flight, self.target);
    }
}

/// Remove a room from the hub and clear every member's membership. Returns all
/// guest connections (the host connection is not closed by the caller here).
/// Must be called with the hub lock held.
fn remove_room_locked(hub: &mut Hub, room: &Arc<Room>) -> Vec<Arc<Conn>> {
    hub.rooms.remove(&room.code);
    let members: Vec<(u8, ConnId)> = {
        let mut rs = lock(&room.state);
        let members = rs
            .seats
            .iter()
            .map(|(seat, slot)| (*seat, slot.conn_id))
            .collect::<Vec<_>>();
        rs.in_flight.clear();
        members
    };
    hub.total_members = hub.total_members.saturating_sub(members.len());
    if let Some(count) = hub.rooms_per_ip.get_mut(&room.host_ip) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            hub.rooms_per_ip.remove(&room.host_ip);
        }
    }
    let mut guests = Vec::new();
    for (_seat, conn_id) in members {
        if let Some(conn) = hub.conns.get(&conn_id).cloned() {
            *lock(&conn.membership) = None;
            if conn_id != room.host_conn_id {
                guests.push(conn);
            }
        }
    }
    guests
}

fn close_guests(guests: Vec<Arc<Conn>>, code: u32, reason: &[u8]) {
    for guest in guests {
        guest.conn.close(VarInt::from_u32(code), reason);
    }
}

// ---------------------------------------------------------------------------
// Frame I/O helpers
// ---------------------------------------------------------------------------

struct RawHeader {
    kind: u8,
    body_len: usize,
}

/// Read the length prefix and kind byte. The caller must bound `body_len`
/// before reading the body; a hostile length is never used for allocation here.
async fn read_header(recv: &mut RecvStream) -> std::result::Result<RawHeader, String> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .map_err(|e| format!("frame length: {e}"))?;
    let total = u32::from_le_bytes(len_buf) as usize;
    if total == 0 {
        return Err("invalid zero frame length".to_string());
    }
    let mut kind_buf = [0u8; 1];
    recv.read_exact(&mut kind_buf)
        .await
        .map_err(|e| format!("frame kind: {e}"))?;
    Ok(RawHeader {
        kind: kind_buf[0],
        body_len: total - 1,
    })
}

async fn read_body(recv: &mut RecvStream, len: usize) -> std::result::Result<Vec<u8>, String> {
    let mut body = vec![0u8; len];
    if len > 0 {
        recv.read_exact(&mut body)
            .await
            .map_err(|e| format!("frame body: {e}"))?;
    }
    Ok(body)
}

async fn send_control_error(send: &mut SendStream, code: ErrorCode, message: &str) {
    let msg = ServerMsg::error(code, message);
    if let Ok(frame) = encode_control_response(&msg) {
        if send.write_all(&frame).await.is_ok() {
            let _ = send.finish();
        }
    }
}

async fn send_relay_status(send: &mut SendStream, status: u8, message: &str) {
    if let Ok(frame) = encode_relay_response(status, 0, message.as_bytes()) {
        if send.write_all(&frame).await.is_ok() {
            let _ = send.finish();
        }
    }
}

// ---------------------------------------------------------------------------
// Connection admission and lifecycle
// ---------------------------------------------------------------------------

enum Admit {
    Ok(ConnId),
    RateLimited,
    AtCapacity,
}

fn admit_connection(hub: &mut Hub, cfg: &Config, ip: IpAddr, now: Instant) -> Admit {
    let bucket = hub.conn_rate.entry(ip).or_insert_with(|| {
        TokenBucket::new(cfg.connection_rate_per_sec, cfg.connection_burst as f64)
    });
    // The connection-rate limiter applies to new connection attempts, even if
    // they would otherwise be refused for capacity.
    let rate_ok = bucket.try_consume_at(1.0, now);
    if !rate_ok {
        return Admit::RateLimited;
    }
    if hub.total_conns >= cfg.max_connections {
        return Admit::AtCapacity;
    }
    if hub.conns_per_ip.get(&ip).copied().unwrap_or(0) >= cfg.max_connections_per_ip {
        return Admit::AtCapacity;
    }
    let id = hub.next_conn_id;
    hub.next_conn_id = hub.next_conn_id.wrapping_add(1).max(1);
    hub.total_conns += 1;
    *hub.conns_per_ip.entry(ip).or_insert(0) += 1;
    Admit::Ok(id)
}

fn release_unestablished(state: &AppState, ip: IpAddr) {
    let mut hub = lock(&state.hub);
    hub.total_conns = hub.total_conns.saturating_sub(1);
    if let Some(c) = hub.conns_per_ip.get_mut(&ip) {
        *c = c.saturating_sub(1);
        if *c == 0 {
            hub.conns_per_ip.remove(&ip);
        }
    }
}

async fn accept_loop(
    state: Arc<AppState>,
    endpoint: Endpoint,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                let _ = changed;
                break;
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break; };
                let remote = incoming.remote_address();
                let ip = remote.ip().to_canonical();
                let now = Instant::now();
                let admission = {
                    let mut hub = lock(&state.hub);
                    admit_connection(&mut hub, &state.cfg, ip, now)
                };
                match admission {
                    Admit::Ok(conn_id) => {
                        let state2 = state.clone();
                        tokio::spawn(async move {
                            let connecting = match incoming.accept() {
                                Ok(c) => c,
                                Err(e) => {
                                    debug!(peer = %ip, error = %e, "connection accept failed");
                                    release_unestablished(&state2, ip);
                                    return;
                                }
                            };
                            let conn = match tokio::time::timeout(state2.cfg.handshake_timeout(), connecting).await {
                                Ok(Ok(c)) => c,
                                Ok(Err(e)) => {
                                    debug!(peer = %ip, error = %e, "QUIC handshake failed");
                                    release_unestablished(&state2, ip);
                                    return;
                                }
                                Err(_) => {
                                    debug!(peer = %ip, "QUIC handshake timed out");
                                    release_unestablished(&state2, ip);
                                    return;
                                }
                            };
                            let conn_obj = Arc::new(Conn::new(conn_id, ip, conn.clone(), &state2.cfg));
                            {
                                let mut hub = lock(&state2.hub);
                                hub.conns.insert(conn_id, conn_obj.clone());
                            }
                            state2.stats.connections_total.fetch_add(1, Ordering::Relaxed);
                            debug!(conn = conn_id, peer = %ip, "connection established");
                            handle_connection(state2.clone(), conn_obj, conn).await;
                            debug!(conn = conn_id, peer = %ip, "connection closed");
                        });
                    }
                    Admit::RateLimited => {
                        state.stats.connections_rejected.fetch_add(1, Ordering::Relaxed);
                        debug!(peer = %ip, "connection refused: per-IP connection rate limit");
                        incoming.refuse();
                    }
                    Admit::AtCapacity => {
                        state.stats.connections_rejected.fetch_add(1, Ordering::Relaxed);
                        debug!(peer = %ip, "connection refused: connection capacity limit");
                        incoming.refuse();
                    }
                }
            }
        }
    }
}

async fn handle_connection(state: Arc<AppState>, conn_obj: Arc<Conn>, conn: Connection) {
    let mut shutdown = state.shutdown_tx.subscribe();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            accepted = conn.accept_bi() => {
                match accepted {
                    Ok((send, recv)) => {
                        let state = state.clone();
                        let conn_obj = conn_obj.clone();
                        tokio::spawn(handle_stream(state, conn_obj, send, recv));
                    }
                    Err(_) => break,
                }
            }
        }
    }
    cleanup_connection(&state, &conn_obj);
}

/// Remove a connection that has closed: members leave, the host closing a room
/// closes all guest connections, and connection counters are released.
fn cleanup_connection(state: &Arc<AppState>, conn: &Arc<Conn>) {
    let now = Instant::now();
    let mut guests = Vec::new();
    let mut closed_room: Option<String> = None;
    {
        let mut hub = lock(&state.hub);
        let membership = lock(&conn.membership).take();
        if let Some(m) = membership {
            if let Some(room) = hub.rooms.get(&m.room_code).cloned() {
                if room.host_conn_id == conn.id {
                    guests = remove_room_locked(&mut hub, &room);
                    state
                        .stats
                        .rooms_closed_host
                        .fetch_add(1, Ordering::Relaxed);
                    closed_room = Some(room.code.clone());
                } else {
                    let mut rs = lock(&room.state);
                    let seat = rs
                        .seats
                        .iter()
                        .find(|(_, slot)| slot.conn_id == conn.id)
                        .map(|(seat, _)| *seat);
                    if let Some(seat) = seat {
                        rs.seats.remove(&seat);
                        hub.total_members = hub.total_members.saturating_sub(1);
                        state.stats.members_left.fetch_add(1, Ordering::Relaxed);
                    }
                    rs.in_flight.remove(&conn.id);
                    rs.last_activity = now;
                }
            }
        }
        if hub.conns.remove(&conn.id).is_some() {
            hub.total_conns = hub.total_conns.saturating_sub(1);
            if let Some(c) = hub.conns_per_ip.get_mut(&conn.ip) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    hub.conns_per_ip.remove(&conn.ip);
                }
            }
        }
    }
    if let Some(code) = closed_room {
        info!(conn = conn.id, peer = %conn.ip, room = %short_room(&code), "host disconnected; room closed and guests disconnected");
    }
    close_guests(guests, CLOSE_ROOM_CLOSED, b"room closed");
}

// ---------------------------------------------------------------------------
// Stream dispatch
// ---------------------------------------------------------------------------

async fn handle_stream(
    state: Arc<AppState>,
    conn: Arc<Conn>,
    mut send: SendStream,
    mut recv: RecvStream,
) {
    let header = match tokio::time::timeout(REQUEST_READ_TIMEOUT, read_header(&mut recv)).await {
        Ok(Ok(h)) => h,
        _ => {
            let _ = recv.stop(VarInt::from_u32(0));
            return;
        }
    };

    match header.kind {
        KIND_CONTROL_REQUEST => {
            if header.body_len > MAX_CONTROL_REQUEST_BODY {
                state.stats.control_errors.fetch_add(1, Ordering::Relaxed);
                send_control_error(
                    &mut send,
                    ErrorCode::PayloadTooLarge,
                    "control request exceeds 16 KiB",
                )
                .await;
                let _ = recv.stop(VarInt::from_u32(0));
                return;
            }
            let body = match tokio::time::timeout(
                REQUEST_READ_TIMEOUT,
                read_body(&mut recv, header.body_len),
            )
            .await
            {
                Ok(Ok(b)) => b,
                _ => {
                    let _ = recv.stop(VarInt::from_u32(0));
                    return;
                }
            };
            let msg = match decode_control_request_body(&body) {
                Ok(m) => m,
                Err(_) => {
                    state.stats.control_errors.fetch_add(1, Ordering::Relaxed);
                    send_control_error(
                        &mut send,
                        ErrorCode::BadRequest,
                        "malformed control message",
                    )
                    .await;
                    return;
                }
            };
            handle_control(state, conn, send, msg).await;
        }
        KIND_RELAY_REQUEST => {
            if header.body_len > MAX_RELAY_REQUEST_BODY {
                state.stats.relay_invalid.fetch_add(1, Ordering::Relaxed);
                send_relay_status(&mut send, RELAY_STATUS_ERROR, "payload too large").await;
                let _ = recv.stop(VarInt::from_u32(0));
                return;
            }
            let body = match tokio::time::timeout(
                REQUEST_READ_TIMEOUT,
                read_body(&mut recv, header.body_len),
            )
            .await
            {
                Ok(Ok(b)) => b,
                _ => {
                    let _ = recv.stop(VarInt::from_u32(0));
                    return;
                }
            };
            let req = match decode_relay_request_body(&body) {
                Ok(r) => r,
                Err(ProtoError::PayloadTooLarge(_, _)) => {
                    state.stats.relay_invalid.fetch_add(1, Ordering::Relaxed);
                    send_relay_status(&mut send, RELAY_STATUS_ERROR, "payload too large").await;
                    return;
                }
                Err(_) => {
                    state.stats.relay_invalid.fetch_add(1, Ordering::Relaxed);
                    send_relay_status(&mut send, RELAY_STATUS_ERROR, "malformed relay request")
                        .await;
                    return;
                }
            };
            handle_relay(state, conn, send, req).await;
        }
        _ => {
            // Unknown frame kind: drop the stream without allocating its body.
            let _ = recv.stop(VarInt::from_u32(0));
        }
    }
}

async fn handle_control(
    state: Arc<AppState>,
    conn: Arc<Conn>,
    mut send: SendStream,
    msg: ClientMsg,
) {
    let msg_name = msg.kind_name();
    state.stats.control_requests.fetch_add(1, Ordering::Relaxed);
    let response = process_control(&state, &conn, msg).await;
    if let ServerMsg::Error { code, .. } = &response {
        state.stats.control_errors.fetch_add(1, Ordering::Relaxed);
        debug!(conn = conn.id, peer = %conn.ip, request = msg_name, error = %code, "control request rejected");
    }
    match encode_control_response(&response) {
        Ok(frame) => {
            if send.write_all(&frame).await.is_ok() {
                let _ = send.finish();
            }
        }
        Err(e) => {
            error!(conn = conn.id, error = %e, "failed to encode control response");
            let _ = send.reset(VarInt::from_u32(0));
        }
    }
}

async fn process_control(state: &Arc<AppState>, conn: &Arc<Conn>, msg: ClientMsg) -> ServerMsg {
    let now = Instant::now();
    {
        let mut bucket = lock(&conn.control_bucket);
        if !bucket.try_consume_at(1.0, now) {
            state
                .stats
                .control_rate_limited
                .fetch_add(1, Ordering::Relaxed);
            return ServerMsg::error(
                ErrorCode::RateLimited,
                "too many control requests; slow down",
            );
        }
    }
    let (protocol, build) = msg.version();
    if protocol != PROTOCOL_VERSION || build != GAME_BUILD {
        state.stats.protocol_errors.fetch_add(1, Ordering::Relaxed);
        return ServerMsg::error(
            ErrorCode::ProtocolMismatch,
            format!("server requires protocol {PROTOCOL_VERSION} and build {GAME_BUILD}"),
        );
    }
    // Serialise control requests per connection (hold across password awaits).
    let _serial = conn.control_lock.lock().await;
    match msg {
        ClientMsg::Hello { nickname, .. } => handle_hello(state, conn, &nickname),
        ClientMsg::CreateRoom {
            name,
            password,
            max_players,
            access_key,
            ..
        } => handle_create(state, conn, name, password, max_players, access_key).await,
        ClientMsg::JoinRoom { code, password, .. } => {
            handle_join(state, conn, code, password).await
        }
        ClientMsg::ListRooms { .. } => handle_list(state),
        ClientMsg::PublishSeats { seats, .. } => handle_publish(state, conn, seats),
        ClientMsg::RoomStatus { .. } => handle_status(state, conn),
        ClientMsg::LeaveRoom { .. } => handle_leave(state, conn),
        ClientMsg::Ping { nonce, .. } => ServerMsg::Pong { nonce },
    }
}

// ---------------------------------------------------------------------------
// Authentication helpers
// ---------------------------------------------------------------------------

fn banned_message() -> ServerMsg {
    ServerMsg::error(
        ErrorCode::Banned,
        "too many failed attempts; try again later",
    )
}

fn check_banned(state: &AppState, ip: IpAddr, now: Instant) -> Option<ServerMsg> {
    let banned = {
        let mut hub = lock(&state.hub);
        hub.auth.is_banned(&ip, now)
    };
    if banned {
        Some(banned_message())
    } else {
        None
    }
}

/// Record an authentication failure. Returns true if the IP is now banned.
fn record_auth_failure(state: &AppState, ip: IpAddr, now: Instant) -> bool {
    state.stats.auth_failures.fetch_add(1, Ordering::Relaxed);
    let banned_now = {
        let mut hub = lock(&state.hub);
        hub.auth.record_failure(ip, now)
    };
    if banned_now {
        state.stats.auth_bans.fetch_add(1, Ordering::Relaxed);
    }
    banned_now
}

fn invalid_credentials(state: &AppState, ip: IpAddr, now: Instant) -> ServerMsg {
    if record_auth_failure(state, ip, now) {
        banned_message()
    } else {
        ServerMsg::error(
            ErrorCode::InvalidCredentials,
            "invalid room code or password",
        )
    }
}

fn create_capacity_error(hub: &Hub, cfg: &Config, ip: IpAddr) -> Option<ServerMsg> {
    if hub.rooms.len() >= cfg.max_rooms {
        return Some(ServerMsg::error(
            ErrorCode::Busy,
            "server room limit reached",
        ));
    }
    if hub.rooms_per_ip.get(&ip).copied().unwrap_or(0) >= cfg.max_rooms_per_ip {
        return Some(ServerMsg::error(
            ErrorCode::RateLimited,
            "too many rooms hosted from this address",
        ));
    }
    if hub.total_members >= cfg.max_total_members {
        return Some(ServerMsg::error(
            ErrorCode::Busy,
            "server member limit reached",
        ));
    }
    None
}

// ---------------------------------------------------------------------------
// Control-plane handlers
// ---------------------------------------------------------------------------

fn handle_hello(state: &AppState, conn: &Conn, nickname: &str) -> ServerMsg {
    let cleaned = sanitize_nickname(nickname);
    *lock(&conn.nickname) = cleaned;
    ServerMsg::Hello {
        server_name: state.cfg.server_name.clone(),
        protocol: PROTOCOL_VERSION,
        build: GAME_BUILD,
        motd: state.cfg.motd.clone(),
        max_members_per_room: state.cfg.max_members_per_room,
        create_key_required: !state.cfg.create_key.is_empty(),
    }
}

async fn handle_create(
    state: &Arc<AppState>,
    conn: &Arc<Conn>,
    name: String,
    password: String,
    max_players: u8,
    access_key: String,
) -> ServerMsg {
    let cfg = &state.cfg;
    let ip = conn.ip;
    let now = Instant::now();

    if let Some(m) = check_banned(state, ip, now) {
        return m;
    }
    {
        let hub = lock(&state.hub);
        if membership_of(conn).is_some() {
            return ServerMsg::error(ErrorCode::AlreadyInRoom, "connection is already in a room");
        }
        if let Some(err) = create_capacity_error(&hub, cfg, ip) {
            return err;
        }
    }
    let Some(name) = sanitize_room_name(&name) else {
        return ServerMsg::error(
            ErrorCode::BadRequest,
            "room name must be 1..=32 characters after removing control characters",
        );
    };
    if !valid_max_players(max_players, cfg.max_members_per_room) {
        return ServerMsg::error(
            ErrorCode::BadRequest,
            format!(
                "max_players must be between 2 and {}",
                max_allowed_players(cfg.max_members_per_room)
            ),
        );
    }
    if !valid_password(&password) {
        return ServerMsg::error(
            ErrorCode::BadRequest,
            "password must be at most 64 characters",
        );
    }
    if !cfg.create_key.is_empty()
        && !constant_time_eq(cfg.create_key.as_bytes(), access_key.as_bytes())
    {
        let banned = record_auth_failure(state, ip, now);
        debug!(conn = conn.id, peer = %ip, "create room rejected: invalid access key");
        return if banned {
            banned_message()
        } else {
            ServerMsg::error(ErrorCode::Unauthorized, "invalid access key")
        };
    }

    let has_password = !password.is_empty();
    let password_hash = if has_password {
        match hash_password(password).await {
            Ok(h) => h,
            Err(e) => {
                error!(conn = conn.id, error = %e, "room password hashing failed");
                return ServerMsg::error(ErrorCode::Internal, "could not hash room password");
            }
        }
    } else {
        String::new()
    };
    let nickname = lock(&conn.nickname).clone();

    let mut hub = lock(&state.hub);
    if hub.auth.is_banned(&ip, Instant::now()) {
        return banned_message();
    }
    if membership_of(conn).is_some() {
        return ServerMsg::error(ErrorCode::AlreadyInRoom, "connection is already in a room");
    }
    if let Some(err) = create_capacity_error(&hub, cfg, ip) {
        return err;
    }
    let Some(code) = (0..64)
        .map(|_| generate_room_code())
        .find(|c| !hub.rooms.contains_key(c))
    else {
        error!(conn = conn.id, "could not allocate a unique room code");
        return ServerMsg::error(ErrorCode::Internal, "could not allocate a unique room code");
    };
    let room = Arc::new(Room {
        code: code.clone(),
        name: name.clone(),
        password_hash,
        max_players,
        host_conn_id: conn.id,
        host_ip: ip,
        state: Mutex::new(RoomState {
            seats: BTreeMap::new(),
            codes: BTreeMap::new(),
            used_seats: BTreeSet::new(),
            seats_ready: false,
            last_activity: now,
            in_flight: HashMap::new(),
        }),
    });
    let info = {
        let mut rs = lock(&room.state);
        rs.seats.insert(
            HOST_SEAT,
            new_member_slot(conn.id, HOST_SEAT, nickname, cfg),
        );
        build_room_info(&room, &rs, conn.id).expect("host is a member")
    };
    hub.rooms.insert(code.clone(), room);
    *hub.rooms_per_ip.entry(ip).or_insert(0) += 1;
    hub.total_members += 1;
    *lock(&conn.membership) = Some(Membership {
        room_code: code.clone(),
    });
    hub.auth.record_success(&ip);
    state.stats.rooms_created.fetch_add(1, Ordering::Relaxed);
    drop(hub);
    info!(
        conn = conn.id,
        peer = %ip,
        room = %short_room(&code),
        max_players,
        has_password,
        "room created"
    );
    ServerMsg::Room(info)
}

async fn handle_join(
    state: &Arc<AppState>,
    conn: &Arc<Conn>,
    code: String,
    password: String,
) -> ServerMsg {
    let cfg = &state.cfg;
    let ip = conn.ip;
    let now = Instant::now();

    if let Some(m) = check_banned(state, ip, now) {
        return m;
    }
    {
        let hub = lock(&state.hub);
        if membership_of(conn).is_some() {
            return ServerMsg::error(ErrorCode::AlreadyInRoom, "connection is already in a room");
        }
        let _ = &hub;
    }
    let code = normalize_room_code(&code);
    if !is_valid_room_code(&code) {
        // Burn comparable Argon2 work before the generic failure.
        let _ = verify_password(password, state.dummy_password_hash.clone()).await;
        return invalid_credentials(state, ip, now);
    }
    let room = {
        let hub = lock(&state.hub);
        hub.rooms.get(&code).cloned()
    };
    let Some(room) = room else {
        let _ = verify_password(password, state.dummy_password_hash.clone()).await;
        return invalid_credentials(state, ip, now);
    };
    // Verify a room password outside the hub lock (Argon2id is deliberately slow).
    if !room.password_hash.is_empty() {
        let ok = verify_password(password, room.password_hash.clone()).await;
        if !ok {
            debug!(conn = conn.id, peer = %ip, room = %short_room(&code), "join rejected: bad credentials");
            return invalid_credentials(state, ip, now);
        }
    }

    let mut hub = lock(&state.hub);
    if hub.auth.is_banned(&ip, Instant::now()) {
        return banned_message();
    }
    if membership_of(conn).is_some() {
        return ServerMsg::error(ErrorCode::AlreadyInRoom, "connection is already in a room");
    }
    let Some(room_now) = hub.rooms.get(&code).cloned() else {
        return ServerMsg::error(ErrorCode::RoomClosed, "room is no longer available");
    };
    // Only join the room instance whose password was just verified.
    if !Arc::ptr_eq(&room, &room_now) {
        return ServerMsg::error(ErrorCode::RoomClosed, "room is no longer available");
    }
    if hub.total_members >= cfg.max_total_members {
        hub.auth.record_success(&ip);
        return ServerMsg::error(ErrorCode::Busy, "server member limit reached");
    }
    let nickname = lock(&conn.nickname).clone();
    let (info, seat) = {
        let mut rs = lock(&room_now.state);
        if !rs.seats_ready {
            return ServerMsg::error(
                ErrorCode::SeatsNotReady,
                "room host has not published seat codes yet",
            );
        }
        let free_seat = (FIRST_GUEST_SEAT..=room_now.max_players)
            .find(|seat| rs.codes.contains_key(seat) && !rs.used_seats.contains(seat));
        let Some(seat) = free_seat else {
            return ServerMsg::error(ErrorCode::Full, "room is full");
        };
        rs.used_seats.insert(seat);
        rs.seats
            .insert(seat, new_member_slot(conn.id, seat, nickname, cfg));
        rs.last_activity = Instant::now();
        let Some(info) = build_room_info(&room_now, &rs, conn.id) else {
            return ServerMsg::error(ErrorCode::Internal, "could not build room state");
        };
        (info, seat)
    };
    hub.total_members += 1;
    *lock(&conn.membership) = Some(Membership {
        room_code: code.clone(),
    });
    hub.auth.record_success(&ip);
    state.stats.joins_succeeded.fetch_add(1, Ordering::Relaxed);
    drop(hub);
    info!(conn = conn.id, peer = %ip, room = %short_room(&code), seat, "member joined");
    ServerMsg::Room(info)
}

fn handle_list(state: &AppState) -> ServerMsg {
    let hub = lock(&state.hub);
    let mut rooms: Vec<RoomListing> = hub
        .rooms
        .values()
        .map(|room| {
            let rs = lock(&room.state);
            RoomListing {
                room_code: room.code.clone(),
                name: room.name.clone(),
                host: rs
                    .seats
                    .get(&HOST_SEAT)
                    .map(|slot| slot.nickname.clone())
                    .unwrap_or_else(|| galaxy_proto::DEFAULT_NICKNAME.to_string()),
                players: rs.seats.len().min(u8::MAX as usize) as u8,
                max_players: room.max_players,
                has_password: !room.password_hash.is_empty(),
                seats_ready: rs.seats_ready,
            }
        })
        .collect();
    rooms.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| {
                a.host
                    .to_ascii_lowercase()
                    .cmp(&b.host.to_ascii_lowercase())
            })
    });
    ServerMsg::RoomList { rooms }
}

fn handle_publish(state: &AppState, conn: &Conn, seats: Vec<SeatCode>) -> ServerMsg {
    let hub = lock(&state.hub);
    let Some(membership) = membership_of(conn) else {
        return ServerMsg::error(ErrorCode::NotInRoom, "not in a room");
    };
    let Some(room) = hub.rooms.get(&membership.room_code).cloned() else {
        *lock(&conn.membership) = None;
        return ServerMsg::error(ErrorCode::NotInRoom, "not in a room");
    };
    if room.host_conn_id != conn.id {
        return ServerMsg::error(
            ErrorCode::NotHost,
            "only the room host can publish seat codes",
        );
    }
    if let Err(e) = validate_published_seats(&seats, room.max_players) {
        return ServerMsg::error(ErrorCode::SeatsInvalid, e);
    }
    let mut rs = lock(&room.state);
    if !rs.used_seats.is_empty() {
        return ServerMsg::error(
            ErrorCode::BadRequest,
            "seat codes cannot be changed after a guest has joined",
        );
    }
    rs.codes.clear();
    for sc in seats.iter() {
        rs.codes.insert(sc.seat, sc.code.clone());
    }
    rs.seats_ready = true;
    rs.last_activity = Instant::now();
    let Some(info) = build_room_info(&room, &rs, conn.id) else {
        return ServerMsg::error(ErrorCode::NotInRoom, "not in a room");
    };
    let code = room.code.clone();
    let count = seats.len();
    drop(rs);
    drop(hub);
    info!(conn = conn.id, room = %short_room(&code), seats = count, "seat codes published");
    ServerMsg::Room(info)
}

fn handle_status(state: &AppState, conn: &Conn) -> ServerMsg {
    let hub = lock(&state.hub);
    let Some(membership) = membership_of(conn) else {
        return ServerMsg::error(ErrorCode::NotInRoom, "not in a room");
    };
    let Some(room) = hub.rooms.get(&membership.room_code).cloned() else {
        *lock(&conn.membership) = None;
        return ServerMsg::error(ErrorCode::NotInRoom, "not in a room");
    };
    let mut rs = lock(&room.state);
    if !rs.seats.values().any(|slot| slot.conn_id == conn.id) {
        return ServerMsg::error(ErrorCode::NotInRoom, "not in a room");
    }
    rs.last_activity = Instant::now();
    match build_room_info(&room, &rs, conn.id) {
        Some(info) => ServerMsg::Room(info),
        None => ServerMsg::error(ErrorCode::NotInRoom, "not in a room"),
    }
}

fn handle_leave(state: &Arc<AppState>, conn: &Arc<Conn>) -> ServerMsg {
    let now = Instant::now();
    let mut guests = Vec::new();
    let mut closed_room: Option<String> = None;
    {
        let mut hub = lock(&state.hub);
        let membership = lock(&conn.membership).take();
        let Some(m) = membership else {
            return ServerMsg::error(ErrorCode::NotInRoom, "not in a room");
        };
        let Some(room) = hub.rooms.get(&m.room_code).cloned() else {
            return ServerMsg::Left;
        };
        if room.host_conn_id == conn.id {
            guests = remove_room_locked(&mut hub, &room);
            state
                .stats
                .rooms_closed_host
                .fetch_add(1, Ordering::Relaxed);
            closed_room = Some(room.code.clone());
        } else {
            let mut rs = lock(&room.state);
            let seat = rs
                .seats
                .iter()
                .find(|(_, slot)| slot.conn_id == conn.id)
                .map(|(seat, _)| *seat);
            if let Some(seat) = seat {
                rs.seats.remove(&seat);
                hub.total_members = hub.total_members.saturating_sub(1);
                state.stats.members_left.fetch_add(1, Ordering::Relaxed);
            }
            // The seat stays in used_seats and is never reassigned.
            rs.in_flight.remove(&conn.id);
            rs.last_activity = now;
        }
    }
    if let Some(code) = closed_room {
        info!(conn = conn.id, peer = %conn.ip, room = %short_room(&code), "host left; room closed and guests disconnected");
    }
    close_guests(guests, CLOSE_ROOM_CLOSED, b"room closed");
    ServerMsg::Left
}

// ---------------------------------------------------------------------------
// Relay data plane
// ---------------------------------------------------------------------------

fn prepare_relay(
    state: &AppState,
    conn: &Conn,
    payload_len: usize,
    dest_seat: u8,
    now: Instant,
) -> std::result::Result<(Arc<Room>, Arc<Conn>, u8), (u8, &'static str)> {
    let cfg = &state.cfg;
    let hub = lock(&state.hub);
    let Some(source_conn) = hub.conns.get(&conn.id).cloned() else {
        state
            .stats
            .relay_not_in_room
            .fetch_add(1, Ordering::Relaxed);
        return Err((RELAY_STATUS_ERROR, "not in a room"));
    };
    let Some(membership) = membership_of(&source_conn) else {
        state
            .stats
            .relay_not_in_room
            .fetch_add(1, Ordering::Relaxed);
        return Err((RELAY_STATUS_ERROR, "not in a room"));
    };
    let Some(room) = hub.rooms.get(&membership.room_code).cloned() else {
        state
            .stats
            .relay_not_in_room
            .fetch_add(1, Ordering::Relaxed);
        return Err((RELAY_STATUS_ERROR, "not in a room"));
    };
    let mut rs = lock(&room.state);
    let Some(source_seat) = rs
        .seats
        .values()
        .find(|slot| slot.conn_id == conn.id)
        .map(|slot| slot.seat)
    else {
        state
            .stats
            .relay_not_in_room
            .fetch_add(1, Ordering::Relaxed);
        return Err((RELAY_STATUS_ERROR, "not in a room"));
    };
    if source_seat == dest_seat {
        state.stats.relay_self.fetch_add(1, Ordering::Relaxed);
        return Err((RELAY_STATUS_ERROR, "cannot relay to self"));
    }
    let Some(target_conn_id) = rs.seats.get(&dest_seat).map(|slot| slot.conn_id) else {
        state
            .stats
            .relay_unavailable
            .fetch_add(1, Ordering::Relaxed);
        return Err((RELAY_STATUS_UNAVAILABLE, "target unavailable"));
    };
    let Some(target_conn) = hub.conns.get(&target_conn_id).cloned() else {
        state
            .stats
            .relay_unavailable
            .fetch_add(1, Ordering::Relaxed);
        return Err((RELAY_STATUS_UNAVAILABLE, "target unavailable"));
    };

    // Atomically charge the source's message + byte token buckets.
    let (msg_ok, byte_ok) = {
        let Some(slot) = rs.seats.get_mut(&source_seat) else {
            state
                .stats
                .relay_not_in_room
                .fetch_add(1, Ordering::Relaxed);
            return Err((RELAY_STATUS_ERROR, "not in a room"));
        };
        let mut msg_bucket = slot.budget_msg;
        let mut byte_bucket = slot.budget_bytes;
        let m = msg_bucket.try_consume_at(1.0, now);
        let b = if m {
            byte_bucket.try_consume_at(payload_len as f64, now)
        } else {
            false
        };
        if m && b {
            slot.budget_msg = msg_bucket;
            slot.budget_bytes = byte_bucket;
        }
        (m, b)
    };
    if !(msg_ok && byte_ok) {
        state
            .stats
            .relay_rate_limited
            .fetch_add(1, Ordering::Relaxed);
        return Err((RELAY_STATUS_ERROR, "relay rate limit exceeded"));
    }

    let src_inflight = rs.in_flight.get(&conn.id).copied().unwrap_or(0);
    let tgt_inflight = rs.in_flight.get(&target_conn_id).copied().unwrap_or(0);
    if src_inflight >= cfg.relay_max_in_flight_per_member
        || tgt_inflight >= cfg.relay_max_in_flight_per_target
    {
        state
            .stats
            .relay_inflight_limited
            .fetch_add(1, Ordering::Relaxed);
        return Err((RELAY_STATUS_ERROR, "relay concurrency limit exceeded"));
    }
    *rs.in_flight.entry(conn.id).or_insert(0) += 1;
    *rs.in_flight.entry(target_conn_id).or_insert(0) += 1;
    rs.last_activity = now;
    Ok((room.clone(), target_conn, source_seat))
}

/// Charge the responding target's relay budgets for a response.
/// Must not be called with the hub lock held.
fn charge_relay_response(
    state: &AppState,
    room: &Arc<Room>,
    target_id: ConnId,
    bytes: usize,
    now: Instant,
) -> std::result::Result<(), &'static str> {
    let hub = lock(&state.hub);
    if !hub.rooms.contains_key(&room.code) || !hub.conns.contains_key(&target_id) {
        return Err("target unavailable");
    }
    let mut rs = lock(&room.state);
    let Some(target_seat) = rs
        .seats
        .values()
        .find(|slot| slot.conn_id == target_id)
        .map(|slot| slot.seat)
    else {
        return Err("target unavailable");
    };
    let Some(slot) = rs.seats.get_mut(&target_seat) else {
        return Err("target unavailable");
    };
    let mut msg_bucket = slot.budget_msg;
    let mut byte_bucket = slot.budget_bytes;
    let m = msg_bucket.try_consume_at(1.0, now);
    let b = if m {
        byte_bucket.try_consume_at(bytes as f64, now)
    } else {
        false
    };
    if m && b {
        slot.budget_msg = msg_bucket;
        slot.budget_bytes = byte_bucket;
        rs.last_activity = now;
        Ok(())
    } else {
        Err("relay response rate limit exceeded")
    }
}

async fn handle_relay(
    state: Arc<AppState>,
    conn: Arc<Conn>,
    mut send: SendStream,
    req: RelayRequest,
) {
    state.stats.relay_requests.fetch_add(1, Ordering::Relaxed);
    let now = Instant::now();
    let Some(dest_seat) = seat_from_ip(req.dest_ip) else {
        state.stats.relay_invalid.fetch_add(1, Ordering::Relaxed);
        send_relay_status(&mut send, RELAY_STATUS_ERROR, "invalid destination address").await;
        return;
    };
    if req.dest_port == 0 {
        state.stats.relay_invalid.fetch_add(1, Ordering::Relaxed);
        send_relay_status(&mut send, RELAY_STATUS_ERROR, "invalid destination port").await;
        return;
    }
    let (room, target, source_seat) =
        match prepare_relay(&state, &conn, req.payload.len(), dest_seat, now) {
            Ok(v) => v,
            Err((status, msg)) => {
                send_relay_status(&mut send, status, msg).await;
                return;
            }
        };
    let target_id = target.id;
    let _guard = InFlightGuard {
        room: room.clone(),
        source: conn.id,
        target: target_id,
    };
    let Some(source_ip) = seat_ip(source_seat) else {
        send_relay_status(&mut send, RELAY_STATUS_ERROR, "invalid source seat").await;
        return;
    };
    let inbound = match encode_relay_inbound(source_ip, req.dest_port, req.flags, &req.payload) {
        Ok(frame) => frame,
        Err(_) => {
            send_relay_status(&mut send, RELAY_STATUS_ERROR, "payload too large").await;
            return;
        }
    };

    let timeout = state.cfg.relay_timeout();
    let outcome: std::result::Result<RelayResponse, (u8, String)> =
        match tokio::time::timeout(timeout, async {
            let (mut tsend, mut trecv) = target
                .conn
                .open_bi()
                .await
                .map_err(|_| (RELAY_STATUS_UNAVAILABLE, "target unavailable".to_string()))?;
            tsend
                .write_all(&inbound)
                .await
                .map_err(|_| (RELAY_STATUS_UNAVAILABLE, "target unavailable".to_string()))?;
            tsend
                .finish()
                .map_err(|_| (RELAY_STATUS_UNAVAILABLE, "target unavailable".to_string()))?;
            let header = read_header(&mut trecv).await.map_err(|_| {
                (
                    RELAY_STATUS_UNAVAILABLE,
                    "target closed the relay stream".to_string(),
                )
            })?;
            if header.kind != KIND_RELAY_RESPONSE || header.body_len > MAX_RELAY_RESPONSE_BODY {
                return Err((
                    RELAY_STATUS_UNAVAILABLE,
                    "target sent an invalid relay response".to_string(),
                ));
            }
            let body = read_body(&mut trecv, header.body_len).await.map_err(|_| {
                (
                    RELAY_STATUS_UNAVAILABLE,
                    "target closed the relay stream".to_string(),
                )
            })?;
            let resp = decode_relay_response_body(&body).map_err(|_| {
                (
                    RELAY_STATUS_UNAVAILABLE,
                    "target sent an invalid relay response".to_string(),
                )
            })?;
            Ok(resp)
        })
        .await
        {
            Ok(inner) => inner,
            Err(_) => {
                state.stats.relay_timeouts.fetch_add(1, Ordering::Relaxed);
                Err((
                    RELAY_STATUS_UNAVAILABLE,
                    "relay target timed out".to_string(),
                ))
            }
        };

    let resp = match outcome {
        Ok(resp) => resp,
        Err((status, message)) => {
            if status == RELAY_STATUS_UNAVAILABLE {
                state
                    .stats
                    .relay_unavailable
                    .fetch_add(1, Ordering::Relaxed);
            }
            send_relay_status(&mut send, status, &message).await;
            return;
        }
    };

    // Target's response also consumes its own budget.
    if let Err(message) =
        charge_relay_response(&state, &room, target_id, resp.payload.len(), Instant::now())
    {
        if message == "target unavailable" {
            state
                .stats
                .relay_unavailable
                .fetch_add(1, Ordering::Relaxed);
            send_relay_status(&mut send, RELAY_STATUS_UNAVAILABLE, message).await;
        } else {
            state
                .stats
                .relay_rate_limited
                .fetch_add(1, Ordering::Relaxed);
            send_relay_status(&mut send, RELAY_STATUS_ERROR, message).await;
        }
        return;
    }

    let frame = match encode_relay_response(resp.status, resp.flags, &resp.payload) {
        Ok(frame) => frame,
        Err(_) => {
            state.stats.relay_invalid.fetch_add(1, Ordering::Relaxed);
            send_relay_status(&mut send, RELAY_STATUS_ERROR, "invalid relay response").await;
            return;
        }
    };
    if send.write_all(&frame).await.is_ok() {
        let _ = send.finish();
        state.stats.relay_forwarded.fetch_add(1, Ordering::Relaxed);
        state.stats.relay_bytes_forwarded.fetch_add(
            (req.payload.len() + resp.payload.len()) as u64,
            Ordering::Relaxed,
        );
    }
}

// ---------------------------------------------------------------------------
// Cleanup and periodic stats
// ---------------------------------------------------------------------------

fn cleanup_sweep(state: &Arc<AppState>) {
    let now = Instant::now();
    let mut guests = Vec::new();
    {
        let mut hub = lock(&state.hub);
        hub.auth.cleanup(now);
        hub.conn_rate.retain(|_, bucket| {
            now.saturating_duration_since(bucket.last_used()) < Duration::from_secs(600)
        });
        if let Some(idle_timeout) = state.cfg.room_idle_timeout() {
            let idle_codes: Vec<String> = hub
                .rooms
                .iter()
                .filter_map(|(code, room)| {
                    let rs = lock(&room.state);
                    if now.saturating_duration_since(rs.last_activity) >= idle_timeout {
                        Some(code.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for code in idle_codes {
                if let Some(room) = hub.rooms.get(&code).cloned() {
                    let mut g = remove_room_locked(&mut hub, &room);
                    guests.append(&mut g);
                    state
                        .stats
                        .rooms_idle_closed
                        .fetch_add(1, Ordering::Relaxed);
                    info!(room = %short_room(&code), "room closed after idle timeout");
                }
            }
        }
    }
    // Idle rooms close guest connections; the host connection stays usable.
    close_guests(guests, CLOSE_ROOM_CLOSED, b"room closed (idle)");
}

fn log_stats(state: &AppState) {
    let (conns, rooms, members) = {
        let hub = lock(&state.hub);
        (hub.total_conns, hub.rooms.len(), hub.total_members)
    };
    let s = &state.stats;
    let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
    info!(
        target: "galaxy_server::stats",
        uptime_secs = state.started.elapsed().as_secs(),
        active_connections = conns,
        active_rooms = rooms,
        active_members = members,
        connections_total = l(&s.connections_total),
        connections_rejected = l(&s.connections_rejected),
        rooms_created = l(&s.rooms_created),
        rooms_closed_host = l(&s.rooms_closed_host),
        rooms_idle_closed = l(&s.rooms_idle_closed),
        joins = l(&s.joins_succeeded),
        members_left = l(&s.members_left),
        auth_failures = l(&s.auth_failures),
        bans = l(&s.auth_bans),
        protocol_errors = l(&s.protocol_errors),
        control_requests = l(&s.control_requests),
        control_errors = l(&s.control_errors),
        control_rate_limited = l(&s.control_rate_limited),
        relay_requests = l(&s.relay_requests),
        relay_forwarded = l(&s.relay_forwarded),
        relay_bytes_forwarded = l(&s.relay_bytes_forwarded),
        relay_rate_limited = l(&s.relay_rate_limited),
        relay_invalid = l(&s.relay_invalid),
        relay_self = l(&s.relay_self),
        relay_not_in_room = l(&s.relay_not_in_room),
        relay_unavailable = l(&s.relay_unavailable),
        relay_timeouts = l(&s.relay_timeouts),
        relay_inflight_limited = l(&s.relay_inflight_limited),
        "server stats"
    );
}

async fn periodic_loop(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) {
    let cleanup_every = Duration::from_secs(state.cfg.cleanup_interval_secs);
    let stats_every = if state.cfg.stats_interval_secs == 0 {
        None
    } else {
        Some(Duration::from_secs(state.cfg.stats_interval_secs))
    };
    let start = tokio::time::Instant::now();
    let mut next_cleanup = start + cleanup_every;
    let mut next_stats = stats_every.map(|d| start + d);
    loop {
        let mut wake = next_cleanup;
        if let Some(ns) = next_stats {
            if ns < wake {
                wake = ns;
            }
        }
        tokio::select! {
            changed = shutdown.changed() => {
                let _ = changed;
                break;
            }
            _ = tokio::time::sleep_until(wake) => {
                let now = tokio::time::Instant::now();
                if now >= next_cleanup {
                    cleanup_sweep(&state);
                    next_cleanup = now + cleanup_every;
                }
                if let (Some(ns), Some(every)) = (next_stats, stats_every) {
                    if now >= ns {
                        log_stats(&state);
                        next_stats = Some(now + every);
                    }
                }
            }
        }
    }
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = term.recv() => {},
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Run the server until Ctrl-C / SIGTERM. Creates the data dir, cert/key and
/// `server.info`, binds UDP (never TCP), and prints the connection string.
pub async fn run(cli: Cli) -> Result<()> {
    let cfg = load_config(&cli)?;
    let data_dir = PathBuf::from(&cfg.data_dir);
    fs::create_dir_all(&data_dir)
        .with_context(|| format!("could not create data dir {}", data_dir.display()))?;
    let cert_path = cfg.cert_path();
    let key_path = cfg.key_path();
    let identity = ensure_identity(&cert_path, &key_path).with_context(|| {
        format!(
            "could not load or generate certificate/key ({}, {})",
            cert_path.display(),
            key_path.display()
        )
    })?;
    let server_config = build_quinn_server_config(&identity, &cfg)?;

    let bind_addr = cfg.bind_addr(None)?;
    let endpoint = Endpoint::server(server_config, bind_addr).with_context(|| {
        format!("could not bind UDP socket on {bind_addr} (is the port already in use?)")
    })?;
    let local_addr = endpoint
        .local_addr()
        .context("could not read bound UDP address")?;
    let port = local_addr.port();
    let public_host = if cfg.public_host.trim().is_empty() {
        if local_addr.ip().is_unspecified() {
            "127.0.0.1".to_string()
        } else {
            local_addr.ip().to_string()
        }
    } else {
        cfg.public_host.trim().to_string()
    };
    let host_port = format_host_port(&public_host, port);
    let connection_string = format!("galaxy://{host_port}#{}", identity.fingerprint_hex);
    let info_doc = ServerInfoDoc {
        connection_string: connection_string.clone(),
        host: public_host.clone(),
        port,
        fingerprint: identity.fingerprint_hex.clone(),
        alpn: String::from_utf8_lossy(ALPN).into_owned(),
        protocol: PROTOCOL_VERSION,
        build: GAME_BUILD,
        server_name: cfg.server_name.clone(),
        max_members_per_room: cfg.max_members_per_room,
        create_key_required: !cfg.create_key.is_empty(),
        generated_certificate: identity.generated,
        bound_addr: local_addr.to_string(),
    };
    write_server_info(&data_dir, &info_doc)?;

    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let dummy_password_hash =
        hash_password("galaxy-timing-equalizer-not-a-real-password".to_string())
            .await
            .map_err(|e| anyhow::anyhow!("could not initialize Argon2 timing hash: {e}"))?;
    let state = Arc::new(AppState {
        cfg: cfg.clone(),
        started: Instant::now(),
        hub: Mutex::new(Hub::new(&cfg)),
        stats: ServerStats::default(),
        shutdown_tx,
        dummy_password_hash,
    });

    println!(
        "Galaxy Together server {} listening on UDP {local_addr}",
        env!("CARGO_PKG_VERSION")
    );
    println!("Connection string: {connection_string}");
    println!("Server info: {}", data_dir.join("server.info").display());
    info!(
        version = env!("CARGO_PKG_VERSION"),
        udp_bound = %local_addr,
        public = %host_port,
        fingerprint = %identity.fingerprint_hex,
        create_key_required = !cfg.create_key.is_empty(),
        certificate_generated = identity.generated,
        max_rooms = cfg.max_rooms,
        max_connections = cfg.max_connections,
        "galaxy-server started (UDP only, no TCP listeners)"
    );
    if cfg.create_key.is_empty() {
        warn!("create_key is empty: anyone can create rooms. Fine for local/trusted testing; set create_key for public servers.");
    }
    if cfg.public_host.trim().is_empty() {
        info!(public_host = %public_host, "public_host not configured; derived from the bound address");
    }

    let accept_state = state.clone();
    let accept_endpoint = endpoint.clone();
    let accept_shutdown = state.shutdown_tx.subscribe();
    let accept_task = tokio::spawn(async move {
        accept_loop(accept_state, accept_endpoint, accept_shutdown).await;
    });
    let periodic_shutdown = state.shutdown_tx.subscribe();
    let periodic_task = tokio::spawn(periodic_loop(state.clone(), periodic_shutdown));

    wait_for_shutdown().await;
    info!("shutdown signal received; closing connections");
    let _ = state.shutdown_tx.send(true);
    endpoint.close(
        VarInt::from_u32(CLOSE_SERVER_SHUTDOWN),
        b"server shutting down",
    );
    let _ = tokio::time::timeout(Duration::from_secs(3), accept_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), periodic_task).await;
    log_stats(&state);
    info!("galaxy-server stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_room_never_logs_full_code() {
        let code = "AB123456789";
        let s = short_room(code);
        assert_eq!(s, "AB**");
        assert!(!s.contains("CDEFGH"));
        assert_eq!(short_room(""), "**");
    }

    #[test]
    fn host_port_formatting() {
        assert_eq!(format_host_port("example.com", 4433), "example.com:4433");
        assert_eq!(format_host_port("127.0.0.1", 4433), "127.0.0.1:4433");
        assert_eq!(format_host_port("::1", 4433), "[::1]:4433");
        assert_eq!(format_host_port("[::1]", 4433), "[::1]:4433");
        assert_eq!(format_host_port("  example.com  ", 1), "example.com:1");
    }

    #[test]
    fn constant_time_eq_works_like_equality() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secre"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn hub_admission_enforces_limits_and_rate() {
        let mut cfg = Config::default();
        cfg.max_connections = 2;
        cfg.max_connections_per_ip = 1;
        cfg.connection_rate_per_sec = 1.0;
        cfg.connection_burst = 2;
        let mut hub = Hub::new(&cfg);
        let now = Instant::now();
        let ip1: IpAddr = "203.0.113.1".parse().unwrap();
        let ip2: IpAddr = "203.0.113.2".parse().unwrap();
        // Per-IP connection cap of 1: first admitted, second refused.
        match admit_connection(&mut hub, &cfg, ip1, now) {
            Admit::Ok(id) => assert_eq!(id, 1),
            _ => panic!("first admission should succeed"),
        }
        assert!(matches!(
            admit_connection(&mut hub, &cfg, ip1, now),
            Admit::AtCapacity
        ));
        // Another IP is fine until the global cap of 2 is reached.
        match admit_connection(&mut hub, &cfg, ip2, now) {
            Admit::Ok(id) => assert_eq!(id, 2),
            _ => panic!("second IP should be admitted"),
        }
        // Global cap reached for a third IP. Its first two attempts are limited
        // by capacity (each consumes a connection-rate token).
        let ip3: IpAddr = "203.0.113.3".parse().unwrap();
        assert!(matches!(
            admit_connection(&mut hub, &cfg, ip3, now),
            Admit::AtCapacity
        ));
        assert!(matches!(
            admit_connection(&mut hub, &cfg, ip3, now),
            Admit::AtCapacity
        ));
        // ip3's burst of 2 is exhausted, so the third attempt is rate-limited.
        assert!(matches!(
            admit_connection(&mut hub, &cfg, ip3, now),
            Admit::RateLimited
        ));
        // ip1: one admitted + one capacity rejection used its burst; the third
        // attempt is now rate limited.
        assert!(matches!(
            admit_connection(&mut hub, &cfg, ip1, now),
            Admit::RateLimited
        ));
        // Releasing an unestablished admission frees capacity.
        hub.total_conns = 1;
        hub.conns_per_ip.insert(ip2, 0);
        let later = now + Duration::from_secs(5);
        match admit_connection(&mut hub, &cfg, ip3, later) {
            Admit::Ok(_) => {}
            _ => panic!("should be admitted after capacity frees up and bucket refills"),
        }
    }

    #[test]
    fn capacity_error_reports_reasons() {
        let mut cfg = Config::default();
        cfg.max_rooms = 1;
        cfg.max_rooms_per_ip = 1;
        cfg.max_total_members = 2;
        let hub = Hub::new(&cfg);
        let ip: IpAddr = "198.51.100.1".parse().unwrap();
        assert!(create_capacity_error(&hub, &cfg, ip).is_none());
        let mut hub = hub;
        hub.rooms
            .insert("AB123456789".into(), Arc::new(test_room("AB123456789", ip)));
        let err = create_capacity_error(&hub, &cfg, ip).unwrap();
        assert!(matches!(
            err,
            ServerMsg::Error {
                code: ErrorCode::Busy,
                ..
            }
        ));
        cfg.max_rooms = 10;
        hub.rooms_per_ip.insert(ip, 1);
        let err = create_capacity_error(&hub, &cfg, ip).unwrap();
        assert!(matches!(
            err,
            ServerMsg::Error {
                code: ErrorCode::RateLimited,
                ..
            }
        ));
        cfg.max_rooms_per_ip = 10;
        hub.total_members = 2;
        let err = create_capacity_error(&hub, &cfg, ip).unwrap();
        assert!(matches!(
            err,
            ServerMsg::Error {
                code: ErrorCode::Busy,
                ..
            }
        ));
    }

    fn test_room(code: &str, host_ip: IpAddr) -> Room {
        Room {
            code: code.to_string(),
            name: "Test".into(),
            password_hash: String::new(),
            max_players: 4,
            host_conn_id: 1,
            host_ip,
            state: Mutex::new(RoomState {
                seats: BTreeMap::new(),
                codes: BTreeMap::new(),
                used_seats: BTreeSet::new(),
                seats_ready: false,
                last_activity: Instant::now(),
                in_flight: HashMap::new(),
            }),
        }
    }

    #[test]
    fn room_info_masks_codes_and_sorts_members() {
        let cfg = Config::default();
        let room = test_room("AB123456789", "127.0.0.1".parse().unwrap());
        let mut rs = lock(&room.state);
        rs.seats.insert(
            HOST_SEAT,
            new_member_slot(1, HOST_SEAT, "Host".into(), &cfg),
        );
        rs.seats
            .insert(2, new_member_slot(2, 2, "Guest".into(), &cfg));
        rs.codes.insert(2, "2-secret-code".into());
        rs.codes.insert(3, "3-other-code".into());
        rs.seats_ready = true;
        let host = build_room_info(&room, &rs, 1).unwrap();
        assert_eq!(host.my_seat, 1);
        assert_eq!(host.my_ip, "10.77.0.1");
        assert_eq!(host.host_ip, "10.77.0.1");
        assert_eq!(host.my_seat_code, "");
        assert_eq!(host.members.len(), 2);
        assert_eq!(host.members[0].seat, 1);
        assert!(host.members[0].host);
        assert_eq!(host.members[1].nickname, "Guest");
        assert_eq!(host.members[1].ip, "10.77.0.2");
        assert!(host.seats_ready);
        let guest = build_room_info(&room, &rs, 2).unwrap();
        assert_eq!(guest.my_seat, 2);
        assert_eq!(guest.my_ip, "10.77.0.2");
        assert_eq!(guest.my_seat_code, "2-secret-code");
        assert_eq!(guest.members[1].ip, "10.77.0.2");
        assert!(build_room_info(&room, &rs, 99).is_none());
    }

    #[test]
    fn seat_assignment_never_reuses_disconnected_seat() {
        // Simulates the selection rule used by handle_join: lowest published,
        // never-used seat.
        let used: BTreeSet<u8> = [2u8].into_iter().collect();
        let codes: BTreeMap<u8, String> = [
            (2, "2-a".to_string()),
            (3, "3-b".to_string()),
            (4, "4-c".to_string()),
        ]
        .into_iter()
        .collect();
        let free =
            (FIRST_GUEST_SEAT..=4).find(|seat| codes.contains_key(seat) && !used.contains(seat));
        assert_eq!(free, Some(3));
        let used_all: BTreeSet<u8> = [2u8, 3, 4].into_iter().collect();
        let free = (FIRST_GUEST_SEAT..=4)
            .find(|seat| codes.contains_key(seat) && !used_all.contains(seat));
        assert_eq!(free, None);
    }

    #[test]
    fn in_flight_guard_decrements_on_drop() {
        let cfg = Config::default();
        let room = Arc::new(test_room("AB123456789", "127.0.0.1".parse().unwrap()));
        {
            let mut rs = lock(&room.state);
            rs.in_flight.insert(1, 1);
            rs.in_flight.insert(2, 1);
        }
        {
            let _g = InFlightGuard {
                room: room.clone(),
                source: 1,
                target: 2,
            };
            let rs = lock(&room.state);
            assert_eq!(rs.in_flight.get(&1), Some(&1));
            assert_eq!(rs.in_flight.get(&2), Some(&1));
        }
        let rs = lock(&room.state);
        assert!(rs.in_flight.is_empty());
        let _ = cfg;
    }

    #[test]
    fn argon2_roundtrip() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let phc = rt.block_on(hash_password("hunter2".into())).unwrap();
        assert!(phc.starts_with("$argon2id$"));
        assert!(!phc.contains("hunter2"));
        assert!(rt.block_on(verify_password("hunter2".into(), phc.clone())));
        assert!(!rt.block_on(verify_password("wrong".into(), phc.clone())));
        assert!(!rt.block_on(verify_password("hunter2".into(), "garbage".into())));
        // Empty-password rooms are represented by an empty hash and never hashed.
        let rt2 = rt;
        let _ = rt2;
    }
}
