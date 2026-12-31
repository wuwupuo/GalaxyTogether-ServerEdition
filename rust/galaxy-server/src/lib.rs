//! Galaxy Together QUIC relay/room server library.
//!
//! The binary in `src/main.rs` is a thin wrapper around `server::run`. All
//! networking is UDP via quinn; there is no TCP code anywhere.

pub mod cert;
pub mod config;
pub mod ratelimit;
pub mod server;

pub use config::{load_config, parse_cli, Cli, CliOutcome, Config, USAGE};
pub use server::{run, CLOSE_ROOM_CLOSED, CLOSE_SERVER_SHUTDOWN};
