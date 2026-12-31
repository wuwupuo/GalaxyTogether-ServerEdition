//! End-to-end integration tests.
//!
//! Each test spawns the real `galaxy-server` binary (UDP on an ephemeral
//! 127.0.0.1 port) and talks to it with `galaxy-client`. One test also drives
//! the C ABI in `galaxy-client-ffi` directly (linked as an rlib under the
//! `ffi` alias) so the exact code shipped in galaxy_client.dll is exercised.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::net::SocketAddr;
use std::os::raw::c_char;
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::time::{Duration, Instant};

use galaxy_client::{ClientError, ConnectTarget, GalaxyClient, IncomingRequest, RefreshResult};
use galaxy_proto::{ErrorCode, SeatCode};
use serde_json::{json, Value};
use tempfile::TempDir;

const T: Duration = Duration::from_secs(6);

// ---------------------------------------------------------------------------
// Server process harness
// ---------------------------------------------------------------------------

struct TestServer {
    child: Child,
    dir: TempDir,
    connection_string: String,
    host: String,
    port: u16,
    fingerprint: String,
}

impl TestServer {
    fn start(config: Option<Value>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_galaxy-server"));
        cmd.arg("--listen").arg("127.0.0.1:0");
        cmd.arg("--data-dir").arg(&data_dir);
        if let Some(cfg) = config {
            let cfg_path = dir.path().join("config.json");
            std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
            cmd.arg("--config").arg(&cfg_path);
        }
        cmd.env("RUST_LOG", "info");
        let log_path = dir.path().join("server.log");
        let log = File::create(&log_path).expect("server log");
        cmd.stdout(Stdio::from(log.try_clone().unwrap()));
        cmd.stderr(Stdio::from(log));
        let mut child = cmd.spawn().expect("spawn galaxy-server");
        let info_path = data_dir.join("server.info");
        let deadline = Instant::now() + Duration::from_secs(25);
        let info = loop {
            if let Ok(text) = std::fs::read_to_string(&info_path) {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    break v;
                }
            }
            if let Ok(Some(status)) = child.try_wait() {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                panic!(
                    "server exited before writing server.info: {status}\n--- server log ---\n{log}"
                );
            }
            if Instant::now() > deadline {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                let _ = child.kill();
                panic!("server did not write server.info in time\n--- server log ---\n{log}");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let connection_string = info["connection_string"]
            .as_str()
            .expect("connection_string")
            .to_string();
        let host = info["host"].as_str().expect("host").to_string();
        let port = info["port"].as_u64().expect("port") as u16;
        let fingerprint = info["fingerprint"]
            .as_str()
            .expect("fingerprint")
            .to_string();
        assert_eq!(info["alpn"], "galaxy-together/1");
        assert_eq!(info["protocol"], 1);
        assert_eq!(info["build"], 766861);
        assert!(info["bound_addr"]
            .as_str()
            .unwrap()
            .starts_with("127.0.0.1:"));
        Self {
            child,
            dir,
            connection_string,
            host,
            port,
            fingerprint,
        }
    }

    fn target(&self) -> ConnectTarget {
        ConnectTarget::parse(&self.connection_string, "").expect("parse connection string")
    }

    fn target_with_fingerprint(&self, fp: &str) -> ConnectTarget {
        ConnectTarget::parse(&self.connection_string, fp).expect("parse target with override")
    }

    fn socket_addr(&self) -> SocketAddr {
        format!("{}:{}", self.host, self.port)
            .parse()
            .expect("socket addr")
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("server.log")).unwrap_or_default()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn connect(server: &TestServer, nickname: &str) -> GalaxyClient {
    GalaxyClient::connect(server.target(), nickname, T)
        .await
        .unwrap_or_else(|e| {
            panic!(
                "connect failed: {e}\n--- server log ---\n{}",
                server.log_text()
            )
        })
}

async fn wait_incoming(client: &GalaxyClient, within: Duration) -> IncomingRequest {
    let deadline = Instant::now() + within;
    loop {
        if let Some(req) = client.poll_incoming() {
            return req;
        }
        if Instant::now() >= deadline {
            panic!("no inbound relay request arrived within {within:?}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn publish_host_seats(max_players: u8) -> Vec<SeatCode> {
    (2..=max_players)
        .map(|seat| SeatCode {
            seat,
            code: format!("{seat}-seat-code-for-tests"),
        })
        .collect()
}

/// Host creates a room, publishes seats, guest joins. Returns (host, guest, room, guest_room).
async fn host_and_guest(
    server: &TestServer,
    max_players: u8,
) -> (
    GalaxyClient,
    GalaxyClient,
    galaxy_proto::RoomInfo,
    galaxy_proto::RoomInfo,
) {
    let host = connect(server, "Host").await;
    let room = host
        .create_room("Test Room", "", max_players, "", T)
        .await
        .expect("create room");
    assert_eq!(room.my_seat, 1);
    assert_eq!(room.my_ip, "10.77.0.1");
    assert_eq!(room.host_ip, "10.77.0.1");
    assert_eq!(room.my_seat_code, "");
    assert!(!room.seats_ready);
    let published = host
        .publish_seats(&publish_host_seats(max_players), T)
        .await
        .expect("publish seats");
    assert!(published.seats_ready);
    let guest = connect(server, "Guest").await;
    let guest_room = guest
        .join_room(&room.room_code, "", T)
        .await
        .expect("guest join");
    assert_eq!(guest_room.my_seat, 2);
    assert_eq!(guest_room.my_ip, "10.77.0.2");
    assert_eq!(guest_room.my_seat_code, "2-seat-code-for-tests");
    assert!(guest_room.seats_ready);
    (host, guest, room, guest_room)
}

// ---------------------------------------------------------------------------
// 1. connect + Hello (+ ping, list, refresh)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn connect_hello_ping_list_refresh() {
    let server = TestServer::start(None);
    let client = connect(&server, "Alice").await;
    assert!(client.is_connected());
    assert!(!client.in_room());

    let hello = client.server_hello().expect("hello");
    assert_eq!(hello.protocol, 1);
    assert_eq!(hello.build, 766861);
    assert_eq!(hello.server_name, "Galaxy Together Server");
    assert_eq!(hello.max_members_per_room, 8);
    assert!(!hello.create_key_required);
    assert!(hello.motd.contains("Galaxy"));
    assert_eq!(
        client.address().as_deref(),
        Some(format!("127.0.0.1:{}", server.port).as_str())
    );
    assert_eq!(
        client.fingerprint().as_deref(),
        Some(server.fingerprint.as_str())
    );
    // The connection string fingerprint matches server.info and the pinned target.
    assert_eq!(server.fingerprint.len(), 64);
    assert!(server.connection_string.ends_with(&server.fingerprint));

    client.ping(0x1122_3344_5566_7788, T).await.expect("ping");
    client.ping(0, T).await.expect("ping zero nonce");

    let rooms = client.list_rooms(T).await.expect("list rooms");
    assert!(rooms.is_empty());

    match client.refresh(T).await.expect("refresh") {
        RefreshResult::Connected { in_room: false, .. } => {}
        other => panic!("expected connected but not in room, got {other:?}"),
    }
    // Not in a room yet: operations that need membership are rejected.
    match client.room_status(T).await {
        Err(ClientError::Server {
            code: ErrorCode::NotInRoom,
            ..
        }) => {}
        other => panic!("expected NotInRoom, got {other:?}"),
    }
    match client.leave_room(T).await {
        Err(ClientError::Server {
            code: ErrorCode::NotInRoom,
            ..
        }) => {}
        other => panic!("expected NotInRoom, got {other:?}"),
    }
    // use idempotent disconnect
    client.disconnect();
    assert!(!client.is_connected());
    let stats = client.stats();
    assert!(!stats.connected);
    assert!(stats.control_rpcs >= 5);
}

// ---------------------------------------------------------------------------
// 2. create / list / publish / join / relay both directions
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_list_publish_join_and_relay_both_directions() {
    let server = TestServer::start(None);
    let host = connect(&server, "HostNick").await;
    let created = host
        .create_room("Relay Room", "", 4, "", T)
        .await
        .expect("create");
    assert_eq!(created.room_name, "Relay Room");
    assert_eq!(created.max_players, 4);
    assert_eq!(created.room_code.len(), 11);
    assert!(created.room_code.as_bytes()[..2]
        .iter()
        .all(|c| c.is_ascii_uppercase()));
    assert!(created.room_code.as_bytes()[2..]
        .iter()
        .all(|c| c.is_ascii_digit()));
    assert_eq!(created.my_seat, 1);
    assert!(!created.seats_ready);
    assert_eq!(created.members.len(), 1);
    assert!(created.members[0].host);
    assert_eq!(created.members[0].nickname, "HostNick");
    assert_eq!(created.members[0].ip, "10.77.0.1");

    // list before seats are published
    let rooms = host.list_rooms(T).await.expect("list");
    assert_eq!(rooms.len(), 1);
    assert_eq!(rooms[0].room_code, created.room_code);
    assert_eq!(rooms[0].name, "Relay Room");
    assert_eq!(rooms[0].host, "HostNick");
    assert_eq!(rooms[0].players, 1);
    assert_eq!(rooms[0].max_players, 4);
    assert!(!rooms[0].has_password);
    assert!(!rooms[0].seats_ready);

    // creating a second room on the same connection is rejected
    match host.create_room("Second", "", 2, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::AlreadyInRoom,
            ..
        }) => {}
        other => panic!("expected AlreadyInRoom, got {other:?}"),
    }

    // publish (order deliberately shuffled: server must accept any order)
    let mut seats = publish_host_seats(4);
    seats.reverse();
    let published = host.publish_seats(&seats, T).await.expect("publish");
    assert!(published.seats_ready);
    assert_eq!(published.my_seat, 1);
    assert_eq!(published.my_seat_code, "");
    assert_eq!(published.members.len(), 1);

    let rooms = host.list_rooms(T).await.expect("list");
    assert!(rooms[0].seats_ready);

    let guest = connect(&server, "GuestNick").await;
    // joining also accepts lower-case codes and surrounding whitespace/hyphens
    let typed_code = format!(" {} ", created.room_code.to_lowercase());
    let joined = guest.join_room(&typed_code, "", T).await.expect("join");
    assert_eq!(joined.room_code, created.room_code);
    assert_eq!(joined.my_seat, 2);
    assert_eq!(joined.my_ip, "10.77.0.2");
    assert_eq!(joined.my_seat_code, "2-seat-code-for-tests");
    assert_eq!(joined.host_ip, "10.77.0.1");
    assert!(joined.seats_ready);
    assert_eq!(joined.members.len(), 2);
    assert_eq!(joined.members[0].seat, 1);
    assert_eq!(joined.members[0].nickname, "HostNick");
    assert!(joined.members[0].host);
    assert_eq!(joined.members[1].seat, 2);
    assert_eq!(joined.members[1].nickname, "GuestNick");
    assert_eq!(joined.members[1].ip, "10.77.0.2");
    assert!(!joined.members[1].host);

    // host sees the guest via refresh; a second create/join is AlreadyInRoom
    let host_room = host.room_status(T).await.expect("status");
    assert_eq!(host_room.members.len(), 2);
    match guest.join_room(&created.room_code, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::AlreadyInRoom,
            ..
        }) => {}
        other => panic!("expected AlreadyInRoom, got {other:?}"),
    }

    let rooms = guest.list_rooms(T).await.expect("list");
    assert_eq!(rooms[0].players, 2);

    // --- guest -> host relay ---
    let request_payload = b"GSR1 guest request envelope bytes".to_vec();
    let response_payload = b"GSP1 host response envelope bytes".to_vec();
    let host_side = host.clone();
    let expected_req = request_payload.clone();
    let expected_resp = response_payload.clone();
    let responder = tokio::spawn(async move {
        let incoming = wait_incoming(&host_side, T).await;
        assert_eq!(incoming.source_ip.to_string(), "10.77.0.2");
        assert_eq!(incoming.port, 39771);
        assert_eq!(incoming.data, expected_req);
        host_side
            .respond(incoming.id, &expected_resp)
            .expect("respond");
    });
    let got = guest
        .request("10.77.0.1".parse().unwrap(), 39771, &request_payload, T)
        .await
        .expect("guest->host relay");
    assert_eq!(got, response_payload);
    responder.await.expect("host responder task");

    // --- host -> guest relay ---
    let guest_side = guest.clone();
    let guest_responder = tokio::spawn(async move {
        let incoming = wait_incoming(&guest_side, T).await;
        assert_eq!(incoming.source_ip.to_string(), "10.77.0.1");
        assert_eq!(incoming.port, 40000);
        assert_eq!(incoming.data, b"host asks guest".to_vec());
        guest_side
            .respond(incoming.id, b"guest answers host")
            .expect("respond");
    });
    let got = host
        .request("10.77.0.2".parse().unwrap(), 40000, b"host asks guest", T)
        .await
        .expect("host->guest relay");
    assert_eq!(got, b"guest answers host");
    guest_responder.await.expect("guest responder task");

    // --- a third guest gets seat 3, not the departed seat ---
    let guest2 = connect(&server, "Third").await;
    let joined2 = guest2
        .join_room(&created.room_code, "", T)
        .await
        .expect("third join");
    assert_eq!(joined2.my_seat, 3);
    assert_eq!(joined2.my_seat_code, "3-seat-code-for-tests");
    assert_eq!(joined2.members.len(), 3);
    assert_eq!(joined2.members[2].seat, 3);

    // --- guest leaves: seat is never reused, room stays open ---
    guest2.leave_room(T).await.expect("guest leave");
    match guest2.room_status(T).await {
        Err(ClientError::Server {
            code: ErrorCode::NotInRoom,
            ..
        }) => {}
        other => panic!("expected NotInRoom after leave, got {other:?}"),
    }
    // host still in room, now 2 members (seat 3 not shown, seat 2 still present)
    let after_leave = host.room_status(T).await.expect("status after leave");
    assert_eq!(after_leave.members.len(), 2);
    // The freed seat 3 cannot be taken by a new guest: the next guest gets seat 4.
    let guest3 = connect(&server, "Fourth").await;
    let joined3 = guest3
        .join_room(&created.room_code, "", T)
        .await
        .expect("fourth join");
    assert_eq!(joined3.my_seat, 4, "departed seat 3 must not be reused");
    assert_eq!(joined3.my_seat_code, "4-seat-code-for-tests");

    // room is now full for a fifth guest
    let guest4 = connect(&server, "Fifth").await;
    match guest4.join_room(&created.room_code, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::Full,
            ..
        }) => {}
        other => panic!("expected Full, got {other:?}"),
    }

    // --- active members: host + seat 2 + seat 4 (seat 3's guest left) ---
    let rooms = host.list_rooms(T).await.expect("list");
    assert_eq!(rooms[0].players, 3);
    assert!(rooms[0].seats_ready);
}

// ---------------------------------------------------------------------------
// 3. auth: incorrect password / wrong code; Argon2 room passwords
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn join_bad_credentials_fail_and_correct_ones_succeed() {
    let server = TestServer::start(None);
    let host = connect(&server, "Host").await;
    let room = host
        .create_room("Locked Room", "correct horse battery staple", 4, "", T)
        .await
        .expect("create password room");
    host.publish_seats(&publish_host_seats(4), T)
        .await
        .expect("publish");
    let rooms = host.list_rooms(T).await.expect("list");
    assert!(rooms[0].has_password);

    let guest = connect(&server, "Guest").await;
    // Unknown room code (valid format) -> generic InvalidCredentials (no existence leak).
    let err = guest
        .join_room("ZZZZZZZZ", "whatever", T)
        .await
        .unwrap_err();
    match &err {
        ClientError::Server {
            code: ErrorCode::InvalidCredentials,
            message,
        } => {
            assert_eq!(message, "invalid room code or password");
        }
        other => panic!("expected InvalidCredentials, got {other:?}"),
    }
    // Correct room code, wrong password -> same generic error.
    let err = guest
        .join_room(&room.room_code, "wrong password", T)
        .await
        .unwrap_err();
    match &err {
        ClientError::Server {
            code: ErrorCode::InvalidCredentials,
            message,
        } => {
            assert_eq!(message, "invalid room code or password");
        }
        other => panic!("expected InvalidCredentials, got {other:?}"),
    }
    // Empty password is also wrong for a protected room.
    match guest.join_room(&room.room_code, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::InvalidCredentials,
            ..
        }) => {}
        other => panic!("expected InvalidCredentials for empty password, got {other:?}"),
    }
    // Two failures so far? Three now. Default threshold is 5, so correct creds still work.
    let joined = guest
        .join_room(
            &room.room_code.to_lowercase(),
            "correct horse battery staple",
            T,
        )
        .await
        .expect("correct password join");
    assert_eq!(joined.my_seat, 2);
    assert_eq!(joined.my_seat_code, "2-seat-code-for-tests");

    // Success cleared the failure counter; another guest can fail once then succeed.
    let guest2 = connect(&server, "Guest2").await;
    match guest2.join_room(&room.room_code, "nope", T).await {
        Err(ClientError::Server {
            code: ErrorCode::InvalidCredentials,
            ..
        }) => {}
        other => panic!("expected InvalidCredentials, got {other:?}"),
    }
    let joined2 = guest2
        .join_room(&room.room_code, "correct horse battery staple", T)
        .await
        .expect("second guest correct join");
    assert_eq!(joined2.my_seat, 3);

    // A guest in a room cannot join another one.
    match guest.join_room("ZZZZZZZZ", "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::AlreadyInRoom,
            ..
        }) => {}
        other => panic!("expected AlreadyInRoom, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 4. auth failures trigger a temporary ban (and optional create_key)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn auth_failures_trigger_temporary_ban_and_create_key_is_required() {
    let server = TestServer::start(Some(json!({
        "create_key": "letmein-server-key",
        "auth_failures_before_ban": 3,
        "auth_failure_window_secs": 60,
        "auth_ban_secs": 60
    })));
    let client = connect(&server, "Attempts").await;
    let hello = client.server_hello().unwrap();
    assert!(
        hello.create_key_required,
        "Hello must expose create_key_required"
    );

    // Wrong access key: two Unauthorized, the third reaches the threshold -> Banned.
    for attempt in 1..=2 {
        match client.create_room("Room", "", 4, "wrong-key", T).await {
            Err(ClientError::Server {
                code: ErrorCode::Unauthorized,
                ..
            }) => {}
            other => panic!("attempt {attempt}: expected Unauthorized, got {other:?}"),
        }
    }
    match client.create_room("Room", "", 4, "wrong-key", T).await {
        Err(ClientError::Server {
            code: ErrorCode::Banned,
            ..
        }) => {}
        other => panic!("third failure should ban, got {other:?}"),
    }
    // While banned even the correct key / a join is refused.
    match client
        .create_room("Room", "", 4, "letmein-server-key", T)
        .await
    {
        Err(ClientError::Server {
            code: ErrorCode::Banned,
            ..
        }) => {}
        other => panic!("expected Banned for correct key while banned, got {other:?}"),
    }
    match client.join_room("AB123456789", "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::Banned,
            ..
        }) => {}
        other => panic!("expected Banned for join while banned, got {other:?}"),
    }
    // Another connection from the same IP is banned too (ban is per IP).
    let other = connect(&server, "Other").await;
    match other
        .create_room("Room2", "", 4, "letmein-server-key", T)
        .await
    {
        Err(ClientError::Server {
            code: ErrorCode::Banned,
            ..
        }) => {}
        other => panic!("expected Banned for second connection, got {other:?}"),
    }
}

#[tokio::test]
async fn create_key_can_be_empty_for_local_testing() {
    let server = TestServer::start(None);
    let client = connect(&server, "Open").await;
    assert!(!client.server_hello().unwrap().create_key_required);
    let room = client
        .create_room("Open Room", "", 2, "", T)
        .await
        .expect("open create");
    assert_eq!(room.my_seat, 1);
    // Any access_key value is ignored when the server has no create_key.
    let client2 = connect(&server, "Open2").await;
    let room2 = client2
        .create_room("Open Room 2", "", 2, "ignored-key", T)
        .await
        .expect("open create 2");
    assert_eq!(room2.my_seat, 1);
    assert_ne!(room.room_code, room2.room_code);
}

// ---------------------------------------------------------------------------
// 5. seats not ready / room full / host-only publishing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn seats_not_ready_room_full_and_publish_permissions() {
    let server = TestServer::start(None);
    let host = connect(&server, "Host").await;
    let room = host
        .create_room("Small", "", 2, "", T)
        .await
        .expect("create 2p");
    let guest = connect(&server, "Guest").await;

    // No seat codes yet.
    match guest.join_room(&room.room_code, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::SeatsNotReady,
            ..
        }) => {}
        other => panic!("expected SeatsNotReady, got {other:?}"),
    }
    // Not in a room -> NotInRoom for publish/status.
    match guest
        .publish_seats(
            &[SeatCode {
                seat: 2,
                code: "2-x".into(),
            }],
            T,
        )
        .await
    {
        Err(ClientError::Server {
            code: ErrorCode::NotInRoom,
            ..
        }) => {}
        other => panic!("expected NotInRoom, got {other:?}"),
    }

    // Invalid publish sets: wrong seats / missing seats / bad code length.
    let invalid_sets: Vec<Vec<SeatCode>> = vec![
        vec![SeatCode {
            seat: 3,
            code: "3-seat-code".into(),
        }],
        vec![],
        vec![SeatCode {
            seat: 2,
            code: "x".into(),
        }],
        vec![SeatCode {
            seat: 2,
            code: "has space".into(),
        }],
        vec![
            SeatCode {
                seat: 2,
                code: "2-valid-code".into(),
            },
            SeatCode {
                seat: 2,
                code: "2-dup".into(),
            },
        ],
    ];
    for bad in invalid_sets {
        match host.publish_seats(&bad, T).await {
            Err(ClientError::Server {
                code: ErrorCode::SeatsInvalid,
                ..
            }) => {}
            other => panic!("expected SeatsInvalid for {bad:?}, got {other:?}"),
        }
    }
    // Still not ready after invalid publishes.
    match guest.join_room(&room.room_code, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::SeatsNotReady,
            ..
        }) => {}
        other => panic!("expected SeatsNotReady, got {other:?}"),
    }

    // Valid publish for a 2-player room: only seat 2.
    let published = host
        .publish_seats(
            &[SeatCode {
                seat: 2,
                code: "2-only-seat".into(),
            }],
            T,
        )
        .await
        .expect("publish one seat");
    assert!(published.seats_ready);

    // Non-host cannot publish.
    let joined = guest
        .join_room(&room.room_code, "", T)
        .await
        .expect("guest join");
    assert_eq!(joined.my_seat, 2);
    assert_eq!(joined.my_seat_code, "2-only-seat");
    match guest
        .publish_seats(
            &[SeatCode {
                seat: 2,
                code: "2-other-code".into(),
            }],
            T,
        )
        .await
    {
        Err(ClientError::Server {
            code: ErrorCode::NotHost,
            ..
        }) => {}
        other => panic!("expected NotHost, got {other:?}"),
    }
    // Host cannot silently change seat codes after a guest joined.
    match host
        .publish_seats(
            &[SeatCode {
                seat: 2,
                code: "2-new-code".into(),
            }],
            T,
        )
        .await
    {
        Err(ClientError::Server {
            code: ErrorCode::BadRequest,
            ..
        }) => {}
        other => panic!("expected BadRequest on re-publish after join, got {other:?}"),
    }
    // Room full: only one guest seat.
    let guest2 = connect(&server, "Guest2").await;
    match guest2.join_room(&room.room_code, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::Full,
            ..
        }) => {}
        other => panic!("expected Full, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 6. relay rejections: non-member, self, bad dest, oversized payload
// ---------------------------------------------------------------------------

#[tokio::test]
async fn relay_to_non_member_self_and_bad_destinations_rejected() {
    let server = TestServer::start(None);
    let (host, guest, _room, _guest_room) = host_and_guest(&server, 4).await;
    let outsider = connect(&server, "Outsider").await;

    // Self-relay.
    match guest
        .request("10.77.0.2".parse().unwrap(), 39771, b"self", T)
        .await
    {
        Err(ClientError::RelayRejected(msg)) => assert!(msg.contains("self"), "msg={msg}"),
        other => panic!("expected self rejection, got {other:?}"),
    }
    // Seat 3 has no member (no guest joined).
    match guest
        .request("10.77.0.3".parse().unwrap(), 39771, b"nobody", T)
        .await
    {
        Err(ClientError::RelayUnavailable(msg)) => {
            assert!(msg.contains("unavailable"), "msg={msg}")
        }
        other => panic!("expected target unavailable, got {other:?}"),
    }
    // Non-virtual destination IP and virtual IP with invalid seat (10.77.0.9).
    for bad_ip in [
        "10.0.0.1",
        "10.77.0.9",
        "10.77.0.0",
        "192.168.1.1",
        "127.0.0.1",
    ] {
        match guest
            .request(bad_ip.parse().unwrap(), 39771, b"bad", T)
            .await
        {
            Err(ClientError::RelayRejected(msg)) => {
                assert!(msg.contains("invalid destination"), "ip={bad_ip} msg={msg}")
            }
            other => panic!("expected invalid destination for {bad_ip}, got {other:?}"),
        }
    }
    // Port 0 is rejected by the client itself.
    match guest
        .request("10.77.0.1".parse().unwrap(), 0, b"bad-port", T)
        .await
    {
        Err(ClientError::InvalidArgument(_)) => {}
        other => panic!("expected InvalidArgument for port 0, got {other:?}"),
    }
    // A connected client that is not in any room cannot relay at all.
    match outsider
        .request("10.77.0.1".parse().unwrap(), 39771, b"hello", T)
        .await
    {
        Err(ClientError::RelayRejected(msg)) => assert!(msg.contains("not in a room"), "msg={msg}"),
        other => panic!("expected not-in-room rejection, got {other:?}"),
    }
    // The host can still reach the guest; everything above left the room intact.
    let guest_side = guest.clone();
    let responder = tokio::spawn(async move {
        let incoming = wait_incoming(&guest_side, T).await;
        guest_side.respond(incoming.id, b"still fine").unwrap();
    });
    let ok = host
        .request("10.77.0.2".parse().unwrap(), 50000, b"still there?", T)
        .await
        .expect("host->guest still works");
    assert_eq!(ok, b"still fine");
    responder.await.unwrap();

    // Client-side oversized payload is rejected before it hits the network (-9 at FFI level).
    let huge = vec![0u8; 4 * 1024 * 1024 + 1];
    match guest
        .request("10.77.0.1".parse().unwrap(), 39771, &huge, T)
        .await
    {
        Err(ClientError::PayloadTooLarge(_)) => {}
        other => panic!("expected PayloadTooLarge, got {other:?}"),
    }
    assert!(guest.stats().payloads_rejected >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_rejects_oversized_frames_on_raw_quinn_streams() {
    let server = TestServer::start(None);
    let (quic_cfg, _pin) = galaxy_client::build_client_config(server.target().fingerprint).unwrap();
    let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let conn = endpoint
        .connect_with(
            quic_cfg,
            server.socket_addr(),
            galaxy_client::SNI_SERVER_NAME,
        )
        .unwrap()
        .await
        .expect("raw QUIC handshake");

    // --- oversized relay frame: 1 MiB + 1 payload would exceed the 1 MiB wire cap.
    // The server must reject based on the header alone, without allocating the body.
    {
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let total: u32 = (1 + 11 + (1024 * 1024 + 1)) as u32;
        send.write_all(&total.to_le_bytes()).await.unwrap();
        send.write_all(&[0x10u8]).await.unwrap(); // relay request kind
        let data = tokio::time::timeout(Duration::from_secs(4), recv.read_to_end(2 * 1024 * 1024))
            .await
            .expect("timed out waiting for oversized relay rejection")
            .expect("read relay rejection");
        let (kind, body) = galaxy_proto::parse_frame(&data).expect("valid relay response frame");
        assert_eq!(kind, galaxy_proto::KIND_RELAY_RESPONSE);
        let resp = galaxy_proto::decode_relay_response_body(body).unwrap();
        assert_eq!(resp.status, 1);
        assert!(
            String::from_utf8_lossy(&resp.payload).contains("payload too large"),
            "unexpected rejection payload: {:?}",
            String::from_utf8_lossy(&resp.payload)
        );
    }

    // --- oversized control request: 16 KiB + 1 body must yield ServerMsg::Error(PayloadTooLarge).
    {
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let total: u32 = (1 + 16 * 1024 + 1) as u32;
        send.write_all(&total.to_le_bytes()).await.unwrap();
        send.write_all(&[0x01u8]).await.unwrap(); // control request kind
        let data = tokio::time::timeout(Duration::from_secs(4), recv.read_to_end(256 * 1024))
            .await
            .expect("timed out waiting for oversized control rejection")
            .expect("read control rejection");
        let (kind, body) = galaxy_proto::parse_frame(&data).expect("valid control response frame");
        assert_eq!(kind, galaxy_proto::KIND_CONTROL_RESPONSE);
        match galaxy_proto::decode_control_response_body(body).unwrap() {
            galaxy_proto::ServerMsg::Error { code, .. } => {
                assert_eq!(code, ErrorCode::PayloadTooLarge)
            }
            other => panic!("expected PayloadTooLarge control error, got {other:?}"),
        }
    }

    // --- malformed control body (valid size, garbage bincode) -> BadRequest, connection stays up.
    {
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let body = [0xffu8; 32];
        let total: u32 = (1 + body.len()) as u32;
        send.write_all(&total.to_le_bytes()).await.unwrap();
        send.write_all(&[0x01u8]).await.unwrap();
        send.write_all(&body).await.unwrap();
        send.finish().unwrap();
        let data = tokio::time::timeout(Duration::from_secs(4), recv.read_to_end(64 * 1024))
            .await
            .expect("timed out waiting for malformed control rejection")
            .expect("read malformed control response");
        let (kind, body) = galaxy_proto::parse_frame(&data).unwrap();
        assert_eq!(kind, galaxy_proto::KIND_CONTROL_RESPONSE);
        match galaxy_proto::decode_control_response_body(body).unwrap() {
            galaxy_proto::ServerMsg::Error { code, .. } => assert_eq!(code, ErrorCode::BadRequest),
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    // --- protocol/build mismatch with a well-formed Ping frame -> ProtocolMismatch.
    {
        let mismatched = galaxy_proto::ClientMsg::Ping {
            protocol: 99,
            build: 1,
            nonce: 7,
        };
        let frame = galaxy_proto::encode_control_request(&mismatched).unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(&frame).await.unwrap();
        send.finish().unwrap();
        let data = tokio::time::timeout(Duration::from_secs(4), recv.read_to_end(64 * 1024))
            .await
            .expect("timed out waiting for protocol mismatch")
            .expect("read protocol mismatch response");
        let (kind, body) = galaxy_proto::parse_frame(&data).unwrap();
        assert_eq!(kind, galaxy_proto::KIND_CONTROL_RESPONSE);
        match galaxy_proto::decode_control_response_body(body).unwrap() {
            galaxy_proto::ServerMsg::Error { code, .. } => {
                assert_eq!(code, ErrorCode::ProtocolMismatch)
            }
            other => panic!("expected ProtocolMismatch, got {other:?}"),
        }
    }

    conn.close(0u32.into(), b"done");
    endpoint.wait_idle().await;
}

// ---------------------------------------------------------------------------
// 7. relay rate limiting (message token bucket)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_flood_is_rate_limited() {
    let server = TestServer::start(Some(json!({
        "relay_message_burst": 1,
        "relay_messages_per_sec": 2.0,
        "relay_byte_burst": 100000000,
        "relay_bytes_per_sec": 10000000.0
    })));
    let (host, guest, _room, _guest_room) = host_and_guest(&server, 4).await;

    // First request fits in the burst of 1.
    let host_side = host.clone();
    let responder = tokio::spawn(async move {
        let incoming = wait_incoming(&host_side, T).await;
        host_side.respond(incoming.id, b"first-ok").unwrap();
    });
    let got = guest
        .request("10.77.0.1".parse().unwrap(), 39771, b"first", T)
        .await
        .expect("first relay within burst");
    assert_eq!(got, b"first-ok");
    responder.await.unwrap();

    // Second immediate request from the same member exceeds the message bucket.
    match guest
        .request("10.77.0.1".parse().unwrap(), 39771, b"second", T)
        .await
    {
        Err(ClientError::RelayRejected(msg)) => {
            assert!(msg.contains("rate limit"), "unexpected rejection: {msg}");
        }
        other => panic!("expected relay rate limit rejection, got {other:?}"),
    }
    // Nothing was forwarded to the host for the rejected request.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        host.poll_incoming().is_none(),
        "rate-limited request must not reach the target"
    );

    // The bucket refills at 2 messages/second; after ~0.5 s one message is
    // available again, so the next request succeeds (and the host, whose own
    // budget paid for its previous response, can answer again too).
    tokio::time::sleep(Duration::from_millis(550)).await;
    let host_side = host.clone();
    let responder = tokio::spawn(async move {
        let incoming = wait_incoming(&host_side, T).await;
        host_side.respond(incoming.id, b"refilled-ok").unwrap();
    });
    let got = guest
        .request(
            "10.77.0.1".parse().unwrap(),
            39771,
            b"third after refill",
            T,
        )
        .await
        .expect("request should succeed after tokens refill");
    assert_eq!(got, b"refilled-ok");
    responder.await.unwrap();
}

// ---------------------------------------------------------------------------
// 8. compression actually reduces large compressible payloads; stats report it
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compression_reduces_large_payloads_and_stats_reflect_it() {
    let server = TestServer::start(None);
    let (host, guest, _room, _guest_room) = host_and_guest(&server, 2).await;

    let mut request = Vec::new();
    for i in 0..2500u32 {
        request.extend_from_slice(
            format!("GSR1-compressible-request-block-{i:05}-abcdefghijklmnopqrstuvwxyz0123456789;")
                .as_bytes(),
        );
    }
    let mut response = Vec::new();
    for i in 0..3500u32 {
        response.extend_from_slice(
            format!(
                "GSP1-compressible-response-block-{i:05}-abcdefghijklmnopqrstuvwxyz0123456789;"
            )
            .as_bytes(),
        );
    }
    assert!(request.len() > 64 * 1024 && response.len() > 64 * 1024);

    // Host must receive the *decompressed* request and answer with the full response.
    let host_side = host.clone();
    let expected_request = request.clone();
    let expected_response = response.clone();
    let responder = tokio::spawn(async move {
        let incoming = wait_incoming(&host_side, T).await;
        assert_eq!(
            incoming.data, expected_request,
            "incoming relay data must be decompressed"
        );
        host_side
            .respond(incoming.id, &expected_response)
            .expect("respond");
    });
    let got = guest
        .request("10.77.0.1".parse().unwrap(), 39771, &request, T)
        .await
        .expect("compressed relay roundtrip");
    assert_eq!(got, response);
    responder.await.unwrap();

    let gs = guest.stats();
    assert_eq!(gs.requests_sent, 1);
    assert_eq!(gs.responses_received, 1);
    assert_eq!(gs.raw_bytes_sent, request.len() as u64);
    assert_eq!(gs.raw_bytes_received, response.len() as u64);
    assert_eq!(
        gs.compressed_sent, 1,
        "guest request should have been compressed"
    );
    assert_eq!(
        gs.compressed_received, 1,
        "host response should have been compressed"
    );
    assert!(
        gs.wire_bytes_sent < gs.raw_bytes_sent / 2,
        "sent wire={} raw={}",
        gs.wire_bytes_sent,
        gs.raw_bytes_sent
    );
    assert!(
        gs.wire_bytes_received < gs.raw_bytes_received / 2,
        "received wire={} raw={}",
        gs.wire_bytes_received,
        gs.raw_bytes_received
    );
    assert_eq!(gs.bytes_saved_sent, gs.raw_bytes_sent - gs.wire_bytes_sent);
    assert_eq!(
        gs.bytes_saved_received,
        gs.raw_bytes_received - gs.wire_bytes_received
    );
    assert!(gs.compression_ratio_sent < 0.5);
    assert!(gs.compression_ratio_received < 0.5);

    let hs = host.stats();
    assert_eq!(hs.requests_received, 1);
    assert_eq!(hs.responses_sent, 1);
    assert_eq!(hs.raw_bytes_received, request.len() as u64);
    assert_eq!(hs.raw_bytes_sent, response.len() as u64);
    assert_eq!(hs.compressed_received, 1);
    assert_eq!(hs.compressed_sent, 1);
    assert!(hs.wire_bytes_received < hs.raw_bytes_received / 2);
    assert!(hs.wire_bytes_sent < hs.raw_bytes_sent / 2);

    // JSON shape is serializable (what galaxy_client_stats returns).
    let json = serde_json::to_value(&gs).unwrap();
    assert_eq!(json["compressed_sent"], 1);
    assert!(json["bytes_saved_sent"].as_u64().unwrap() > 0);
}

// ---------------------------------------------------------------------------
// 9. host disconnect closes room + guest connection; explicit host leave too
// ---------------------------------------------------------------------------

#[tokio::test]
async fn host_disconnect_closes_room_and_guest_connections() {
    let server = TestServer::start(None);
    let (host, guest, room, _guest_room) = host_and_guest(&server, 4).await;
    let watcher = connect(&server, "Watcher").await;

    // Host disconnects abruptly (TCP-style close); the server must close the room
    // and every guest connection.
    host.disconnect();
    drop(host);

    let deadline = Instant::now() + Duration::from_secs(5);
    while guest.is_connected() {
        if Instant::now() >= deadline {
            panic!(
                "guest connection was not closed after host disconnect\n{}",
                server.log_text()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The guest sees itself as disconnected, not merely out of the room.
    match guest.refresh(T).await.expect("refresh after close") {
        RefreshResult::Disconnected => {}
        other => panic!("expected Disconnected refresh, got {other:?}"),
    }
    match guest
        .request("10.77.0.1".parse().unwrap(), 39771, b"anyone?", T)
        .await
    {
        Err(ClientError::Closed) | Err(ClientError::NotConnected) => {}
        other => panic!("expected Closed/NotConnected, got {other:?}"),
    }
    // The room is gone from the listing and its old code no longer works.
    let rooms = watcher.list_rooms(T).await.expect("list after host close");
    assert!(
        rooms.is_empty(),
        "room should be closed, listings: {rooms:?}"
    );
    let newcomer = connect(&server, "Newcomer").await;
    match newcomer.join_room(&room.room_code, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::InvalidCredentials,
            ..
        }) => {}
        other => panic!("expected InvalidCredentials for closed room code, got {other:?}"),
    }

    // Explicit host LeaveRoom also closes the room and guests, but the host
    // connection itself remains usable.
    let host2 = connect(&server, "Host2").await;
    let room2 = host2
        .create_room("Second", "", 2, "", T)
        .await
        .expect("create room 2");
    host2
        .publish_seats(
            &[SeatCode {
                seat: 2,
                code: "2-second-room-seat".into(),
            }],
            T,
        )
        .await
        .expect("publish");
    let guest2 = connect(&server, "Guest2").await;
    guest2
        .join_room(&room2.room_code, "", T)
        .await
        .expect("join room 2");
    host2.leave_room(T).await.expect("host leave");
    assert!(
        host2.is_connected(),
        "host connection stays up after leaving a room"
    );
    match host2.refresh(T).await.expect("host refresh") {
        RefreshResult::Connected { in_room: false, .. } => {}
        other => panic!("expected Connected/in_room=false after host leave, got {other:?}"),
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while guest2.is_connected() {
        if Instant::now() >= deadline {
            panic!("guest2 was not closed after host LeaveRoom");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Host can immediately create a new room after a host leave.
    let room3 = host2
        .create_room("Third", "", 2, "", T)
        .await
        .expect("create room 3");
    assert_ne!(room3.room_code, room2.room_code);
}

// ---------------------------------------------------------------------------
// 10. TLS certificate pinning
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tls_pin_mismatch_rejects_connection() {
    let server = TestServer::start(None);
    // Flip the first hex digit of the fingerprint.
    let mut wrong = server.fingerprint.clone();
    let first = wrong.remove(0);
    let flipped = if first == '0' { '1' } else { '0' };
    wrong.insert(0, flipped);
    assert_ne!(wrong, server.fingerprint);

    let target = server.target_with_fingerprint(&wrong);
    let result = GalaxyClient::connect(target, "Mallory", Duration::from_secs(4)).await;
    match result {
        Err(ClientError::PinMismatch) => {}
        Err(other) => panic!("expected PinMismatch, got {other}"),
        Ok(_) => {
            panic!("connection must be rejected when the certificate fingerprint does not match")
        }
    }

    // The valid fingerprint still works against the same server.
    let ok = connect(&server, "Legit").await;
    assert!(ok.is_connected());

    // Unsafe forms (no fingerprint) are rejected as invalid arguments.
    assert!(ConnectTarget::parse(&format!("127.0.0.1:{}", server.port), "").is_err());
    assert!(
        ConnectTarget::parse(&format!("galaxy://127.0.0.1:{}#{}", server.port, wrong), "").is_ok()
    );
    // Fingerprint parameter accepts colons/uppercase.
    let spaced: String = server
        .fingerprint
        .as_bytes()
        .chunks(2)
        .map(|c| std::str::from_utf8(c).unwrap().to_uppercase())
        .collect::<Vec<_>>()
        .join(":");
    let t = server.target_with_fingerprint(&spaced);
    GalaxyClient::connect(t, "Colons", Duration::from_secs(4))
        .await
        .expect("uppercase/colon fingerprint should pin correctly");
}

// ---------------------------------------------------------------------------
// 11. idle room cleanup
// ---------------------------------------------------------------------------

#[tokio::test]
async fn idle_room_is_cleaned_up_and_guest_is_disconnected() {
    let server = TestServer::start(Some(json!({
        "room_idle_timeout_secs": 1,
        "cleanup_interval_secs": 1,
        "stats_interval_secs": 0
    })));
    let (host, guest, room, _guest_room) = host_and_guest(&server, 2).await;
    // No control or relay traffic: after the idle timeout plus sweep interval the
    // room closes and its guest connection is closed; the host stays connected.
    tokio::time::sleep(Duration::from_millis(2600)).await;

    let deadline = Instant::now() + Duration::from_secs(4);
    while guest.is_connected() {
        if Instant::now() >= deadline {
            panic!(
                "idle guest connection was not closed\n{}",
                server.log_text()
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        host.is_connected(),
        "host connection survives idle room cleanup"
    );
    match host
        .refresh(T)
        .await
        .expect("host refresh after idle cleanup")
    {
        RefreshResult::Connected { in_room: false, .. } => {}
        other => panic!("expected host connected but not in room, got {other:?}"),
    }
    let rooms = host.list_rooms(T).await.expect("list");
    assert!(
        rooms.iter().all(|r| r.name != room.room_name),
        "idle room still listed"
    );
    // Host can create a fresh room afterwards.
    let room2 = host
        .create_room("After Idle", "", 2, "", T)
        .await
        .expect("create after idle cleanup");
    assert_ne!(room2.room_code, room.room_code);
}

// ---------------------------------------------------------------------------
// 12. guest disconnect cleanup: member removed, seat never reused
// ---------------------------------------------------------------------------

#[tokio::test]
async fn guest_disconnect_removes_member_but_seat_is_never_reused() {
    let (_server, host) = {
        let server = TestServer::start(None);
        let host = connect(&server, "Host").await;
        let room = host
            .create_room("Disconnect Room", "", 4, "", T)
            .await
            .unwrap();
        host.publish_seats(&publish_host_seats(4), T).await.unwrap();
        let guest = connect(&server, "Guest").await;
        let joined = guest.join_room(&room.room_code, "", T).await.unwrap();
        assert_eq!(joined.my_seat, 2);
        let guest2 = connect(&server, "Guest2").await;
        let joined2 = guest2.join_room(&room.room_code, "", T).await.unwrap();
        assert_eq!(joined2.my_seat, 3);
        let room_code = room.room_code.clone();
        // guest2 disconnects abruptly (no LeaveRoom)
        guest2.disconnect();
        drop(guest2);

        // The host eventually sees only itself and the seat-2 guest.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let info = host.room_status(T).await.unwrap();
            if info.members.len() == 2 {
                assert_eq!(info.members[0].seat, 1);
                assert_eq!(info.members[1].seat, 2);
                break;
            }
            if Instant::now() >= deadline {
                panic!("disconnected guest was not removed from the room: {info:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // A new guest skips the retired seat 3 and gets seat 4.
        let guest3 = connect(&server, "Guest3").await;
        let joined3 = guest3.join_room(&room_code, "", T).await.unwrap();
        assert_eq!(
            joined3.my_seat, 4,
            "seat 3 must not be reused after a disconnect"
        );
        assert_eq!(joined3.my_seat_code, "4-seat-code-for-tests");
        // The room is now full (host + seat 2 + seat 4 active; seat 3 retired).
        let guest4 = connect(&server, "Guest4").await;
        match guest4.join_room(&room_code, "", T).await {
            Err(ClientError::Server {
                code: ErrorCode::Full,
                ..
            }) => {}
            other => panic!("expected Full, got {other:?}"),
        }
        (server, host)
    };
    // The room remains open because the host is still connected.
    assert!(host.is_connected());
}

// ---------------------------------------------------------------------------
// 13. multiple concurrent relay requests on one connection
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_requests_are_supported() {
    let server = TestServer::start(None);
    let (host, guest, _room, _guest_room) = host_and_guest(&server, 2).await;

    const N: u32 = 8;
    let host_side = host.clone();
    let responder = tokio::spawn(async move {
        for _ in 0..N {
            let incoming = wait_incoming(&host_side, T).await;
            let text = String::from_utf8(incoming.data.clone()).expect("utf8 request");
            let idx = text
                .strip_prefix("req-")
                .expect("request prefix")
                .to_string();
            host_side
                .respond(incoming.id, format!("resp-{idx}").as_bytes())
                .expect("respond");
        }
    });

    let mut tasks = Vec::new();
    for i in 0..N {
        let guest = guest.clone();
        tasks.push(tokio::spawn(async move {
            let request = format!("req-{i}");
            let got = guest
                .request("10.77.0.1".parse().unwrap(), 39771, request.as_bytes(), T)
                .await
                .unwrap_or_else(|e| panic!("concurrent request {i} failed: {e}"));
            assert_eq!(got, format!("resp-{i}").into_bytes());
        }));
    }
    for task in tasks {
        task.await.expect("request task panicked");
    }
    responder.await.expect("responder task panicked");

    let gs = guest.stats();
    assert_eq!(gs.requests_sent, N as u64);
    assert_eq!(gs.responses_received, N as u64);
    let hs = host.stats();
    assert_eq!(hs.requests_received, N as u64);
    assert_eq!(hs.responses_sent, N as u64);
}

// ---------------------------------------------------------------------------
// 14. control-plane RPC rate limiting
// ---------------------------------------------------------------------------

#[tokio::test]
async fn control_rpc_rate_limit_triggers() {
    let server = TestServer::start(Some(json!({
        "control_burst": 2,
        "control_rate_per_sec": 0.1
    })));
    // connect consumes one control token (Hello); one is left.
    let client = connect(&server, "Chatty").await;
    client
        .ping(1, T)
        .await
        .expect("first control request within burst");
    // The bucket is now empty for the next ~10 s.
    match client.ping(2, T).await {
        Err(ClientError::Server {
            code: ErrorCode::RateLimited,
            ..
        }) => {}
        other => panic!("expected RateLimited, got {other:?}"),
    }
    match client.list_rooms(T).await {
        Err(ClientError::Server {
            code: ErrorCode::RateLimited,
            ..
        }) => {}
        other => panic!("expected RateLimited for list_rooms, got {other:?}"),
    }
    // Rate limiting does not tear down the connection; refresh (still rate-limited)
    // reports the error rather than disconnecting.
    match client.refresh(T).await {
        Err(ClientError::Server {
            code: ErrorCode::RateLimited,
            ..
        }) => {}
        other => panic!("expected RateLimited for refresh, got {other:?}"),
    }
    assert!(client.is_connected());
}

// ---------------------------------------------------------------------------
// 15. per-IP connection limit / global room & member limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn per_ip_connection_limit_rejects_extra_connections() {
    let server = TestServer::start(Some(json!({
        "max_connections_per_ip": 2,
        "connection_burst": 100,
        "connection_rate_per_sec": 100.0
    })));
    let c1 = connect(&server, "One").await;
    let c2 = connect(&server, "Two").await;
    let third = GalaxyClient::connect(server.target(), "Three", Duration::from_secs(2)).await;
    assert!(
        third.is_err(),
        "third connection from the same IP must be refused"
    );
    // Closing one connection frees the per-IP slot (server cleanup is asynchronous).
    c1.disconnect();
    drop(c1);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let attempt = GalaxyClient::connect(server.target(), "Three", Duration::from_secs(2)).await;
        if let Ok(client) = attempt {
            assert!(client.is_connected());
            break;
        }
        if Instant::now() >= deadline {
            panic!(
                "connection slot was not released after disconnect\n{}",
                server.log_text()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(c2);
}

#[tokio::test]
async fn global_room_and_member_limits_are_enforced() {
    // Global room limit (max_rooms=1) and release when the host leaves.
    let server = TestServer::start(Some(json!({ "max_rooms": 1, "max_rooms_per_ip": 5 })));
    let host1 = connect(&server, "Host1").await;
    let room1 = host1.create_room("One", "", 2, "", T).await.unwrap();
    let host2 = connect(&server, "Host2").await;
    match host2.create_room("Two", "", 2, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::Busy,
            ..
        }) => {}
        other => panic!("expected Busy at the global room limit, got {other:?}"),
    }
    host1.leave_room(T).await.unwrap();
    let room2 = host2
        .create_room("Two", "", 2, "", T)
        .await
        .expect("room slot released after host leave");
    assert_ne!(room1.room_code, room2.room_code);
    drop(host1);

    // Per-IP room limit (max_rooms_per_ip=1).
    let server = TestServer::start(Some(json!({ "max_rooms": 10, "max_rooms_per_ip": 1 })));
    let host1 = connect(&server, "Host1").await;
    let _room1 = host1.create_room("One", "", 2, "", T).await.unwrap();
    let host2 = connect(&server, "Host2").await;
    match host2.create_room("Two", "", 2, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::RateLimited,
            ..
        }) => {}
        other => panic!("expected RateLimited at the per-IP room limit, got {other:?}"),
    }
    host1.leave_room(T).await.unwrap();
    host2
        .create_room("Two", "", 2, "", T)
        .await
        .expect("per-IP room slot released");

    // Global member limit (max_total_members=2).
    let server = TestServer::start(Some(
        json!({ "max_rooms": 10, "max_members_per_room": 8, "max_total_members": 2 }),
    ));
    let host1 = connect(&server, "Host1").await;
    let room = host1
        .create_room("Two Members", "", 4, "", T)
        .await
        .unwrap();
    host1
        .publish_seats(&publish_host_seats(4), T)
        .await
        .unwrap();
    let guest = connect(&server, "Guest").await;
    let joined = guest.join_room(&room.room_code, "", T).await.unwrap();
    assert_eq!(joined.my_seat, 2);
    let guest2 = connect(&server, "Guest2").await;
    match guest2.join_room(&room.room_code, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::Busy,
            ..
        }) => {}
        other => panic!("expected Busy at the global member limit, got {other:?}"),
    }
    let host2 = connect(&server, "Host2").await;
    match host2.create_room("Another", "", 2, "", T).await {
        Err(ClientError::Server {
            code: ErrorCode::Busy,
            ..
        }) => {}
        other => panic!("expected Busy for a new room at the member limit, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 16. C ABI through galaxy_client.dll code (FFI crate)
// ---------------------------------------------------------------------------

fn cstr(s: &str) -> CString {
    CString::new(s).expect("no NUL in test string")
}

fn read_cstr_buf(buf: &[c_char]) -> String {
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

#[test]
fn ffi_end_to_end_poll_respond_request_and_buffers() {
    let server = TestServer::start(None);
    let c_string = cstr(&server.connection_string);
    let mut out = vec![0 as c_char; 64 * 1024];
    let mut out_len: usize = 0;

    // ---- host handle: connect ----
    let host = ffi::galaxy_client_new();
    assert!(!host.is_null());
    let host_nick = cstr("FFIHost");
    let rc = ffi::galaxy_client_connect(
        host,
        c_string.as_ptr(),
        ptr::null(),
        host_nick.as_ptr(),
        10_000,
        out.as_mut_ptr(),
        out.len(),
        &mut out_len,
    );
    assert_eq!(rc, 0, "connect failed: {}", read_cstr_buf(&out));
    let v: Value = serde_json::from_str(&read_cstr_buf(&out)).unwrap();
    assert_eq!(v["connected"], true);
    assert_eq!(v["server_name"], "Galaxy Together Server");
    assert_eq!(v["protocol"], 1);
    assert_eq!(v["build"], 766861);
    assert_eq!(v["max_members_per_room"], 8);
    assert_eq!(v["create_key_required"], false);
    assert_eq!(v["address"], format!("127.0.0.1:{}", server.port));
    assert_eq!(v["fingerprint"], server.fingerprint);
    assert!(v["motd"].is_string());
    assert_eq!(out_len, read_cstr_buf(&out).len());

    // ---- create room ----
    let name = cstr("FFI Room");
    let empty = cstr("");
    let rc = ffi::galaxy_client_create_room(
        host,
        name.as_ptr(),
        empty.as_ptr(),
        3,
        empty.as_ptr(),
        5000,
        out.as_mut_ptr(),
        out.len(),
        &mut out_len,
    );
    assert_eq!(rc, 0, "create_room failed: {}", read_cstr_buf(&out));
    let created: Value = serde_json::from_str(&read_cstr_buf(&out)).unwrap();
    assert_eq!(created["connected"], true);
    assert_eq!(created["in_room"], true);
    assert_eq!(created["room"]["my_seat"], 1);
    assert_eq!(created["room"]["host_ip"], "10.77.0.1");
    assert_eq!(created["room"]["my_ip"], "10.77.0.1");
    assert_eq!(created["room"]["my_seat_code"], "");
    assert_eq!(created["room"]["seats_ready"], false);
    assert_eq!(created["room"]["members"][0]["nickname"], "FFIHost");
    assert_eq!(created["room"]["members"][0]["host"], true);
    let room_code = created["room"]["room_code"].as_str().unwrap().to_string();
    assert_eq!(room_code.len(), 11);

    // ---- publish seats (JSON input) ----
    let seats_json = cstr(
        r#"{"seats":[{"seat":2,"code":"2-ffi-seat-code"},{"seat":3,"code":"3-ffi-seat-code"}]}"#,
    );
    let rc = ffi::galaxy_client_publish_seats(
        host,
        seats_json.as_ptr(),
        5000,
        out.as_mut_ptr(),
        out.len(),
        &mut out_len,
    );
    assert_eq!(rc, 0, "publish_seats failed: {}", read_cstr_buf(&out));
    let published: Value = serde_json::from_str(&read_cstr_buf(&out)).unwrap();
    assert_eq!(published["room"]["seats_ready"], true);
    assert_eq!(published["room"]["my_seat"], 1);
    assert!(published["room"].get("members").is_some());

    // ---- guest handle: connect + join ----
    let guest = ffi::galaxy_client_new();
    assert!(!guest.is_null());
    let guest_nick = cstr("FFIGuest");
    let rc = ffi::galaxy_client_connect(
        guest,
        c_string.as_ptr(),
        ptr::null(),
        guest_nick.as_ptr(),
        10_000,
        out.as_mut_ptr(),
        out.len(),
        &mut out_len,
    );
    assert_eq!(rc, 0, "guest connect failed: {}", read_cstr_buf(&out));
    let code_c = cstr(&room_code.to_lowercase());
    let rc = ffi::galaxy_client_join_room(
        guest,
        code_c.as_ptr(),
        empty.as_ptr(),
        5000,
        out.as_mut_ptr(),
        out.len(),
        &mut out_len,
    );
    assert_eq!(rc, 0, "join_room failed: {}", read_cstr_buf(&out));
    let joined: Value = serde_json::from_str(&read_cstr_buf(&out)).unwrap();
    assert_eq!(joined["connected"], true);
    assert_eq!(joined["in_room"], true);
    assert_eq!(joined["room"]["my_seat"], 2);
    assert_eq!(joined["room"]["my_ip"], "10.77.0.2");
    assert_eq!(joined["room"]["my_seat_code"], "2-ffi-seat-code");
    assert_eq!(joined["room"]["host_ip"], "10.77.0.1");
    assert_eq!(joined["room"]["seats_ready"], true);
    assert_eq!(joined["room"]["members"][1]["nickname"], "FFIGuest");
    assert_eq!(joined["room"]["members"][1]["host"], false);

    // ---- refresh from both handles ----
    let rc = ffi::galaxy_client_refresh(guest, 5000, out.as_mut_ptr(), out.len(), &mut out_len);
    assert_eq!(rc, 0);
    let refreshed: Value = serde_json::from_str(&read_cstr_buf(&out)).unwrap();
    assert_eq!(refreshed["connected"], true);
    assert_eq!(refreshed["in_room"], true);
    assert_eq!(refreshed["room"]["members"].as_array().unwrap().len(), 2);

    // ---- guest -> host request; host polls and responds ----
    let request = b"GSR1-ffi-request-envelope".to_vec();
    let response = vec![0xabu8; 300]; // incompressible-ish arbitrary bytes
    let request_for_thread = request.clone();
    let guest_addr = guest as usize;
    let dest = cstr("10.77.0.1");
    let request_thread = std::thread::spawn(move || {
        let guest = guest_addr as *mut ffi::GalaxyClient;
        let plen = request_for_thread.len();
        let mut out_data: *mut u8 = ptr::null_mut();
        let mut out_len = 0usize;
        let rc = ffi::galaxy_client_request(
            guest,
            dest.as_ptr(),
            39771,
            request_for_thread.as_ptr(),
            plen,
            5000,
            &mut out_data,
            &mut out_len,
        );
        (rc, out_data as usize, out_len)
    });

    // Main thread (like the C# main thread) pumps the host handle.
    let deadline = Instant::now() + Duration::from_secs(5);
    let (incoming_id, incoming_source, incoming_port, incoming_data) = loop {
        let mut id: u64 = 0;
        let mut port: i32 = 0;
        let mut ip_buf = [0 as c_char; 64];
        let mut data_buf = vec![0u8; 4096];
        let mut data_len = 0usize;
        let rc = ffi::galaxy_client_poll_request(
            host,
            &mut id,
            ip_buf.as_mut_ptr(),
            ip_buf.len(),
            &mut port,
            data_buf.as_mut_ptr(),
            data_buf.len(),
            &mut data_len,
        );
        if rc == 1 {
            data_buf.truncate(data_len);
            break (id, read_cstr_buf(&ip_buf), port, data_buf);
        }
        assert_eq!(rc, 0, "poll_request failed with {rc}");
        assert!(
            Instant::now() < deadline,
            "host never received the guest's relay request"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(incoming_source, "10.77.0.2");
    assert_eq!(incoming_port, 39771);
    assert_eq!(incoming_data, request);

    let rc = ffi::galaxy_client_respond(host, incoming_id, response.as_ptr(), response.len());
    assert_eq!(rc, 0, "respond failed with {rc}");

    let (rc, out_data, resp_len) = request_thread.join().expect("request thread");
    assert_eq!(rc, 0, "request failed with {rc}");
    assert_eq!(resp_len, response.len());
    let out_ptr = out_data as *mut u8;
    let got = unsafe { std::slice::from_raw_parts(out_ptr, resp_len) }.to_vec();
    assert_eq!(got, response);
    ffi::galaxy_client_free_bytes(out_ptr, resp_len);

    // ---- host -> guest request (also checks that dest_port is forwarded) ----
    let host_addr = host as usize;
    let dest_guest = cstr("10.77.0.2");
    let req2 = b"host-to-guest-request".to_vec();
    let req2_clone = req2.clone();
    let request_thread = std::thread::spawn(move || {
        let host = host_addr as *mut ffi::GalaxyClient;
        let mut out_data: *mut u8 = ptr::null_mut();
        let mut out_len = 0usize;
        let rc = ffi::galaxy_client_request(
            host,
            dest_guest.as_ptr(),
            40000,
            req2_clone.as_ptr(),
            req2_clone.len(),
            5000,
            &mut out_data,
            &mut out_len,
        );
        (rc, out_data as usize, out_len)
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let (incoming_id, incoming_source, incoming_port, incoming_data) = loop {
        let mut id: u64 = 0;
        let mut port: i32 = 0;
        let mut ip_buf = [0 as c_char; 64];
        let mut data_buf = vec![0u8; 4096];
        let mut data_len = 0usize;
        let rc = ffi::galaxy_client_poll_request(
            guest,
            &mut id,
            ip_buf.as_mut_ptr(),
            ip_buf.len(),
            &mut port,
            data_buf.as_mut_ptr(),
            data_buf.len(),
            &mut data_len,
        );
        if rc == 1 {
            data_buf.truncate(data_len);
            break (id, read_cstr_buf(&ip_buf), port, data_buf);
        }
        assert_eq!(rc, 0, "poll_request (guest) failed with {rc}");
        assert!(
            Instant::now() < deadline,
            "guest never received the host's relay request"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(incoming_source, "10.77.0.1");
    assert_eq!(
        incoming_port, 40000,
        "dest_port must be forwarded in the inbound relay frame"
    );
    assert_eq!(incoming_data, req2);
    let rc = ffi::galaxy_client_respond(guest, incoming_id, b"guest-ffi-response".as_ptr(), 18);
    assert_eq!(rc, 0);
    let (rc, out_data, resp_len) = request_thread.join().unwrap();
    assert_eq!(rc, 0);
    let out_ptr = out_data as *mut u8;
    let got = unsafe { std::slice::from_raw_parts(out_ptr, resp_len) }.to_vec();
    assert_eq!(got, b"guest-ffi-response");
    ffi::galaxy_client_free_bytes(out_ptr, resp_len);

    // ---- stats JSON ----
    let rc = ffi::galaxy_client_stats(guest, out.as_mut_ptr(), out.len(), &mut out_len);
    assert_eq!(rc, 0);
    let stats: Value = serde_json::from_str(&read_cstr_buf(&out)).unwrap();
    assert_eq!(stats["connected"], true);
    assert_eq!(stats["in_room"], true);
    assert_eq!(stats["requests_sent"], 1);
    assert_eq!(stats["requests_received"], 1);
    assert_eq!(stats["responses_sent"], 1);
    assert_eq!(stats["responses_received"], 1);
    // Received: the host's request (req2) plus the response to the guest's own
    // earlier request (which was 300 bytes).
    assert_eq!(
        stats["raw_bytes_received"],
        (req2.len() + response.len()) as u64
    );

    // ---- buffer-too-small behaviour for JSON output ----
    let mut tiny = vec![0 as c_char; 4];
    let mut need = 0usize;
    let rc = ffi::galaxy_client_list_rooms(host, 5000, tiny.as_mut_ptr(), tiny.len(), &mut need);
    assert_eq!(rc, -8);
    assert!(need > 4);
    let mut big = vec![0 as c_char; need];
    let rc = ffi::galaxy_client_list_rooms(host, 5000, big.as_mut_ptr(), big.len(), &mut need);
    assert_eq!(rc, 0);
    let rooms: Value = serde_json::from_str(&read_cstr_buf(&big)).unwrap();
    assert_eq!(rooms["rooms"].as_array().unwrap().len(), 1);
    assert_eq!(rooms["rooms"][0]["room_code"], room_code);
    assert_eq!(rooms["rooms"][0]["name"], "FFI Room");
    assert_eq!(rooms["rooms"][0]["players"], 2);

    // ---- poll_request buffer-too-small does not dequeue ----
    // First make sure there is nothing pending: both prior requests were consumed.
    let mut id: u64 = 0;
    let mut port = 0i32;
    let mut ip_buf = [0 as c_char; 64];
    let mut data_buf = vec![0u8; 16];
    let mut data_len = 0usize;
    let rc = ffi::galaxy_client_poll_request(
        guest,
        &mut id,
        ip_buf.as_mut_ptr(),
        ip_buf.len(),
        &mut port,
        data_buf.as_mut_ptr(),
        data_buf.len(),
        &mut data_len,
    );
    assert_eq!(rc, 0, "no requests should be pending");

    // ---- error path: request to a non-member returns -5, outputs null/0 ----
    let dest_nobody = cstr("10.77.0.3");
    let mut out_data: *mut u8 = ptr::null_mut();
    let mut out_len = 99usize;
    let rc = ffi::galaxy_client_request(
        guest,
        dest_nobody.as_ptr(),
        1234,
        b"x".as_ptr(),
        1,
        5000,
        &mut out_data,
        &mut out_len,
    );
    // Relay status 2 (target unavailable/timeout) maps to -3; the message is last_error.
    assert_eq!(
        rc, -3,
        "relay to empty seat should report target unavailable"
    );
    assert!(out_data.is_null());
    assert_eq!(out_len, 0);
    let mut err_buf = [0 as c_char; 512];
    let n = ffi::galaxy_client_last_error(guest, err_buf.as_mut_ptr(), err_buf.len());
    assert!(n > 0);
    assert!(
        read_cstr_buf(&err_buf).contains("target unavailable"),
        "last_error: {}",
        read_cstr_buf(&err_buf)
    );

    // ---- leave room / refresh ----
    let rc = ffi::galaxy_client_leave_room(guest, 5000);
    assert_eq!(rc, 0);
    let rc = ffi::galaxy_client_refresh(guest, 5000, out.as_mut_ptr(), out.len(), &mut out_len);
    assert_eq!(rc, 0);
    let refreshed: Value = serde_json::from_str(&read_cstr_buf(&out)).unwrap();
    assert_eq!(refreshed["connected"], true);
    assert_eq!(refreshed["in_room"], false);

    // ---- guest2 takes seat 3 (seat 2 is retired even though guest left) ----
    let guest2 = ffi::galaxy_client_new();
    let guest2_nick = cstr("FFIGuest2");
    let rc = ffi::galaxy_client_connect(
        guest2,
        c_string.as_ptr(),
        ptr::null(),
        guest2_nick.as_ptr(),
        10_000,
        out.as_mut_ptr(),
        out.len(),
        &mut out_len,
    );
    assert_eq!(rc, 0);
    let rc = ffi::galaxy_client_join_room(
        guest2,
        code_c.as_ptr(),
        empty.as_ptr(),
        5000,
        out.as_mut_ptr(),
        out.len(),
        &mut out_len,
    );
    assert_eq!(rc, 0, "guest2 join failed: {}", read_cstr_buf(&out));
    let joined2: Value = serde_json::from_str(&read_cstr_buf(&out)).unwrap();
    assert_eq!(
        joined2["room"]["my_seat"], 3,
        "departed seat 2 must not be reused"
    );
    assert_eq!(joined2["room"]["my_seat_code"], "3-ffi-seat-code");

    // ---- disconnect / free ----
    assert_eq!(ffi::galaxy_client_disconnect(guest), 0);
    let rc = ffi::galaxy_client_refresh(guest, 5000, out.as_mut_ptr(), out.len(), &mut out_len);
    assert_eq!(rc, 0);
    let refreshed: Value = serde_json::from_str(&read_cstr_buf(&out)).unwrap();
    assert_eq!(refreshed, json!({"connected": false, "in_room": false}));
    ffi::galaxy_client_free(guest);
    ffi::galaxy_client_free(guest2);
    ffi::galaxy_client_free(host);
    drop(server);
}
