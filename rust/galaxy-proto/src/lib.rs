//! Galaxy Together server protocol v1.
//!
//! This crate is the single source of truth for wire constants, message shapes,
//! bounded bincode codecs, frame layouts and input validation shared by the
//! server, the native client library and the FFI layer.
//!
//! Frame layout (all integers little-endian unless noted):
//! `u32 total_len | u8 kind | body` where `total_len` counts the kind byte plus
//! the body. Control bodies are bounded bincode payloads. Relay bodies are
//! fixed binary headers followed by an opaque (optionally zstd-compressed)
//! payload.

use std::collections::BTreeSet;
use std::fmt;
use std::net::Ipv4Addr;

use rand::Rng;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Protocol constants
// ---------------------------------------------------------------------------

pub const PROTOCOL_VERSION: u16 = 1;
pub const GAME_BUILD: u32 = 766861;
pub const ALPN: &[u8] = b"galaxy-together/1";
pub const DEFAULT_PORT: u16 = 4433;

/// Room IDs are 2 random uppercase letters followed by 9 random digits
/// (e.g. "AB123456789"), as requested for the public room list/search.
pub const ROOM_CODE_LEN: usize = 11;
pub const ROOM_ID_LETTERS: &[u8; 26] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
pub const ROOM_ID_DIGITS: &[u8; 10] = b"0123456789";

pub const MAX_ROOM_NAME_CHARS: usize = 32;
pub const MAX_NICKNAME_CHARS: usize = 24;
pub const MAX_PASSWORD_CHARS: usize = 64;
pub const MIN_SEAT_CODE_LEN: usize = 3;
pub const MAX_SEAT_CODE_LEN: usize = 64;
pub const DEFAULT_NICKNAME: &str = "Player";

pub const HOST_SEAT: u8 = 1;
pub const FIRST_GUEST_SEAT: u8 = 2;
pub const MAX_SEATS: u8 = 8;
/// Virtual IPv4 prefix for all room members: 10.77.0.<seat>.
pub const VIRTUAL_IP_PREFIX: [u8; 3] = [10, 77, 0];
pub const HOST_VIRTUAL_IP: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 1);

// Frame kinds.
pub const KIND_CONTROL_REQUEST: u8 = 0x01;
pub const KIND_CONTROL_RESPONSE: u8 = 0x02;
pub const KIND_RELAY_REQUEST: u8 = 0x10;
pub const KIND_RELAY_INBOUND: u8 = 0x11;
pub const KIND_RELAY_RESPONSE: u8 = 0x12;

// Frame limits.
pub const MAX_CONTROL_REQUEST_BODY: usize = 16 * 1024;
pub const MAX_CONTROL_RESPONSE_BODY: usize = 64 * 1024;
/// Maximum *wire* relay payload (after optional zstd compression).
pub const MAX_RELAY_WIRE_PAYLOAD: usize = 1024 * 1024;
/// Maximum decompressed relay payload accepted by the native client.
pub const MAX_RELAY_DECOMPRESSED: usize = 4 * 1024 * 1024;
pub const RELAY_FLAG_ZSTD: u8 = 0x01;
/// Relay request header: dest_ip(4 BE) | dest_port(2 BE) | flags(1) | payload_len(4 LE).
pub const RELAY_REQUEST_HEADER_LEN: usize = 11;
/// Relay inbound header (server -> target): source_ip(4 BE) | dest_port(2 BE) | flags(1) | payload_len(4 LE).
///
/// Deviation from the v1 draft: `dest_port` is included so the native layer can
/// report the local virtual port that was addressed to the C# side (the FFI
/// `galaxy_client_poll_request` contract requires it). The server needs the
/// destination port for routing anyway; v1's inbound frame accidentally omitted it.
pub const RELAY_INBOUND_HEADER_LEN: usize = 11;
/// Relay response header: status(1) | flags(1) | payload_len(4 LE).
pub const RELAY_RESPONSE_HEADER_LEN: usize = 6;

pub const MAX_RELAY_REQUEST_BODY: usize = RELAY_REQUEST_HEADER_LEN + MAX_RELAY_WIRE_PAYLOAD;
pub const MAX_RELAY_INBOUND_BODY: usize = RELAY_INBOUND_HEADER_LEN + MAX_RELAY_WIRE_PAYLOAD;
pub const MAX_RELAY_RESPONSE_BODY: usize = RELAY_RESPONSE_HEADER_LEN + MAX_RELAY_WIRE_PAYLOAD;
/// Largest frame body the server/client will ever read off the wire.
/// (All relay headers are <= 11 bytes and control responses are 64 KiB, so the
/// largest body is the relay request body.)
pub const MAX_FRAME_BODY: usize = MAX_RELAY_REQUEST_BODY;
/// Largest value allowed in the leading u32 `total_len` (kind + body).
pub const MAX_FRAME_TOTAL_LEN: usize = 1 + MAX_FRAME_BODY;

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMsg {
    /// Note: the v1 draft omitted the nickname from Hello even though
    /// RoomInfo/MemberInfo carry nicknames and the FFI `connect` takes one.
    /// The nickname is therefore appended here (sanitized by the server).
    Hello {
        protocol: u16,
        build: u32,
        nickname: String,
    },
    CreateRoom {
        protocol: u16,
        build: u32,
        name: String,
        password: String,
        max_players: u8,
        access_key: String,
    },
    JoinRoom {
        protocol: u16,
        build: u32,
        code: String,
        password: String,
    },
    ListRooms {
        protocol: u16,
        build: u32,
    },
    PublishSeats {
        protocol: u16,
        build: u32,
        seats: Vec<SeatCode>,
    },
    RoomStatus {
        protocol: u16,
        build: u32,
    },
    LeaveRoom {
        protocol: u16,
        build: u32,
    },
    Ping {
        protocol: u16,
        build: u32,
        nonce: u64,
    },
}

impl ClientMsg {
    /// (protocol, build) carried by every control message.
    pub fn version(&self) -> (u16, u32) {
        match self {
            ClientMsg::Hello {
                protocol, build, ..
            }
            | ClientMsg::CreateRoom {
                protocol, build, ..
            }
            | ClientMsg::JoinRoom {
                protocol, build, ..
            }
            | ClientMsg::ListRooms { protocol, build }
            | ClientMsg::PublishSeats {
                protocol, build, ..
            }
            | ClientMsg::RoomStatus { protocol, build }
            | ClientMsg::LeaveRoom { protocol, build }
            | ClientMsg::Ping {
                protocol, build, ..
            } => (*protocol, *build),
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            ClientMsg::Hello { .. } => "hello",
            ClientMsg::CreateRoom { .. } => "create_room",
            ClientMsg::JoinRoom { .. } => "join_room",
            ClientMsg::ListRooms { .. } => "list_rooms",
            ClientMsg::PublishSeats { .. } => "publish_seats",
            ClientMsg::RoomStatus { .. } => "room_status",
            ClientMsg::LeaveRoom { .. } => "leave_room",
            ClientMsg::Ping { .. } => "ping",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatCode {
    pub seat: u8,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberInfo {
    pub seat: u8,
    pub nickname: String,
    pub ip: String,
    pub host: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomInfo {
    pub room_code: String,
    pub room_name: String,
    pub max_players: u8,
    pub host_ip: String,
    pub my_ip: String,
    pub my_seat: u8,
    pub my_seat_code: String,
    pub seats_ready: bool,
    pub members: Vec<MemberInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomListing {
    /// Public room ID: 2 uppercase letters + 9 digits. Shown in the room list
    /// and used for search/direct join; password-protected rooms still require
    /// the room password.
    pub room_code: String,
    pub name: String,
    pub host: String,
    pub players: u8,
    pub max_players: u8,
    pub has_password: bool,
    pub seats_ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMsg {
    Hello {
        server_name: String,
        protocol: u16,
        build: u32,
        motd: String,
        max_members_per_room: u8,
        create_key_required: bool,
    },
    Room(RoomInfo),
    RoomList {
        rooms: Vec<RoomListing>,
    },
    Left,
    Pong {
        nonce: u64,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

impl ServerMsg {
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        ServerMsg::Error {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCode {
    BadRequest,
    ProtocolMismatch,
    Unauthorized,
    InvalidCredentials,
    NotFound,
    Full,
    SeatsNotReady,
    AlreadyInRoom,
    NotInRoom,
    NotHost,
    SeatsInvalid,
    RateLimited,
    RoomClosed,
    Banned,
    PayloadTooLarge,
    Busy,
    Internal,
}

impl ErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ErrorCode::BadRequest => "BadRequest",
            ErrorCode::ProtocolMismatch => "ProtocolMismatch",
            ErrorCode::Unauthorized => "Unauthorized",
            ErrorCode::InvalidCredentials => "InvalidCredentials",
            ErrorCode::NotFound => "NotFound",
            ErrorCode::Full => "Full",
            ErrorCode::SeatsNotReady => "SeatsNotReady",
            ErrorCode::AlreadyInRoom => "AlreadyInRoom",
            ErrorCode::NotInRoom => "NotInRoom",
            ErrorCode::NotHost => "NotHost",
            ErrorCode::SeatsInvalid => "SeatsInvalid",
            ErrorCode::RateLimited => "RateLimited",
            ErrorCode::RoomClosed => "RoomClosed",
            ErrorCode::Banned => "Banned",
            ErrorCode::PayloadTooLarge => "PayloadTooLarge",
            ErrorCode::Busy => "Busy",
            ErrorCode::Internal => "Internal",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtoError {
    #[error("frame total_len {0} is outside the allowed range")]
    BadFrameLength(usize),
    #[error("control message body too large: {0} bytes (limit {1})")]
    MessageTooLarge(usize, usize),
    #[error("relay payload too large: {0} bytes (limit {1})")]
    PayloadTooLarge(usize, usize),
    #[error("invalid relay frame: {0}")]
    InvalidRelay(String),
    #[error("invalid field: {0}")]
    InvalidField(String),
    #[error("bincode encode error: {0}")]
    Encode(String),
    #[error("bincode decode error: {0}")]
    Decode(String),
    #[error("trailing bytes after message")]
    TrailingBytes,
}

// ---------------------------------------------------------------------------
// Virtual IPv4 helpers
// ---------------------------------------------------------------------------

/// IPv4 in host-order u32 (10.77.0.1 -> 0x0A4D0001). On the wire the value is
/// always written big-endian (the four octets in network order).
pub fn ipv4_to_u32(ip: Ipv4Addr) -> u32 {
    u32::from(ip)
}

pub fn u32_to_ipv4(v: u32) -> Ipv4Addr {
    Ipv4Addr::from(v)
}

/// Virtual IPv4 for a room seat (1..=8): 10.77.0.<seat>.
pub fn seat_ip(seat: u8) -> Option<Ipv4Addr> {
    if (HOST_SEAT..=MAX_SEATS).contains(&seat) {
        Some(Ipv4Addr::new(
            VIRTUAL_IP_PREFIX[0],
            VIRTUAL_IP_PREFIX[1],
            VIRTUAL_IP_PREFIX[2],
            seat,
        ))
    } else {
        None
    }
}

/// Extract the seat from a valid virtual IPv4 address.
pub fn seat_from_ip(ip: Ipv4Addr) -> Option<u8> {
    let o = ip.octets();
    if o[0] == VIRTUAL_IP_PREFIX[0]
        && o[1] == VIRTUAL_IP_PREFIX[1]
        && o[2] == VIRTUAL_IP_PREFIX[2]
        && (HOST_SEAT..=MAX_SEATS).contains(&o[3])
    {
        Some(o[3])
    } else {
        None
    }
}

pub fn host_virtual_ip() -> Ipv4Addr {
    HOST_VIRTUAL_IP
}

// ---------------------------------------------------------------------------
// Room codes
// ---------------------------------------------------------------------------

/// Normalize user input: strip ASCII whitespace/hyphens and uppercase.
pub fn normalize_room_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

pub fn is_valid_room_code(code: &str) -> bool {
    let b = code.as_bytes();
    b.len() == ROOM_CODE_LEN
        && b[..2].iter().all(|c| c.is_ascii_uppercase())
        && b[2..].iter().all(|c| c.is_ascii_digit())
}

/// Generate a fresh room ID from the OS CSPRNG: 2 uppercase letters + 9 digits.
pub fn generate_room_code() -> String {
    let mut rng = rand::rngs::OsRng;
    let mut code = String::with_capacity(ROOM_CODE_LEN);
    for _ in 0..2 {
        let idx = rng.gen_range(0..ROOM_ID_LETTERS.len());
        code.push(ROOM_ID_LETTERS[idx] as char);
    }
    for _ in 0..9 {
        let idx = rng.gen_range(0..ROOM_ID_DIGITS.len());
        code.push(ROOM_ID_DIGITS[idx] as char);
    }
    code
}

// ---------------------------------------------------------------------------
// Input validation / sanitising
// ---------------------------------------------------------------------------

/// Remove control characters and trim surrounding whitespace.
pub fn sanitize_text(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// Sanitize a room name and enforce 1..=32 Unicode scalar values.
pub fn sanitize_room_name(raw: &str) -> Option<String> {
    let cleaned = sanitize_text(raw);
    let n = cleaned.chars().count();
    if (1..=MAX_ROOM_NAME_CHARS).contains(&n) {
        Some(cleaned)
    } else {
        None
    }
}

/// Sanitize a nickname. Empty/control-only input becomes "Player"; long names
/// are truncated to 24 scalar values.
pub fn sanitize_nickname(raw: &str) -> String {
    let cleaned = sanitize_text(raw);
    let truncated: String = cleaned.chars().take(MAX_NICKNAME_CHARS).collect();
    if truncated.is_empty() {
        DEFAULT_NICKNAME.to_string()
    } else {
        truncated
    }
}

/// Room passwords are 0..=64 Unicode scalar values; empty means "no password".
pub fn valid_password(raw: &str) -> bool {
    raw.chars().count() <= MAX_PASSWORD_CHARS
}

/// Seat codes: 3..=64 visible ASCII bytes (0x21..=0x7E).
pub fn valid_seat_code(code: &str) -> bool {
    let b = code.as_bytes();
    (MIN_SEAT_CODE_LEN..=MAX_SEAT_CODE_LEN).contains(&b.len())
        && b.iter().all(|c| (0x21..=0x7e).contains(c))
}

pub fn max_allowed_players(server_max_members: u8) -> u8 {
    server_max_members.clamp(2, MAX_SEATS)
}

/// max_players must be in 2..=min(8, server max members).
pub fn valid_max_players(max_players: u8, server_max_members: u8) -> bool {
    (2..=max_allowed_players(server_max_members)).contains(&max_players)
}

/// Validate a PublishSeats request: codes must be present for every seat
/// 2..=max_players, exactly once, with valid code strings.
pub fn validate_published_seats(seats: &[SeatCode], max_players: u8) -> Result<(), String> {
    if !(2..=MAX_SEATS).contains(&max_players) {
        return Err("invalid max_players".to_string());
    }
    let expected: BTreeSet<u8> = (FIRST_GUEST_SEAT..=max_players).collect();
    let mut seen = BTreeSet::new();
    for sc in seats {
        if !(FIRST_GUEST_SEAT..=max_players).contains(&sc.seat) {
            return Err(format!(
                "seat {} is not a guest seat for this room",
                sc.seat
            ));
        }
        if !valid_seat_code(&sc.code) {
            return Err(format!(
                "seat {} code must be 3..=64 visible ASCII characters",
                sc.seat
            ));
        }
        if !seen.insert(sc.seat) {
            return Err(format!("duplicate seat {}", sc.seat));
        }
    }
    if seen != expected {
        return Err(format!(
            "seats must cover exactly 2..={} (received {} of {})",
            max_players,
            seen.len(),
            expected.len()
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Bounded bincode codecs
// ---------------------------------------------------------------------------

fn encode_bounded<T: Serialize, const LIMIT: usize>(value: &T) -> Result<Vec<u8>, ProtoError> {
    let cfg = bincode::config::standard().with_limit::<LIMIT>();
    let body =
        bincode::serde::encode_to_vec(value, cfg).map_err(|e| ProtoError::Encode(e.to_string()))?;
    if body.len() > LIMIT {
        return Err(ProtoError::MessageTooLarge(body.len(), LIMIT));
    }
    Ok(body)
}

fn decode_bounded<T: for<'de> Deserialize<'de>, const LIMIT: usize>(
    body: &[u8],
) -> Result<T, ProtoError> {
    if body.len() > LIMIT {
        return Err(ProtoError::MessageTooLarge(body.len(), LIMIT));
    }
    let cfg = bincode::config::standard().with_limit::<LIMIT>();
    let (value, consumed) = bincode::serde::decode_from_slice::<T, _>(body, cfg)
        .map_err(|e| ProtoError::Decode(e.to_string()))?;
    if consumed != body.len() {
        return Err(ProtoError::TrailingBytes);
    }
    Ok(value)
}

pub fn encode_control_request_body(msg: &ClientMsg) -> Result<Vec<u8>, ProtoError> {
    encode_bounded::<_, MAX_CONTROL_REQUEST_BODY>(msg)
}

pub fn decode_control_request_body(body: &[u8]) -> Result<ClientMsg, ProtoError> {
    decode_bounded::<ClientMsg, MAX_CONTROL_REQUEST_BODY>(body)
}

pub fn encode_control_response_body(msg: &ServerMsg) -> Result<Vec<u8>, ProtoError> {
    encode_bounded::<_, MAX_CONTROL_RESPONSE_BODY>(msg)
}

pub fn decode_control_response_body(body: &[u8]) -> Result<ServerMsg, ProtoError> {
    decode_bounded::<ServerMsg, MAX_CONTROL_RESPONSE_BODY>(body)
}

// ---------------------------------------------------------------------------
// Frame helpers
// ---------------------------------------------------------------------------

/// Build `u32 total_len | u8 kind | body`. The caller is responsible for body
/// limits; typed helpers below enforce protocol limits.
pub fn encode_frame(kind: u8, body: &[u8]) -> Vec<u8> {
    let total = 1 + body.len();
    let mut out = Vec::with_capacity(4 + total);
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.push(kind);
    out.extend_from_slice(body);
    out
}

/// Parse a complete frame buffer (used by tests and diagnostics).
/// Returns (kind, body), validating the length prefix exactly.
pub fn parse_frame(bytes: &[u8]) -> Result<(u8, &[u8]), ProtoError> {
    if bytes.len() < 5 {
        return Err(ProtoError::BadFrameLength(bytes.len()));
    }
    let total = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if total < 1 || total > MAX_FRAME_TOTAL_LEN || total != bytes.len() - 4 {
        return Err(ProtoError::BadFrameLength(total));
    }
    Ok((bytes[4], &bytes[5..]))
}

pub fn encode_control_request(msg: &ClientMsg) -> Result<Vec<u8>, ProtoError> {
    let body = encode_control_request_body(msg)?;
    Ok(encode_frame(KIND_CONTROL_REQUEST, &body))
}

pub fn encode_control_response(msg: &ServerMsg) -> Result<Vec<u8>, ProtoError> {
    let body = encode_control_response_body(msg)?;
    Ok(encode_frame(KIND_CONTROL_RESPONSE, &body))
}

// ---------------------------------------------------------------------------
// Relay frames
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayRequest {
    pub dest_ip: Ipv4Addr,
    pub dest_port: u16,
    pub flags: u8,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayInbound {
    pub source_ip: Ipv4Addr,
    pub dest_port: u16,
    pub flags: u8,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayResponse {
    pub status: u8,
    pub flags: u8,
    pub payload: Vec<u8>,
}

pub const RELAY_STATUS_OK: u8 = 0;
pub const RELAY_STATUS_ERROR: u8 = 1;
pub const RELAY_STATUS_UNAVAILABLE: u8 = 2;

fn validate_relay_flags(flags: u8) -> Result<(), ProtoError> {
    if flags & !RELAY_FLAG_ZSTD != 0 {
        return Err(ProtoError::InvalidRelay(format!(
            "unsupported flags 0x{flags:02x}"
        )));
    }
    Ok(())
}

pub fn encode_relay_request(
    dest_ip: Ipv4Addr,
    dest_port: u16,
    flags: u8,
    payload: &[u8],
) -> Result<Vec<u8>, ProtoError> {
    validate_relay_flags(flags)?;
    if payload.len() > MAX_RELAY_WIRE_PAYLOAD {
        return Err(ProtoError::PayloadTooLarge(
            payload.len(),
            MAX_RELAY_WIRE_PAYLOAD,
        ));
    }
    let mut body = Vec::with_capacity(RELAY_REQUEST_HEADER_LEN + payload.len());
    body.extend_from_slice(&dest_ip.octets());
    body.extend_from_slice(&dest_port.to_be_bytes());
    body.push(flags);
    body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    body.extend_from_slice(payload);
    Ok(encode_frame(KIND_RELAY_REQUEST, &body))
}

pub fn decode_relay_request_body(body: &[u8]) -> Result<RelayRequest, ProtoError> {
    if body.len() < RELAY_REQUEST_HEADER_LEN {
        return Err(ProtoError::InvalidRelay("short request header".into()));
    }
    let dest_ip = Ipv4Addr::new(body[0], body[1], body[2], body[3]);
    let dest_port = u16::from_be_bytes([body[4], body[5]]);
    let flags = body[6];
    let plen = u32::from_le_bytes([body[7], body[8], body[9], body[10]]) as usize;
    validate_relay_flags(flags)?;
    if plen > MAX_RELAY_WIRE_PAYLOAD {
        return Err(ProtoError::PayloadTooLarge(plen, MAX_RELAY_WIRE_PAYLOAD));
    }
    if body.len() != RELAY_REQUEST_HEADER_LEN + plen {
        return Err(ProtoError::InvalidRelay("payload length mismatch".into()));
    }
    Ok(RelayRequest {
        dest_ip,
        dest_port,
        flags,
        payload: body[RELAY_REQUEST_HEADER_LEN..].to_vec(),
    })
}

pub fn encode_relay_inbound(
    source_ip: Ipv4Addr,
    dest_port: u16,
    flags: u8,
    payload: &[u8],
) -> Result<Vec<u8>, ProtoError> {
    validate_relay_flags(flags)?;
    if payload.len() > MAX_RELAY_WIRE_PAYLOAD {
        return Err(ProtoError::PayloadTooLarge(
            payload.len(),
            MAX_RELAY_WIRE_PAYLOAD,
        ));
    }
    let mut body = Vec::with_capacity(RELAY_INBOUND_HEADER_LEN + payload.len());
    body.extend_from_slice(&source_ip.octets());
    body.extend_from_slice(&dest_port.to_be_bytes());
    body.push(flags);
    body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    body.extend_from_slice(payload);
    Ok(encode_frame(KIND_RELAY_INBOUND, &body))
}

pub fn decode_relay_inbound_body(body: &[u8]) -> Result<RelayInbound, ProtoError> {
    if body.len() < RELAY_INBOUND_HEADER_LEN {
        return Err(ProtoError::InvalidRelay("short inbound header".into()));
    }
    let source_ip = Ipv4Addr::new(body[0], body[1], body[2], body[3]);
    let dest_port = u16::from_be_bytes([body[4], body[5]]);
    let flags = body[6];
    let plen = u32::from_le_bytes([body[7], body[8], body[9], body[10]]) as usize;
    validate_relay_flags(flags)?;
    if plen > MAX_RELAY_WIRE_PAYLOAD {
        return Err(ProtoError::PayloadTooLarge(plen, MAX_RELAY_WIRE_PAYLOAD));
    }
    if body.len() != RELAY_INBOUND_HEADER_LEN + plen {
        return Err(ProtoError::InvalidRelay("payload length mismatch".into()));
    }
    Ok(RelayInbound {
        source_ip,
        dest_port,
        flags,
        payload: body[RELAY_INBOUND_HEADER_LEN..].to_vec(),
    })
}

pub fn encode_relay_response(status: u8, flags: u8, payload: &[u8]) -> Result<Vec<u8>, ProtoError> {
    validate_relay_flags(flags)?;
    if status > RELAY_STATUS_UNAVAILABLE {
        return Err(ProtoError::InvalidRelay(format!(
            "invalid relay status {status}"
        )));
    }
    if payload.len() > MAX_RELAY_WIRE_PAYLOAD {
        return Err(ProtoError::PayloadTooLarge(
            payload.len(),
            MAX_RELAY_WIRE_PAYLOAD,
        ));
    }
    let mut body = Vec::with_capacity(RELAY_RESPONSE_HEADER_LEN + payload.len());
    body.push(status);
    body.push(flags);
    body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    body.extend_from_slice(payload);
    Ok(encode_frame(KIND_RELAY_RESPONSE, &body))
}

pub fn decode_relay_response_body(body: &[u8]) -> Result<RelayResponse, ProtoError> {
    if body.len() < RELAY_RESPONSE_HEADER_LEN {
        return Err(ProtoError::InvalidRelay("short response header".into()));
    }
    let status = body[0];
    let flags = body[1];
    let plen = u32::from_le_bytes([body[2], body[3], body[4], body[5]]) as usize;
    validate_relay_flags(flags)?;
    if status > RELAY_STATUS_UNAVAILABLE {
        return Err(ProtoError::InvalidRelay(format!(
            "invalid relay status {status}"
        )));
    }
    if plen > MAX_RELAY_WIRE_PAYLOAD {
        return Err(ProtoError::PayloadTooLarge(plen, MAX_RELAY_WIRE_PAYLOAD));
    }
    if body.len() != RELAY_RESPONSE_HEADER_LEN + plen {
        return Err(ProtoError::InvalidRelay("payload length mismatch".into()));
    }
    Ok(RelayResponse {
        status,
        flags,
        payload: body[RELAY_RESPONSE_HEADER_LEN..].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_roundtrip(msg: &ClientMsg) {
        let body = encode_control_request_body(msg).unwrap();
        assert!(body.len() <= MAX_CONTROL_REQUEST_BODY);
        let back = decode_control_request_body(&body).unwrap();
        assert_eq!(&back, msg);
    }

    #[test]
    fn client_messages_roundtrip() {
        check_roundtrip(&ClientMsg::Hello {
            protocol: PROTOCOL_VERSION,
            build: GAME_BUILD,
            nickname: "Alice".into(),
        });
        check_roundtrip(&ClientMsg::CreateRoom {
            protocol: PROTOCOL_VERSION,
            build: GAME_BUILD,
            name: "My Room".into(),
            password: "secret".into(),
            max_players: 8,
            access_key: "k".into(),
        });
        check_roundtrip(&ClientMsg::JoinRoom {
            protocol: 1,
            build: 2,
            code: "AB123456789".into(),
            password: "".into(),
        });
        check_roundtrip(&ClientMsg::ListRooms {
            protocol: 1,
            build: 2,
        });
        check_roundtrip(&ClientMsg::PublishSeats {
            protocol: 1,
            build: 2,
            seats: vec![
                SeatCode {
                    seat: 2,
                    code: "2-abc".into(),
                },
                SeatCode {
                    seat: 3,
                    code: "3-def".into(),
                },
            ],
        });
        check_roundtrip(&ClientMsg::RoomStatus {
            protocol: 1,
            build: 2,
        });
        check_roundtrip(&ClientMsg::LeaveRoom {
            protocol: 1,
            build: 2,
        });
        check_roundtrip(&ClientMsg::Ping {
            protocol: 1,
            build: 2,
            nonce: 0x1122334455667788,
        });
    }

    #[test]
    fn server_messages_roundtrip() {
        let info = RoomInfo {
            room_code: "AB123456789".into(),
            room_name: "Test".into(),
            max_players: 3,
            host_ip: "10.77.0.1".into(),
            my_ip: "10.77.0.2".into(),
            my_seat: 2,
            my_seat_code: "code".into(),
            seats_ready: true,
            members: vec![
                MemberInfo {
                    seat: 1,
                    nickname: "Host".into(),
                    ip: "10.77.0.1".into(),
                    host: true,
                },
                MemberInfo {
                    seat: 2,
                    nickname: "Guest".into(),
                    ip: "10.77.0.2".into(),
                    host: false,
                },
            ],
        };
        let msgs = vec![
            ServerMsg::Hello {
                server_name: "srv".into(),
                protocol: PROTOCOL_VERSION,
                build: GAME_BUILD,
                motd: "hi".into(),
                max_members_per_room: 8,
                create_key_required: false,
            },
            ServerMsg::Room(info),
            ServerMsg::RoomList {
                rooms: vec![RoomListing {
                    room_code: "CD987654321".into(),
                    name: "r".into(),
                    host: "h".into(),
                    players: 2,
                    max_players: 8,
                    has_password: true,
                    seats_ready: false,
                }],
            },
            ServerMsg::Left,
            ServerMsg::Pong { nonce: 42 },
            ServerMsg::Error {
                code: ErrorCode::InvalidCredentials,
                message: "nope".into(),
            },
        ];
        for msg in &msgs {
            let body = encode_control_response_body(msg).unwrap();
            assert!(body.len() <= MAX_CONTROL_RESPONSE_BODY);
            assert_eq!(&decode_control_response_body(&body).unwrap(), msg);
        }
    }

    #[test]
    fn decode_rejects_oversized_and_trailing() {
        let msg = ClientMsg::RoomStatus {
            protocol: 1,
            build: 2,
        };
        let mut body = encode_control_request_body(&msg).unwrap();
        body.push(0);
        assert_eq!(
            decode_control_request_body(&body),
            Err(ProtoError::TrailingBytes)
        );

        let big = vec![7u8; MAX_CONTROL_REQUEST_BODY + 1];
        assert!(matches!(
            decode_control_request_body(&big),
            Err(ProtoError::MessageTooLarge(_, _))
        ));

        // A body that claims a huge string must fail at the codec, not allocate unboundedly.
        let evil = [0xFFu8; 64];
        assert!(decode_control_request_body(&evil).is_err());
    }

    #[test]
    fn control_encoding_respects_request_size_limit() {
        let huge = ClientMsg::Hello {
            protocol: 1,
            build: 2,
            nickname: "x".repeat(MAX_CONTROL_REQUEST_BODY + 100),
        };
        assert!(matches!(
            encode_control_request_body(&huge),
            Err(ProtoError::MessageTooLarge(_, _))
        ));
    }

    #[test]
    fn room_codes() {
        assert_eq!(ROOM_CODE_LEN, 11);
        for _ in 0..200 {
            let code = generate_room_code();
            assert_eq!(code.len(), 11);
            assert!(is_valid_room_code(&code), "{code}");
            assert!(code.as_bytes()[..2].iter().all(|c| c.is_ascii_uppercase()));
            assert!(code.as_bytes()[2..].iter().all(|c| c.is_ascii_digit()));
        }
        assert!(is_valid_room_code("AB123456789"));
        assert!(!is_valid_room_code("ab123456789"));
        assert!(!is_valid_room_code("AB12345678"));
        assert!(!is_valid_room_code("AB12345678X"));
        assert!(!is_valid_room_code("A1123456789"));
        assert!(!is_valid_room_code("AB1234567890"));
        assert_eq!(normalize_room_code(" ab-123 456789 "), "AB123456789");
        assert!(is_valid_room_code(&normalize_room_code("ab-123 456789")));
    }

    #[test]
    fn virtual_ips() {
        let ip = seat_ip(1).unwrap();
        assert_eq!(ip, Ipv4Addr::new(10, 77, 0, 1));
        assert_eq!(ipv4_to_u32(ip), 0x0A4D0001);
        assert_eq!(u32_to_ipv4(0x0A4D0001), ip);
        assert_eq!(seat_from_ip(Ipv4Addr::new(10, 77, 0, 8)), Some(8));
        assert_eq!(seat_from_ip(Ipv4Addr::new(10, 77, 0, 0)), None);
        assert_eq!(seat_from_ip(Ipv4Addr::new(10, 77, 0, 9)), None);
        assert_eq!(seat_from_ip(Ipv4Addr::new(10, 77, 1, 1)), None);
        assert_eq!(seat_ip(0), None);
        assert_eq!(seat_ip(9), None);
        assert_eq!(HOST_VIRTUAL_IP, ip);
        assert_eq!(host_virtual_ip(), ip);
    }

    #[test]
    fn validation_helpers() {
        assert_eq!(
            sanitize_room_name("  My\nRoom  ").as_deref(),
            Some("MyRoom")
        );
        assert_eq!(sanitize_room_name("   "), None);
        assert_eq!(
            sanitize_room_name(&"a".repeat(32)).map(|s| s.len()),
            Some(32)
        );
        assert_eq!(sanitize_room_name(&"a".repeat(33)), None);
        assert_eq!(sanitize_nickname("\t\n "), DEFAULT_NICKNAME);
        assert_eq!(sanitize_nickname(" Bob\u{0007} "), "Bob");
        assert_eq!(
            sanitize_nickname(&"n".repeat(100)).chars().count(),
            MAX_NICKNAME_CHARS
        );
        assert!(valid_password(""));
        assert!(valid_password(&"p".repeat(64)));
        assert!(!valid_password(&"p".repeat(65)));
        assert!(valid_seat_code("2-abcdef"));
        assert!(!valid_seat_code("ab"));
        assert!(!valid_seat_code("has space"));
        assert!(!valid_seat_code(&"x".repeat(65)));
        assert!(valid_seat_code(&"x".repeat(64)));
        assert!(valid_max_players(2, 8));
        assert!(valid_max_players(8, 8));
        assert!(!valid_max_players(9, 8));
        assert!(!valid_max_players(1, 8));
        assert!(valid_max_players(2, 2));
        assert!(!valid_max_players(3, 2));
        assert_eq!(max_allowed_players(1), 2);
        assert_eq!(max_allowed_players(20), 8);
    }

    #[test]
    fn seat_validation() {
        let good = vec![
            SeatCode {
                seat: 2,
                code: "2-aaaa".into(),
            },
            SeatCode {
                seat: 3,
                code: "3-bbbb".into(),
            },
        ];
        assert!(validate_published_seats(&good, 3).is_ok());
        let mut rev = good.clone();
        rev.reverse();
        assert!(validate_published_seats(&rev, 3).is_ok());
        assert!(validate_published_seats(&good, 4).is_err());
        assert!(validate_published_seats(&good, 8).is_err());
        assert!(validate_published_seats(&good[..1], 3).is_err());
        assert!(validate_published_seats(&[], 1).is_err());
        let dup = vec![
            SeatCode {
                seat: 2,
                code: "2-aaaa".into(),
            },
            SeatCode {
                seat: 2,
                code: "2-bbbb".into(),
            },
        ];
        assert!(validate_published_seats(&dup, 3).is_err());
        let bad_code = vec![
            SeatCode {
                seat: 2,
                code: "x".into(),
            },
            SeatCode {
                seat: 3,
                code: "3-bbbb".into(),
            },
        ];
        assert!(validate_published_seats(&bad_code, 3).is_err());
        let bad_seat = vec![
            SeatCode {
                seat: 1,
                code: "1-aaaa".into(),
            },
            SeatCode {
                seat: 2,
                code: "2-bbbb".into(),
            },
        ];
        assert!(validate_published_seats(&bad_seat, 3).is_err());
        let extra = vec![
            SeatCode {
                seat: 2,
                code: "2-aaaa".into(),
            },
            SeatCode {
                seat: 3,
                code: "3-bbbb".into(),
            },
            SeatCode {
                seat: 4,
                code: "4-cccc".into(),
            },
        ];
        assert!(validate_published_seats(&extra, 3).is_err());
        assert!(validate_published_seats(&good, 8).is_err());
        let two = vec![SeatCode {
            seat: 2,
            code: "2-aaaa".into(),
        }];
        assert!(validate_published_seats(&two, 2).is_ok());
        assert!(validate_published_seats(&[], 2).is_err());
    }

    #[test]
    fn relay_request_roundtrip() {
        let payload = vec![1u8, 2, 3, 4, 5];
        let frame = encode_relay_request(Ipv4Addr::new(10, 77, 0, 1), 39771, 0, &payload).unwrap();
        let (kind, body) = parse_frame(&frame).unwrap();
        assert_eq!(kind, KIND_RELAY_REQUEST);
        // dest IP is big-endian on the wire
        assert_eq!(&body[0..4], &[10, 77, 0, 1]);
        assert_eq!(&body[4..6], &39771u16.to_be_bytes());
        let dec = decode_relay_request_body(body).unwrap();
        assert_eq!(dec.dest_ip, Ipv4Addr::new(10, 77, 0, 1));
        assert_eq!(dec.dest_port, 39771);
        assert_eq!(dec.flags, 0);
        assert_eq!(dec.payload, payload);
    }

    #[test]
    fn relay_inbound_and_response_roundtrip() {
        let payload = vec![9u8; 100];
        let frame = encode_relay_inbound(
            Ipv4Addr::new(10, 77, 0, 2),
            39771,
            RELAY_FLAG_ZSTD,
            &payload,
        )
        .unwrap();
        let (kind, body) = parse_frame(&frame).unwrap();
        assert_eq!(kind, KIND_RELAY_INBOUND);
        assert_eq!(&body[0..4], &[10, 77, 0, 2]);
        assert_eq!(&body[4..6], &39771u16.to_be_bytes());
        let dec = decode_relay_inbound_body(body).unwrap();
        assert_eq!(dec.source_ip, Ipv4Addr::new(10, 77, 0, 2));
        assert_eq!(dec.dest_port, 39771);
        assert_eq!(dec.flags, RELAY_FLAG_ZSTD);
        assert_eq!(dec.payload, payload);

        let frame = encode_relay_response(RELAY_STATUS_OK, RELAY_FLAG_ZSTD, &payload).unwrap();
        let (kind, body) = parse_frame(&frame).unwrap();
        assert_eq!(kind, KIND_RELAY_RESPONSE);
        let dec = decode_relay_response_body(body).unwrap();
        assert_eq!(dec.status, 0);
        assert_eq!(dec.flags, RELAY_FLAG_ZSTD);
        assert_eq!(dec.payload, payload);

        let err = encode_relay_response(RELAY_STATUS_ERROR, 0, b"nope").unwrap();
        let (_, body) = parse_frame(&err).unwrap();
        assert_eq!(decode_relay_response_body(body).unwrap().status, 1);
        assert!(decode_relay_response_body(&body[..5]).is_err());
    }

    #[test]
    fn relay_limits_enforced() {
        let payload = vec![0u8; MAX_RELAY_WIRE_PAYLOAD + 1];
        assert!(matches!(
            encode_relay_request(Ipv4Addr::new(10, 77, 0, 1), 1, 0, &payload),
            Err(ProtoError::PayloadTooLarge(_, _))
        ));
        // flags with unknown bit
        assert!(encode_relay_request(Ipv4Addr::new(10, 77, 0, 1), 1, 0x80, b"x").is_err());
        // payload length mismatch
        let frame = encode_relay_request(Ipv4Addr::new(10, 77, 0, 1), 1, 0, b"hello").unwrap();
        let (_, body) = parse_frame(&frame).unwrap();
        assert!(decode_relay_request_body(&body[..body.len() - 1]).is_err());
        // bad status
        assert!(encode_relay_response(3, 0, b"").is_err());
        // exact max is allowed
        let payload = vec![0u8; MAX_RELAY_WIRE_PAYLOAD];
        let frame = encode_relay_request(Ipv4Addr::new(10, 77, 0, 1), 1, 0, &payload).unwrap();
        assert_eq!(frame.len(), 4 + MAX_FRAME_TOTAL_LEN);
        let (_, body) = parse_frame(&frame).unwrap();
        assert_eq!(
            decode_relay_request_body(body).unwrap().payload.len(),
            MAX_RELAY_WIRE_PAYLOAD
        );
    }

    #[test]
    fn frame_parser() {
        let frame = encode_frame(0x7f, b"abc");
        assert_eq!(parse_frame(&frame).unwrap(), (0x7f, &b"abc"[..]));
        assert!(parse_frame(&frame[..4]).is_err());
        let mut short = frame.clone();
        short[0] = 0;
        assert!(parse_frame(&short).is_err());
        let mut long = frame.clone();
        long[0] = 200;
        assert!(parse_frame(&long).is_err());
    }
}
