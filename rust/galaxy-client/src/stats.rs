//! Thread-safe counters for bytes on the wire vs. raw payload bytes and
//! compression savings. Snapshotted into JSON by the FFI.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default)]
pub struct StatsCounters {
    pub requests_sent: AtomicU64,
    pub requests_received: AtomicU64,
    pub responses_sent: AtomicU64,
    pub responses_received: AtomicU64,
    pub raw_bytes_sent: AtomicU64,
    pub wire_bytes_sent: AtomicU64,
    pub raw_bytes_received: AtomicU64,
    pub wire_bytes_received: AtomicU64,
    pub bytes_saved_sent: AtomicU64,
    pub bytes_saved_received: AtomicU64,
    pub compressed_sent: AtomicU64,
    pub compressed_received: AtomicU64,
    pub control_rpcs: AtomicU64,
    pub control_rpc_errors: AtomicU64,
    pub payloads_rejected: AtomicU64,
}

/// JSON shape returned by `galaxy_client_stats`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientStats {
    pub connected: bool,
    pub in_room: bool,
    pub requests_sent: u64,
    pub requests_received: u64,
    pub responses_sent: u64,
    pub responses_received: u64,
    /// Raw (uncompressed) payload bytes of relay requests/responses sent.
    pub raw_bytes_sent: u64,
    /// Actual payload bytes sent on the wire (after optional zstd).
    pub wire_bytes_sent: u64,
    /// Raw (decompressed) payload bytes of relay requests/responses received.
    pub raw_bytes_received: u64,
    /// Actual payload bytes received on the wire.
    pub wire_bytes_received: u64,
    pub bytes_saved_sent: u64,
    pub bytes_saved_received: u64,
    pub compressed_sent: u64,
    pub compressed_received: u64,
    pub control_rpcs: u64,
    pub control_rpc_errors: u64,
    pub payloads_rejected: u64,
    pub incoming_queue: usize,
    pub pending_responses: usize,
    pub compression_ratio_sent: f64,
    pub compression_ratio_received: f64,
}

impl StatsCounters {
    pub fn add_raw_sent(&self, raw: u64, wire: u64, compressed: bool) {
        self.raw_bytes_sent.fetch_add(raw, Ordering::Relaxed);
        self.wire_bytes_sent.fetch_add(wire, Ordering::Relaxed);
        if raw > wire {
            self.bytes_saved_sent
                .fetch_add(raw - wire, Ordering::Relaxed);
        }
        if compressed {
            self.compressed_sent.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn add_raw_received(&self, raw: u64, wire: u64, compressed: bool) {
        self.raw_bytes_received.fetch_add(raw, Ordering::Relaxed);
        self.wire_bytes_received.fetch_add(wire, Ordering::Relaxed);
        if raw > wire {
            self.bytes_saved_received
                .fetch_add(raw - wire, Ordering::Relaxed);
        }
        if compressed {
            self.compressed_received.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn snapshot(
        &self,
        connected: bool,
        in_room: bool,
        incoming_queue: usize,
        pending_responses: usize,
    ) -> ClientStats {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let raw_sent = g(&self.raw_bytes_sent);
        let wire_sent = g(&self.wire_bytes_sent);
        let raw_received = g(&self.raw_bytes_received);
        let wire_received = g(&self.wire_bytes_received);
        let ratio = |raw: u64, wire: u64| -> f64 {
            if raw == 0 {
                0.0
            } else {
                wire as f64 / raw as f64
            }
        };
        ClientStats {
            connected,
            in_room,
            requests_sent: g(&self.requests_sent),
            requests_received: g(&self.requests_received),
            responses_sent: g(&self.responses_sent),
            responses_received: g(&self.responses_received),
            raw_bytes_sent: raw_sent,
            wire_bytes_sent: wire_sent,
            raw_bytes_received: raw_received,
            wire_bytes_received: wire_received,
            bytes_saved_sent: g(&self.bytes_saved_sent),
            bytes_saved_received: g(&self.bytes_saved_received),
            compressed_sent: g(&self.compressed_sent),
            compressed_received: g(&self.compressed_received),
            control_rpcs: g(&self.control_rpcs),
            control_rpc_errors: g(&self.control_rpc_errors),
            payloads_rejected: g(&self.payloads_rejected),
            incoming_queue,
            pending_responses,
            compression_ratio_sent: ratio(raw_sent, wire_sent),
            compression_ratio_received: ratio(raw_received, wire_received),
        }
    }
}
