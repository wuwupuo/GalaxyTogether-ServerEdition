//! Native-side zstd framing for relay payloads.
//!
//! Compression happens only in the native client library (the server treats
//! relay payloads as opaque bytes). Payloads below the threshold are sent as-is,
//! and compression is only used when it actually makes the payload smaller.
//! Decompression is capped to `MAX_RELAY_DECOMPRESSED` before allocating.

use std::io::Read;

use galaxy_proto::{MAX_RELAY_DECOMPRESSED, MAX_RELAY_WIRE_PAYLOAD, RELAY_FLAG_ZSTD};

use crate::error::ClientError;

pub const COMPRESSION_THRESHOLD: usize = 128;
pub const ZSTD_LEVEL: i32 = 1;

/// Result of preparing a payload for the wire.
#[derive(Debug, Clone)]
pub struct PreparedPayload {
    pub flags: u8,
    /// Wire bytes (compressed if `flags & RELAY_FLAG_ZSTD != 0`).
    pub wire: Vec<u8>,
    /// Uncompressed byte length.
    pub raw_len: usize,
}

/// Compress a relay payload if it is large enough and compression helps.
/// Enforces both the 4 MiB decompressed cap and the 1 MiB wire cap.
pub fn prepare_payload(raw: &[u8]) -> Result<PreparedPayload, ClientError> {
    if raw.len() > MAX_RELAY_DECOMPRESSED {
        return Err(ClientError::PayloadTooLarge(format!(
            "payload is {} bytes; the decompressed limit is {} bytes",
            raw.len(),
            MAX_RELAY_DECOMPRESSED
        )));
    }
    let (flags, wire) = if raw.len() >= COMPRESSION_THRESHOLD {
        let compressed = zstd::bulk::compress(raw, ZSTD_LEVEL)
            .map_err(|e| ClientError::Compression(format!("zstd compress failed: {e}")))?;
        if compressed.len() < raw.len() {
            (RELAY_FLAG_ZSTD, compressed)
        } else {
            (0, raw.to_vec())
        }
    } else {
        (0, raw.to_vec())
    };
    if wire.len() > MAX_RELAY_WIRE_PAYLOAD {
        return Err(ClientError::PayloadTooLarge(format!(
            "payload is {} bytes on the wire after compression; the limit is {} bytes",
            wire.len(),
            MAX_RELAY_WIRE_PAYLOAD
        )));
    }
    Ok(PreparedPayload {
        flags,
        wire,
        raw_len: raw.len(),
    })
}

/// Decompress a relay payload according to its flags, enforcing the hard
/// decompressed size cap (zip-bomb protection).
pub fn restore_payload(wire: &[u8], flags: u8) -> Result<Vec<u8>, ClientError> {
    if flags & !RELAY_FLAG_ZSTD != 0 {
        return Err(ClientError::Protocol(format!(
            "unsupported relay flags 0x{flags:02x}"
        )));
    }
    if wire.len() > MAX_RELAY_WIRE_PAYLOAD {
        return Err(ClientError::Protocol(format!(
            "relay payload is {} bytes; the wire limit is {} bytes",
            wire.len(),
            MAX_RELAY_WIRE_PAYLOAD
        )));
    }
    if flags & RELAY_FLAG_ZSTD == 0 {
        return Ok(wire.to_vec());
    }
    let decoder = zstd::stream::read::Decoder::new(wire)
        .map_err(|e| ClientError::Compression(format!("zstd decoder init failed: {e}")))?;
    let mut out = Vec::new();
    decoder
        .take((MAX_RELAY_DECOMPRESSED as u64) + 1)
        .read_to_end(&mut out)
        .map_err(|e| ClientError::Compression(format!("zstd decompress failed: {e}")))?;
    if out.len() > MAX_RELAY_DECOMPRESSED {
        return Err(ClientError::PayloadTooLarge(format!(
            "decompressed payload exceeds {} bytes",
            MAX_RELAY_DECOMPRESSED
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_payload_is_not_compressed() {
        let raw = vec![7u8; 100];
        let p = prepare_payload(&raw).unwrap();
        assert_eq!(p.flags, 0);
        assert_eq!(p.wire, raw);
        assert_eq!(restore_payload(&p.wire, p.flags).unwrap(), raw);
    }

    #[test]
    fn compressible_payload_is_compressed_and_roundtrips() {
        let mut raw = Vec::new();
        for i in 0..5000u32 {
            raw.extend_from_slice(format!("galaxy-request-{i:08}-payload;").as_bytes());
        }
        let p = prepare_payload(&raw).unwrap();
        assert_eq!(p.flags, RELAY_FLAG_ZSTD);
        assert!(
            p.wire.len() < raw.len() / 4,
            "wire {} raw {}",
            p.wire.len(),
            raw.len()
        );
        let back = restore_payload(&p.wire, p.flags).unwrap();
        assert_eq!(back, raw);
    }

    #[test]
    fn incompressible_payload_falls_back_to_raw() {
        // xorshift pseudo-random bytes: zstd won't shrink them.
        let mut x = 0x1234_5678_9abc_def0u64;
        let raw: Vec<u8> = (0..4096)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x & 0xff) as u8
            })
            .collect();
        let p = prepare_payload(&raw).unwrap();
        assert_eq!(p.flags, 0);
        assert_eq!(p.wire, raw);
    }

    #[test]
    fn caps_are_enforced() {
        let big = vec![0u8; MAX_RELAY_DECOMPRESSED + 1];
        assert!(matches!(
            prepare_payload(&big),
            Err(ClientError::PayloadTooLarge(_))
        ));

        // Random data above the 1 MiB wire limit can't be sent even though raw is < 4 MiB.
        let mut x = 0xfeed_face_dead_beefu64;
        let raw: Vec<u8> = (0..(MAX_RELAY_WIRE_PAYLOAD + 10))
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x & 0xff) as u8
            })
            .collect();
        assert!(matches!(
            prepare_payload(&raw),
            Err(ClientError::PayloadTooLarge(_))
        ));

        // A zstd bomb that expands beyond 4 MiB is rejected.
        let zeros = vec![0u8; MAX_RELAY_DECOMPRESSED + 1024];
        let bomb = zstd::bulk::compress(&zeros, 1).unwrap();
        assert!(bomb.len() < MAX_RELAY_WIRE_PAYLOAD);
        assert!(matches!(
            restore_payload(&bomb, RELAY_FLAG_ZSTD),
            Err(ClientError::PayloadTooLarge(_))
        ));

        // Unknown flag bits are rejected.
        assert!(matches!(
            restore_payload(b"abc", 0x80),
            Err(ClientError::Protocol(_))
        ));
    }
}
