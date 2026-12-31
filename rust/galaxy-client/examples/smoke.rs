//! Manual smoke client: connects to a running galaxy-server, creates a room,
//! publishes seat codes, joins as a guest and performs one relay round trip.
//!
//! Usage:
//!   cargo run --release -p galaxy-client --example smoke -- 'galaxy://127.0.0.1:4433#<fingerprint>'

use std::time::Duration;

use galaxy_client::{ConnectTarget, GalaxyClient};
use galaxy_proto::SeatCode;

const T: Duration = Duration::from_secs(5);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let address = std::env::args()
        .nth(1)
        .ok_or("usage: smoke <connection-string>")?;
    let target = ConnectTarget::parse(&address, "").map_err(|e| e.to_string())?;
    println!(
        "address: {}  fingerprint: {}",
        target.display_address, target.fingerprint_hex
    );

    let host = GalaxyClient::connect(target.clone(), "SmokeHost", T)
        .await
        .map_err(|e| e.to_string())?;
    let hello = host.server_hello().ok_or("missing hello")?;
    println!(
        "hello: server={:?} protocol={} build={} max_members_per_room={} create_key_required={}",
        hello.server_name,
        hello.protocol,
        hello.build,
        hello.max_members_per_room,
        hello.create_key_required
    );

    let room = host
        .create_room("Smoke Room", "", 3, "", T)
        .await
        .map_err(|e| format!("create_room: {e}"))?;
    println!(
        "created room {} (code omitted from logs; length {})",
        room.room_code,
        room.room_code.len()
    );

    let seats: Vec<SeatCode> = (2..=3)
        .map(|seat| SeatCode {
            seat,
            code: format!("{seat}-smoke-seat-code"),
        })
        .collect();
    let published = host
        .publish_seats(&seats, T)
        .await
        .map_err(|e| format!("publish_seats: {e}"))?;
    println!("seats_ready: {}", published.seats_ready);

    let guest = GalaxyClient::connect(target, "SmokeGuest", T)
        .await
        .map_err(|e| e.to_string())?;
    let joined = guest
        .join_room(&room.room_code, "", T)
        .await
        .map_err(|e| format!("join_room: {e}"))?;
    println!(
        "guest joined seat {} with virtual IP {}",
        joined.my_seat, joined.my_ip
    );

    let host_side = host.clone();
    let responder = tokio::spawn(async move {
        let deadline = std::time::Instant::now() + T;
        loop {
            if let Some(incoming) = host_side.poll_incoming() {
                println!(
                    "host received relay request from {}:{} ({} bytes)",
                    incoming.source_ip,
                    incoming.port,
                    incoming.data.len()
                );
                host_side
                    .respond(incoming.id, b"GSP1-smoke-response")
                    .map_err(|e| format!("respond: {e}"))?;
                return Ok::<(), String>(());
            }
            if std::time::Instant::now() >= deadline {
                return Err("host never received the relay request".to_string());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    let response = guest
        .request("10.77.0.1".parse()?, 39771, b"GSR1-smoke-request", T)
        .await
        .map_err(|e| format!("relay request: {e}"))?;
    println!(
        "guest relay response: {:?}",
        String::from_utf8_lossy(&response)
    );
    responder.await.map_err(|e| e.to_string())??;

    // Larger compressible payload to exercise compression statistics.
    let mut big = Vec::new();
    for i in 0..1000u32 {
        big.extend_from_slice(
            format!("GSR1-compressible-block-{i:04}-abcdefghijklmnopqrstuvwxyz;").as_bytes(),
        );
    }
    let host_side = host.clone();
    let big_len = big.len();
    let big_clone = big.clone();
    let responder = tokio::spawn(async move {
        let deadline = std::time::Instant::now() + T;
        loop {
            if let Some(incoming) = host_side.poll_incoming() {
                if incoming.data.len() == big_clone.len() {
                    host_side
                        .respond(incoming.id, &big_clone)
                        .map_err(|e| format!("respond big: {e}"))?;
                    return Ok::<(), String>(());
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err("host never received the large relay request".to_string());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let big_response = guest
        .request("10.77.0.1".parse()?, 39771, &big, T)
        .await
        .map_err(|e| format!("big relay request: {e}"))?;
    assert_eq!(big_response.len(), big_len);
    responder.await.map_err(|e| e.to_string())??;

    let stats = guest.stats();
    println!(
        "guest stats: sent raw={} wire={} compressed={} | received raw={} wire={} compressed={}",
        stats.raw_bytes_sent,
        stats.wire_bytes_sent,
        stats.compressed_sent,
        stats.raw_bytes_received,
        stats.wire_bytes_received,
        stats.compressed_received
    );
    assert!(
        stats.compressed_sent >= 1,
        "expected at least one compressed payload"
    );
    assert!(
        stats.wire_bytes_sent < stats.raw_bytes_sent,
        "expected wire savings"
    );

    host.disconnect();
    guest.disconnect();
    println!("SMOKE OK");
    Ok(())
}
