//! C ABI for the Galaxy Together native QUIC client (`galaxy_client.dll` on
//! Windows). The exported functions are exactly those listed in section 5 of
//! `docs/SERVER_DESIGN.md`.
//!
//! Design notes:
//! * Every entry point is wrapped in `catch_unwind`; panics never cross FFI and
//!   are reported as `-99` (internal).
//! * Strings are UTF-8, NUL-terminated. Invalid UTF-8 / NUL-less pointers are
//!   treated as `-1`.
//! * JSON output functions: on success `*out_len` is the UTF-8 length excluding
//!   the terminator. When the buffer is too small they return `-8` without
//!   writing partial JSON and set `*out_len` to the required capacity
//!   (including the NUL). `out_len` may be null, in which case a small buffer
//!   just yields `-8`.
//! * `galaxy_client_request` returns an owned buffer that must be released with
//!   `galaxy_client_free_bytes` (the `len` argument is accepted for C
//!   compatibility; the allocation is tracked internally, so a mismatched len
//!   cannot corrupt the heap).
//! * Each handle owns a one-worker Tokio runtime so server-pushed relay
//!   requests continue to be read while the C# main thread pumps
//!   `galaxy_client_poll_request` without other blocking calls.
//! * Control-plane calls (connect/create/join/publish/refresh/leave/list/
//!   disconnect) are serialised per handle by a mutex. `request` may be called
//!   concurrently from worker threads.

use std::collections::HashMap;
use std::ffi::CStr;
use std::net::Ipv4Addr;
use std::os::raw::{c_char, c_int};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use client_lib::{
    ClientError, ConnectTarget, GalaxyClient as LibClient, RefreshResult, StatsCounters,
};
use galaxy_proto::{ErrorCode, RoomInfo, SeatCode, MAX_RELAY_DECOMPRESSED};
use serde::Deserialize;

// C ABI error codes (from docs/SERVER_DESIGN.md section 5).
const ERR_ARG: c_int = -1;
const ERR_NOT_CONNECTED: c_int = -2;
const ERR_TIMEOUT: c_int = -3;
const ERR_NETWORK: c_int = -4;
const ERR_REJECTED: c_int = -5;
const ERR_NOT_IN_ROOM: c_int = -6;
const ERR_BUSY: c_int = -7;
const ERR_BUFFER: c_int = -8;
const ERR_TOO_LARGE: c_int = -9;
const ERR_CLOSED: c_int = -10;
const ERR_INTERNAL: c_int = -99;

/// Opaque handle exposed to C.
pub struct GalaxyClient {
    runtime: tokio::runtime::Runtime,
    /// Serialises control-plane calls and connect/disconnect.
    control_lock: Mutex<()>,
    client: Mutex<Option<LibClient>>,
    last_error: Mutex<String>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(_) => fallback,
    }
}

impl GalaxyClient {
    fn set_error(&self, msg: impl Into<String>) {
        *lock(&self.last_error) = msg.into();
    }

    fn client(&self) -> Option<LibClient> {
        lock(&self.client).clone()
    }

    fn fail(&self, err: &ClientError) -> c_int {
        self.set_error(err.to_string());
        map_error(err)
    }
}

fn map_error(err: &ClientError) -> c_int {
    match err {
        ClientError::InvalidArgument(_) => ERR_ARG,
        ClientError::NotConnected => ERR_NOT_CONNECTED,
        ClientError::Timeout => ERR_TIMEOUT,
        ClientError::PinMismatch
        | ClientError::Protocol(_)
        | ClientError::Transport(_)
        | ClientError::Compression(_) => ERR_NETWORK,
        ClientError::Server { code, .. } => match code {
            ErrorCode::ProtocolMismatch => ERR_NETWORK,
            ErrorCode::NotInRoom => ERR_NOT_IN_ROOM,
            ErrorCode::RateLimited | ErrorCode::Busy => ERR_BUSY,
            _ => ERR_REJECTED,
        },
        ClientError::RelayRejected(_) => ERR_REJECTED,
        ClientError::RelayUnavailable(_) => ERR_TIMEOUT,
        ClientError::PayloadTooLarge(_) => ERR_TOO_LARGE,
        ClientError::RelayNotFound => ERR_TIMEOUT,
        ClientError::Closed => ERR_CLOSED,
        ClientError::Internal(_) => ERR_INTERNAL,
    }
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

/// Read a C string. Returns Ok(None) for a NULL pointer.
fn cstr_opt(p: *const c_char) -> Result<Option<String>, String> {
    if p.is_null() {
        return Ok(None);
    }
    let s = unsafe { CStr::from_ptr(p) };
    s.to_str()
        .map(|v| Some(v.to_owned()))
        .map_err(|_| "string argument is not valid UTF-8".to_string())
}

fn timeout_duration(timeout_ms: c_int) -> Result<Duration, String> {
    if timeout_ms <= 0 {
        Err("timeout_ms must be positive".to_string())
    } else {
        Ok(Duration::from_millis(timeout_ms as u64))
    }
}

fn invalid(h: &GalaxyClient, msg: impl Into<String>) -> c_int {
    h.set_error(msg);
    ERR_ARG
}

unsafe fn as_bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        &[]
    } else {
        std::slice::from_raw_parts(ptr, len)
    }
}

/// Write a NUL-terminated output string.
/// Success: `*out_len = s.len()` (excluding NUL). Too small: returns -8 and
/// sets `*out_len = s.len()+1` (required capacity).
fn write_str_output(
    s: &str,
    buf: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> Result<(), c_int> {
    let required = s.len() + 1;
    let fits = !buf.is_null() && cap >= required;
    if fits {
        unsafe {
            std::ptr::copy_nonoverlapping(s.as_ptr(), buf as *mut u8, s.len());
            *buf.add(s.len()) = 0;
            if !out_len.is_null() {
                *out_len = s.len();
            }
        }
        Ok(())
    } else {
        unsafe {
            if !buf.is_null() && cap > 0 {
                *buf = 0;
            }
            if !out_len.is_null() {
                *out_len = required;
            }
        }
        Err(ERR_BUFFER)
    }
}

fn emit_json(
    h: &GalaxyClient,
    json: &str,
    buf: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> c_int {
    match write_str_output(json, buf, cap, out_len) {
        Ok(()) => 0,
        Err(code) => {
            h.set_error(format!(
                "output buffer too small: need {} bytes including terminator",
                json.len() + 1
            ));
            code
        }
    }
}

fn zero_out_len(out_len: *mut usize) {
    if !out_len.is_null() {
        unsafe {
            *out_len = 0;
        }
    }
}

/// Allocate a buffer returned from `galaxy_client_request`. Allocations are
/// tracked so `galaxy_client_free_bytes` does not have to trust the C caller's
/// length argument.
fn alloc_output_bytes(data: Vec<u8>) -> *mut u8 {
    static OUTPUTS: OnceLock<Mutex<HashMap<usize, (usize, usize)>>> = OnceLock::new();
    fn outputs() -> &'static Mutex<HashMap<usize, (usize, usize)>> {
        OUTPUTS.get_or_init(|| Mutex::new(HashMap::new()))
    }
    let mut v = data;
    if v.capacity() == 0 {
        // Guarantee a unique, non-null pointer even for empty payloads.
        v.reserve_exact(1);
    }
    let len = v.len();
    let cap = v.capacity();
    let ptr = v.as_mut_ptr();
    std::mem::forget(v);
    lock(outputs()).insert(ptr as usize, (len, cap));
    ptr
}

fn free_output_bytes(ptr: *mut u8) {
    static OUTPUTS: OnceLock<Mutex<HashMap<usize, (usize, usize)>>> = OnceLock::new();
    fn outputs() -> &'static Mutex<HashMap<usize, (usize, usize)>> {
        OUTPUTS.get_or_init(|| Mutex::new(HashMap::new()))
    }
    if ptr.is_null() {
        return;
    }
    if let Some((len, cap)) = lock(outputs()).remove(&(ptr as usize)) {
        unsafe {
            drop(Vec::from_raw_parts(ptr, len, cap));
        }
    }
}

#[derive(Deserialize)]
struct SeatsJson {
    seats: Vec<SeatJson>,
}

#[derive(Deserialize)]
struct SeatJson {
    seat: u8,
    code: String,
}

fn parse_seats_json(text: &str) -> Result<Vec<SeatCode>, String> {
    let parsed: SeatsJson =
        serde_json::from_str(text).map_err(|e| format!("invalid seats_json: {e}"))?;
    Ok(parsed
        .seats
        .into_iter()
        .map(|s| SeatCode {
            seat: s.seat,
            code: s.code,
        })
        .collect())
}

fn room_json(room: &RoomInfo) -> String {
    serde_json::json!({
        "connected": true,
        "in_room": true,
        "room": room,
    })
    .to_string()
}

fn disconnected_json() -> String {
    serde_json::json!({ "connected": false, "in_room": false }).to_string()
}

// ---------------------------------------------------------------------------
// Exported C ABI
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn galaxy_client_new() -> *mut GalaxyClient {
    let result = catch_unwind(|| -> Option<*mut GalaxyClient> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("galaxy-client-io")
            .enable_all()
            .build()
            .ok()?;
        let handle = Box::new(GalaxyClient {
            runtime,
            control_lock: Mutex::new(()),
            client: Mutex::new(None),
            last_error: Mutex::new(String::new()),
        });
        Some(Box::into_raw(handle))
    });
    match result {
        Ok(Some(p)) => p,
        _ => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn galaxy_client_free(c: *mut GalaxyClient) {
    guard((), || {
        if c.is_null() {
            return;
        }
        let handle = unsafe { Box::from_raw(c) };
        let client = lock(&handle.client).take();
        if let Some(client) = client {
            client.disconnect();
        }
        // Dropping the box drops the runtime last; all tasks have been signalled
        // by the close above.
        drop(handle);
    });
}

#[no_mangle]
pub extern "C" fn galaxy_client_connect(
    c: *mut GalaxyClient,
    address: *const c_char,
    fingerprint: *const c_char,
    nickname: *const c_char,
    timeout_ms: c_int,
    out_json: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> c_int {
    guard(ERR_INTERNAL, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        let address = match cstr_opt(address) {
            Ok(Some(s)) if !s.trim().is_empty() => s,
            Ok(_) => return invalid(h, "address is required"),
            Err(e) => return invalid(h, e),
        };
        let fingerprint = match cstr_opt(fingerprint) {
            Ok(v) => v.unwrap_or_default(),
            Err(e) => return invalid(h, e),
        };
        let nickname = match cstr_opt(nickname) {
            Ok(v) => v.unwrap_or_default(),
            Err(e) => return invalid(h, e),
        };
        let timeout = match timeout_duration(timeout_ms) {
            Ok(t) => t,
            Err(e) => return invalid(h, e),
        };
        let target = match ConnectTarget::parse(&address, &fingerprint) {
            Ok(t) => t,
            Err(e) => return h.fail(&e),
        };
        let _serial = lock(&h.control_lock);
        let result = h
            .runtime
            .block_on(LibClient::connect(target, &nickname, timeout));
        match result {
            Ok(client) => {
                let (address, fingerprint) = (
                    client.address().unwrap_or_default(),
                    client.fingerprint().unwrap_or_default(),
                );
                let Some(hello) = client.server_hello() else {
                    client.disconnect();
                    h.set_error("internal error: connect succeeded without Hello data");
                    return ERR_INTERNAL;
                };
                let json = serde_json::json!({
                    "connected": true,
                    "server_name": hello.server_name,
                    "protocol": hello.protocol,
                    "build": hello.build,
                    "motd": hello.motd,
                    "max_members_per_room": hello.max_members_per_room,
                    "create_key_required": hello.create_key_required,
                    "address": address,
                    "fingerprint": fingerprint,
                })
                .to_string();
                if let Some(old) = lock(&h.client).take() {
                    old.disconnect();
                }
                *lock(&h.client) = Some(client);
                emit_json(h, &json, out_json, cap, out_len)
            }
            Err(e) => {
                zero_out_len(out_len);
                h.fail(&e)
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_disconnect(c: *mut GalaxyClient) -> c_int {
    guard(ERR_INTERNAL, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        let _serial = lock(&h.control_lock);
        if let Some(client) = h.client() {
            client.disconnect();
        }
        0
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_create_room(
    c: *mut GalaxyClient,
    name: *const c_char,
    password: *const c_char,
    max_players: c_int,
    access_key: *const c_char,
    timeout_ms: c_int,
    out_json: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> c_int {
    guard(ERR_INTERNAL, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        let name = match cstr_opt(name) {
            Ok(Some(s)) => s,
            Ok(None) => return invalid(h, "name is required"),
            Err(e) => return invalid(h, e),
        };
        let password = match cstr_opt(password) {
            Ok(v) => v.unwrap_or_default(),
            Err(e) => return invalid(h, e),
        };
        let access_key = match cstr_opt(access_key) {
            Ok(v) => v.unwrap_or_default(),
            Err(e) => return invalid(h, e),
        };
        let max_players = match u8::try_from(max_players) {
            Ok(v) => v,
            Err(_) => return invalid(h, "max_players must be in 0..=255"),
        };
        let timeout = match timeout_duration(timeout_ms) {
            Ok(t) => t,
            Err(e) => return invalid(h, e),
        };
        let _serial = lock(&h.control_lock);
        let Some(client) = h.client() else {
            h.set_error("not connected");
            return ERR_NOT_CONNECTED;
        };
        let result = h.runtime.block_on(client.create_room(
            &name,
            &password,
            max_players,
            &access_key,
            timeout,
        ));
        match result {
            Ok(room) => emit_json(h, &room_json(&room), out_json, cap, out_len),
            Err(e) => {
                zero_out_len(out_len);
                h.fail(&e)
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_join_room(
    c: *mut GalaxyClient,
    code: *const c_char,
    password: *const c_char,
    timeout_ms: c_int,
    out_json: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> c_int {
    guard(ERR_INTERNAL, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        let code = match cstr_opt(code) {
            Ok(Some(s)) if !s.trim().is_empty() => s,
            Ok(_) => return invalid(h, "code is required"),
            Err(e) => return invalid(h, e),
        };
        let password = match cstr_opt(password) {
            Ok(v) => v.unwrap_or_default(),
            Err(e) => return invalid(h, e),
        };
        let timeout = match timeout_duration(timeout_ms) {
            Ok(t) => t,
            Err(e) => return invalid(h, e),
        };
        let _serial = lock(&h.control_lock);
        let Some(client) = h.client() else {
            h.set_error("not connected");
            return ERR_NOT_CONNECTED;
        };
        let result = h
            .runtime
            .block_on(client.join_room(&code, &password, timeout));
        match result {
            Ok(room) => emit_json(h, &room_json(&room), out_json, cap, out_len),
            Err(e) => {
                zero_out_len(out_len);
                h.fail(&e)
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_list_rooms(
    c: *mut GalaxyClient,
    timeout_ms: c_int,
    out_json: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> c_int {
    guard(ERR_INTERNAL, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        let timeout = match timeout_duration(timeout_ms) {
            Ok(t) => t,
            Err(e) => return invalid(h, e),
        };
        let _serial = lock(&h.control_lock);
        let Some(client) = h.client() else {
            h.set_error("not connected");
            return ERR_NOT_CONNECTED;
        };
        match h.runtime.block_on(client.list_rooms(timeout)) {
            Ok(rooms) => {
                let json = serde_json::json!({ "rooms": rooms }).to_string();
                emit_json(h, &json, out_json, cap, out_len)
            }
            Err(e) => {
                zero_out_len(out_len);
                h.fail(&e)
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_publish_seats(
    c: *mut GalaxyClient,
    seats_json: *const c_char,
    timeout_ms: c_int,
    out_json: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> c_int {
    guard(ERR_INTERNAL, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        let seats_text = match cstr_opt(seats_json) {
            Ok(Some(s)) => s,
            Ok(None) => return invalid(h, "seats_json is required"),
            Err(e) => return invalid(h, e),
        };
        let seats = match parse_seats_json(&seats_text) {
            Ok(s) => s,
            Err(e) => return invalid(h, e),
        };
        let timeout = match timeout_duration(timeout_ms) {
            Ok(t) => t,
            Err(e) => return invalid(h, e),
        };
        let _serial = lock(&h.control_lock);
        let Some(client) = h.client() else {
            h.set_error("not connected");
            return ERR_NOT_CONNECTED;
        };
        match h.runtime.block_on(client.publish_seats(&seats, timeout)) {
            Ok(room) => emit_json(h, &room_json(&room), out_json, cap, out_len),
            Err(e) => {
                zero_out_len(out_len);
                h.fail(&e)
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_refresh(
    c: *mut GalaxyClient,
    timeout_ms: c_int,
    out_json: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> c_int {
    guard(ERR_INTERNAL, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        let timeout = match timeout_duration(timeout_ms) {
            Ok(t) => t,
            Err(e) => return invalid(h, e),
        };
        let _serial = lock(&h.control_lock);
        let json = match h.client() {
            None => disconnected_json(),
            Some(client) => match h.runtime.block_on(client.refresh(timeout)) {
                Ok(RefreshResult::Disconnected) => disconnected_json(),
                Ok(RefreshResult::Connected { in_room: false, .. }) => {
                    serde_json::json!({ "connected": true, "in_room": false }).to_string()
                }
                Ok(RefreshResult::Connected {
                    in_room: true,
                    room: Some(room),
                }) => room_json(&room),
                Ok(RefreshResult::Connected {
                    in_room: true,
                    room: None,
                }) => serde_json::json!({ "connected": true, "in_room": false }).to_string(),
                Err(e) => {
                    zero_out_len(out_len);
                    return h.fail(&e);
                }
            },
        };
        emit_json(h, &json, out_json, cap, out_len)
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_leave_room(c: *mut GalaxyClient, timeout_ms: c_int) -> c_int {
    guard(ERR_INTERNAL, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        let timeout = match timeout_duration(timeout_ms) {
            Ok(t) => t,
            Err(e) => return invalid(h, e),
        };
        let _serial = lock(&h.control_lock);
        let Some(client) = h.client() else {
            h.set_error("not connected");
            return ERR_NOT_CONNECTED;
        };
        match h.runtime.block_on(client.leave_room(timeout)) {
            Ok(()) => 0,
            Err(e) => h.fail(&e),
        }
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_request(
    c: *mut GalaxyClient,
    dest_ip: *const c_char,
    port: c_int,
    data: *const u8,
    len: usize,
    timeout_ms: c_int,
    out_data: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    guard(ERR_INTERNAL, || {
        // Always start with a well-defined "no data" result.
        if !out_data.is_null() {
            unsafe {
                *out_data = std::ptr::null_mut();
            }
        }
        if !out_len.is_null() {
            unsafe {
                *out_len = 0;
            }
        }
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        if out_data.is_null() || out_len.is_null() {
            return invalid(h, "out_data and out_len are required");
        }
        if len > MAX_RELAY_DECOMPRESSED {
            h.set_error(format!(
                "payload is {len} bytes; the decompressed relay limit is {MAX_RELAY_DECOMPRESSED} bytes"
            ));
            return ERR_TOO_LARGE;
        }
        if len > 0 && data.is_null() {
            return invalid(h, "data is null but len > 0");
        }
        let dest_ip = match cstr_opt(dest_ip) {
            Ok(Some(s)) => s,
            Ok(None) => return invalid(h, "dest_ip is required"),
            Err(e) => return invalid(h, e),
        };
        let dest = match dest_ip.trim().parse::<Ipv4Addr>() {
            Ok(ip) => ip,
            Err(_) => {
                return invalid(
                    h,
                    format!("dest_ip '{dest_ip}' is not a valid IPv4 address"),
                )
            }
        };
        if !(1..=65535).contains(&port) {
            return invalid(h, "port must be in 1..=65535");
        }
        let timeout = match timeout_duration(timeout_ms) {
            Ok(t) => t,
            Err(e) => return invalid(h, e),
        };
        let Some(client) = h.client() else {
            h.set_error("not connected");
            return ERR_NOT_CONNECTED;
        };
        let payload = unsafe { as_bytes(data, len) };
        match h
            .runtime
            .block_on(client.request(dest, port as u16, payload, timeout))
        {
            Ok(raw) => {
                let n = raw.len();
                let ptr = alloc_output_bytes(raw);
                unsafe {
                    *out_data = ptr;
                    *out_len = n;
                }
                0
            }
            Err(e) => {
                unsafe {
                    *out_data = std::ptr::null_mut();
                    *out_len = 0;
                }
                h.fail(&e)
            }
        }
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_free_bytes(ptr: *mut u8, len: usize) {
    let _ = len;
    guard((), || free_output_bytes(ptr));
}

#[no_mangle]
pub extern "C" fn galaxy_client_poll_request(
    c: *mut GalaxyClient,
    out_id: *mut u64,
    out_source_ip: *mut c_char,
    ip_cap: usize,
    out_port: *mut c_int,
    out_data: *mut u8,
    data_cap: usize,
    out_len: *mut usize,
) -> c_int {
    guard(ERR_INTERNAL, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        if out_id.is_null() || out_source_ip.is_null() || out_port.is_null() || out_len.is_null() {
            return invalid(
                h,
                "out_id, out_source_ip, out_port and out_len are required",
            );
        }
        unsafe {
            *out_id = 0;
            *out_port = 0;
            *out_len = 0;
            if !out_source_ip.is_null() && ip_cap > 0 {
                *out_source_ip = 0;
            }
        }
        let Some(client) = h.client() else {
            h.set_error("not connected");
            return ERR_NOT_CONNECTED;
        };
        if !client.is_connected() {
            h.set_error("not connected");
            return ERR_NOT_CONNECTED;
        }
        let Some(preview) = client.incoming_preview() else {
            return 0;
        };
        let ip_text = preview.source_ip.to_string();
        let ip_required = ip_text.len() + 1;
        if out_source_ip.is_null() || ip_cap < ip_required {
            h.set_error(format!(
                "source IP buffer too small: need {ip_required} bytes"
            ));
            return ERR_BUFFER;
        }
        if (preview.len > 0 && out_data.is_null()) || data_cap < preview.len {
            // Do not dequeue when the caller's buffer is too small.
            unsafe {
                *out_len = preview.len;
            }
            h.set_error(format!(
                "output buffer too small: need {} bytes (including no terminator for binary data)",
                preview.len
            ));
            return ERR_BUFFER;
        }
        let Some(req) = client.poll_incoming() else {
            // Another thread consumed it between preview and poll.
            return 0;
        };
        let data_len = req.data.len();
        if data_len > data_cap || (data_len > 0 && out_data.is_null()) {
            // Extremely unlikely (queue is only consumed by the caller); requeue
            // is not supported, so report a buffer error. The size is in out_len.
            unsafe {
                *out_len = data_len;
            }
            h.set_error(format!("output buffer too small: need {data_len} bytes"));
            return ERR_BUFFER;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                ip_text.as_ptr(),
                out_source_ip as *mut u8,
                ip_text.len(),
            );
            *out_source_ip.add(ip_text.len()) = 0;
            if data_len > 0 {
                std::ptr::copy_nonoverlapping(req.data.as_ptr(), out_data, data_len);
            }
            *out_id = req.id;
            *out_port = req.port as c_int;
            *out_len = data_len;
        }
        1
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_respond(
    c: *mut GalaxyClient,
    id: u64,
    data: *const u8,
    len: usize,
) -> c_int {
    guard(ERR_INTERNAL, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        if len > MAX_RELAY_DECOMPRESSED {
            h.set_error(format!(
                "response is {len} bytes; the decompressed relay limit is {MAX_RELAY_DECOMPRESSED} bytes"
            ));
            return ERR_TOO_LARGE;
        }
        if len > 0 && data.is_null() {
            return invalid(h, "data is null but len > 0");
        }
        let Some(client) = h.client() else {
            h.set_error("not connected");
            return ERR_NOT_CONNECTED;
        };
        let payload = unsafe { as_bytes(data, len) };
        match client.respond(id, payload) {
            Ok(()) => 0,
            Err(e) => h.fail(&e),
        }
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_stats(
    c: *mut GalaxyClient,
    out_json: *mut c_char,
    cap: usize,
    out_len: *mut usize,
) -> c_int {
    guard(ERR_INTERNAL, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return ERR_ARG;
        };
        let stats = match h.client() {
            Some(client) => client.stats(),
            None => StatsCounters::default().snapshot(false, false, 0, 0),
        };
        let json = match serde_json::to_string(&stats) {
            Ok(j) => j,
            Err(e) => {
                h.set_error(format!("could not serialize stats: {e}"));
                return ERR_INTERNAL;
            }
        };
        emit_json(h, &json, out_json, cap, out_len)
    })
}

#[no_mangle]
pub extern "C" fn galaxy_client_last_error(
    c: *mut GalaxyClient,
    buf: *mut c_char,
    cap: usize,
) -> usize {
    guard(0usize, || {
        let Some(h) = (unsafe { c.as_ref() }) else {
            return 0;
        };
        let msg = lock(&h.last_error).clone();
        let total = msg.len();
        if buf.is_null() || cap == 0 {
            return total;
        }
        let mut n = total.min(cap - 1);
        while n > 0 && !msg.is_char_boundary(n) {
            n -= 1;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(msg.as_ptr(), buf as *mut u8, n);
            *buf.add(n) = 0;
        }
        total
    })
}

// ---------------------------------------------------------------------------
// Tests (C ABI called directly from Rust; no server required here)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    fn take_json(buf: &[c_char]) -> String {
        let c = unsafe { CStr::from_ptr(buf.as_ptr()) };
        c.to_str().unwrap().to_string()
    }

    #[test]
    fn null_handles_are_rejected() {
        assert_eq!(galaxy_client_disconnect(ptr::null_mut()), ERR_ARG);
        assert_eq!(galaxy_client_leave_room(ptr::null_mut(), 1000), ERR_ARG);
        let mut out = [0 as c_char; 16];
        let mut len = 99usize;
        assert_eq!(
            galaxy_client_refresh(ptr::null_mut(), 1000, out.as_mut_ptr(), out.len(), &mut len),
            ERR_ARG
        );
        assert_eq!(
            galaxy_client_connect(
                ptr::null_mut(),
                b"127.0.0.1:1\0".as_ptr() as *const c_char,
                ptr::null(),
                ptr::null(),
                1000,
                out.as_mut_ptr(),
                out.len(),
                &mut len
            ),
            ERR_ARG
        );
        assert_eq!(
            galaxy_client_last_error(ptr::null_mut(), out.as_mut_ptr(), out.len()),
            0
        );
        galaxy_client_free(ptr::null_mut());
        galaxy_client_free_bytes(ptr::null_mut(), 0);
    }

    #[test]
    fn new_free_and_disconnected_snapshot() {
        let h = galaxy_client_new();
        assert!(!h.is_null());
        let mut out = [0 as c_char; 4096];
        let mut len = 0usize;

        // stats before connect
        assert_eq!(
            galaxy_client_stats(h, out.as_mut_ptr(), out.len(), &mut len),
            0
        );
        assert!(len > 0);
        let json: serde_json::Value = serde_json::from_str(&take_json(&out[..len + 1])).unwrap();
        assert_eq!(json["connected"], false);
        assert_eq!(json["in_room"], false);
        assert_eq!(json["raw_bytes_sent"], 0);

        // refresh before connect => disconnected JSON, not an error
        assert_eq!(
            galaxy_client_refresh(h, 1000, out.as_mut_ptr(), out.len(), &mut len),
            0
        );
        let json: serde_json::Value = serde_json::from_str(&take_json(&out[..len + 1])).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"connected": false, "in_room": false})
        );

        // operations that need a connection fail with -2
        assert_eq!(
            galaxy_client_list_rooms(h, 1000, out.as_mut_ptr(), out.len(), &mut len),
            ERR_NOT_CONNECTED
        );
        assert_eq!(
            galaxy_client_create_room(
                h,
                b"room\0".as_ptr() as *const c_char,
                b"\0".as_ptr() as *const c_char,
                4,
                b"\0".as_ptr() as *const c_char,
                1000,
                out.as_mut_ptr(),
                out.len(),
                &mut len
            ),
            ERR_NOT_CONNECTED
        );
        assert_eq!(galaxy_client_leave_room(h, 1000), ERR_NOT_CONNECTED);
        let mut d: *mut u8 = ptr::null_mut();
        let mut dl = 77usize;
        assert_eq!(
            galaxy_client_request(
                h,
                b"10.77.0.1\0".as_ptr() as *const c_char,
                39771,
                ptr::null(),
                0,
                1000,
                &mut d,
                &mut dl
            ),
            ERR_NOT_CONNECTED
        );
        assert!(d.is_null());
        assert_eq!(dl, 0);
        assert_eq!(
            galaxy_client_poll_request(
                h,
                &mut 0u64,
                out.as_mut_ptr(),
                out.len(),
                &mut 0i32,
                ptr::null_mut(),
                0,
                &mut len
            ),
            ERR_NOT_CONNECTED
        );
        assert_eq!(
            galaxy_client_respond(h, 1, b"x".as_ptr(), 1),
            ERR_NOT_CONNECTED
        );
        assert_eq!(galaxy_client_disconnect(h), 0);
        galaxy_client_free(h);
    }

    #[test]
    fn invalid_arguments_and_last_error() {
        let h = galaxy_client_new();
        let mut out = [0 as c_char; 256];
        let mut len = 123usize;

        // bad address / missing fingerprint
        let rc = galaxy_client_connect(
            h,
            b"127.0.0.1:4433\0".as_ptr() as *const c_char,
            ptr::null(),
            b"nick\0".as_ptr() as *const c_char,
            1000,
            out.as_mut_ptr(),
            out.len(),
            &mut len,
        );
        assert_eq!(rc, ERR_ARG);
        let mut ebuf = [0 as c_char; 512];
        let n = galaxy_client_last_error(h, ebuf.as_mut_ptr(), ebuf.len());
        assert!(n > 0);
        assert!(take_json(&ebuf).contains("fingerprint"));

        // invalid fingerprint text
        let rc = galaxy_client_connect(
            h,
            b"127.0.0.1:4433\0".as_ptr() as *const c_char,
            b"not-a-fingerprint\0".as_ptr() as *const c_char,
            ptr::null(),
            1000,
            out.as_mut_ptr(),
            out.len(),
            &mut len,
        );
        assert_eq!(rc, ERR_ARG);

        // invalid timeout
        let rc = galaxy_client_connect(
            h,
            b"127.0.0.1:4433\0".as_ptr() as *const c_char,
            b"0000000000000000000000000000000000000000000000000000000000000000\0".as_ptr()
                as *const c_char,
            ptr::null(),
            0,
            out.as_mut_ptr(),
            out.len(),
            &mut len,
        );
        assert_eq!(rc, ERR_ARG);

        // refresh with bad timeout
        assert_eq!(
            galaxy_client_refresh(h, -5, out.as_mut_ptr(), out.len(), &mut len),
            ERR_ARG
        );

        // request invalid dest ip
        let mut d: *mut u8 = ptr::null_mut();
        let mut dl = 0usize;
        assert_eq!(
            galaxy_client_request(
                h,
                b"not-an-ip\0".as_ptr() as *const c_char,
                1234,
                ptr::null(),
                0,
                1000,
                &mut d,
                &mut dl
            ),
            ERR_ARG
        );
        // request with oversized len is rejected before dereferencing the pointer
        assert_eq!(
            galaxy_client_request(
                h,
                b"10.77.0.1\0".as_ptr() as *const c_char,
                1234,
                b"x".as_ptr(),
                MAX_RELAY_DECOMPRESSED + 1,
                1000,
                &mut d,
                &mut dl
            ),
            ERR_TOO_LARGE
        );
        // respond with oversized len
        assert_eq!(
            galaxy_client_respond(h, 1, b"x".as_ptr(), MAX_RELAY_DECOMPRESSED + 1),
            ERR_TOO_LARGE
        );
        // publish_seats with bad JSON => -1
        assert_eq!(
            galaxy_client_publish_seats(
                h,
                b"{bad json\0".as_ptr() as *const c_char,
                1000,
                out.as_mut_ptr(),
                out.len(),
                &mut len
            ),
            ERR_ARG
        );
        galaxy_client_free(h);
    }

    #[test]
    fn buffer_too_small_reports_required_size_and_does_not_overrun() {
        let h = galaxy_client_new();
        // refresh while disconnected needs more than 4 bytes
        let mut small = [0x7f as c_char; 4];
        let mut len = 0usize;
        let rc = galaxy_client_refresh(h, 1000, small.as_mut_ptr(), small.len(), &mut len);
        assert_eq!(rc, ERR_BUFFER);
        let expected = disconnected_json().len() + 1;
        assert_eq!(len, expected);
        // first byte cleared, no partial JSON, no overrun
        assert_eq!(small[0], 0);
        assert_eq!(small[3], 0x7f);
        let n = galaxy_client_last_error(h, ptr::null_mut(), 0);
        assert!(n > 0);
        // Retry with exact capacity succeeds.
        let mut exact = vec![0 as c_char; expected];
        let rc = galaxy_client_refresh(h, 1000, exact.as_mut_ptr(), exact.len(), &mut len);
        assert_eq!(rc, 0);
        assert_eq!(len, expected - 1);
        assert_eq!(take_json(&exact), disconnected_json());
        galaxy_client_free(h);
    }

    #[test]
    fn output_allocation_roundtrip_and_double_free() {
        let data = vec![1u8, 2, 3, 4, 5];
        let ptr = alloc_output_bytes(data.clone());
        assert!(!ptr.is_null());
        let slice = unsafe { std::slice::from_raw_parts(ptr, data.len()) };
        assert_eq!(slice, &data[..]);
        free_output_bytes(ptr);
        // Double free is ignored (pointer no longer tracked).
        free_output_bytes(ptr);
        // Empty payload still yields a unique non-null pointer.
        let p1 = alloc_output_bytes(Vec::new());
        let p2 = alloc_output_bytes(Vec::new());
        assert!(!p1.is_null() && !p2.is_null() && p1 != p2);
        free_output_bytes(p1);
        free_output_bytes(p2);
    }

    #[test]
    fn seats_json_parsing() {
        let seats =
            parse_seats_json(r#"{"seats":[{"seat":2,"code":"2-abc"},{"seat":3,"code":"3-def"}]}"#)
                .unwrap();
        assert_eq!(
            seats,
            vec![
                SeatCode {
                    seat: 2,
                    code: "2-abc".into()
                },
                SeatCode {
                    seat: 3,
                    code: "3-def".into()
                }
            ]
        );
        assert!(parse_seats_json(r#"{"seats":[]}"#).unwrap().is_empty());
        assert!(parse_seats_json(r#"{"seats":[{"seat":300,"code":"x"}]}"#).is_err());
        assert!(parse_seats_json(r#"{"seat":2}"#).is_err());
        assert!(parse_seats_json("not json").is_err());
        assert!(parse_seats_json(r#"{"seats":[{"seat":2,"code":123}]}"#).is_err());
    }

    #[test]
    fn last_error_truncates_on_char_boundary() {
        let h = galaxy_client_new();
        unsafe { (&*h).set_error("héllo wörld") };
        let full_len = "héllo wörld".len();
        let mut buf = [0 as c_char; 3];
        let n = galaxy_client_last_error(h, buf.as_mut_ptr(), buf.len());
        assert_eq!(n, full_len);
        let s = take_json(&buf);
        assert_eq!(s, "h");
        // Buffer of 0 / NULL only reports the length.
        assert_eq!(galaxy_client_last_error(h, ptr::null_mut(), 0), full_len);
        let mut big = [0 as c_char; 64];
        assert_eq!(
            galaxy_client_last_error(h, big.as_mut_ptr(), big.len()),
            full_len
        );
        assert_eq!(take_json(&big), "héllo wörld");
        galaxy_client_free(h);
    }

    #[test]
    fn error_mapping_matches_design_codes() {
        assert_eq!(map_error(&ClientError::InvalidArgument("x".into())), -1);
        assert_eq!(map_error(&ClientError::NotConnected), -2);
        assert_eq!(map_error(&ClientError::Timeout), -3);
        assert_eq!(map_error(&ClientError::PinMismatch), -4);
        assert_eq!(map_error(&ClientError::Transport("x".into())), -4);
        assert_eq!(map_error(&ClientError::Protocol("x".into())), -4);
        assert_eq!(
            map_error(&ClientError::Server {
                code: ErrorCode::Unauthorized,
                message: "x".into()
            }),
            -5
        );
        assert_eq!(
            map_error(&ClientError::Server {
                code: ErrorCode::InvalidCredentials,
                message: "x".into()
            }),
            -5
        );
        assert_eq!(
            map_error(&ClientError::Server {
                code: ErrorCode::Full,
                message: "x".into()
            }),
            -5
        );
        assert_eq!(
            map_error(&ClientError::Server {
                code: ErrorCode::NotInRoom,
                message: "x".into()
            }),
            -6
        );
        assert_eq!(
            map_error(&ClientError::Server {
                code: ErrorCode::RateLimited,
                message: "x".into()
            }),
            -7
        );
        assert_eq!(
            map_error(&ClientError::Server {
                code: ErrorCode::Busy,
                message: "x".into()
            }),
            -7
        );
        assert_eq!(
            map_error(&ClientError::Server {
                code: ErrorCode::ProtocolMismatch,
                message: "x".into()
            }),
            -4
        );
        assert_eq!(map_error(&ClientError::RelayRejected("x".into())), -5);
        assert_eq!(map_error(&ClientError::PayloadTooLarge("x".into())), -9);
        assert_eq!(map_error(&ClientError::Closed), -10);
        assert_eq!(map_error(&ClientError::Internal("x".into())), -99);
        assert_eq!(map_error(&ClientError::RelayNotFound), -3);
    }
}
