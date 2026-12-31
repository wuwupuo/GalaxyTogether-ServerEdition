//! Server configuration (JSON) and command-line handling.
//!
//! Precedence: built-in defaults < `--config` JSON < command-line overrides.
//! JSON uses snake_case field names; missing fields take their default and
//! unknown fields are rejected so typos are caught at startup.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use galaxy_proto::DEFAULT_PORT;

/// All tunables. See `deploy/server.example.json` and `deploy/README.md`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// UDP bind address. Either "IP:port" (e.g. "0.0.0.0:4433") or just "IP"
    /// (port from `--port` or 4433). The server never opens TCP sockets.
    pub listen: String,
    /// Host name / IP advertised in the connection string. Empty means derive
    /// from the bound address (127.0.0.1 when binding a wildcard address).
    pub public_host: String,
    /// Directory for the generated certificate/key and `server.info`.
    pub data_dir: String,
    /// Optional server access key required by CreateRoom. Empty disables it.
    pub create_key: String,
    /// PEM certificate chain path. Empty means `<data_dir>/cert.pem`.
    pub cert: String,
    /// PEM private key path. Empty means `<data_dir>/key.pem`.
    pub key: String,
    /// Human-readable server name shown in Hello/UI.
    pub server_name: String,
    /// Message of the day shown in Hello/UI (never contains secrets).
    pub motd: String,
    /// Maximum players per room including the host (2..=8).
    pub max_members_per_room: u8,
    /// Global maximum number of rooms.
    pub max_rooms: usize,
    /// Maximum rooms a single IP may host concurrently.
    pub max_rooms_per_ip: usize,
    /// Global maximum concurrently admitted QUIC connections.
    pub max_connections: usize,
    /// Maximum concurrently admitted QUIC connections per IP.
    pub max_connections_per_ip: usize,
    /// Global maximum room members (hosts + guests) across all rooms.
    pub max_total_members: usize,
    /// Failed create/join authentications from one IP before a temporary ban.
    pub auth_failures_before_ban: u32,
    /// Sliding window for counting authentication failures.
    pub auth_failure_window_secs: u64,
    /// How long an IP stays banned after too many authentication failures.
    pub auth_ban_secs: u64,
    /// Per-connection control RPC sustained rate (messages/second).
    pub control_rate_per_sec: f64,
    /// Per-connection control RPC burst.
    pub control_burst: u32,
    /// Per-IP new connection rate (connections/second).
    pub connection_rate_per_sec: f64,
    /// Per-IP new connection burst.
    pub connection_burst: u32,
    /// Per-member relay requests/second.
    pub relay_messages_per_sec: f64,
    /// Per-member relay request burst.
    pub relay_message_burst: u32,
    /// Per-member relay payload bytes/second (request bytes; response bytes are
    /// charged to the responding member).
    pub relay_bytes_per_sec: f64,
    /// Per-member relay payload byte burst. Should be >= the largest payload
    /// you expect (a single payload can never exceed the burst).
    pub relay_byte_burst: u64,
    /// Maximum concurrent relay requests originating from one member (also
    /// bounds response waits).
    pub relay_max_in_flight_per_member: u32,
    /// Maximum concurrent relay requests targeting one member.
    pub relay_max_in_flight_per_target: u32,
    /// Relay timeout in seconds (waiting for the target's response).
    pub relay_timeout_secs: u64,
    /// QUIC keep-alive interval in seconds.
    pub keep_alive_secs: u64,
    /// QUIC idle timeout in seconds.
    pub idle_timeout_secs: u64,
    /// Time allowed for the QUIC/TLS handshake before dropping a connection.
    pub handshake_timeout_secs: u64,
    /// Close rooms that have had no control or relay activity for this long.
    /// 0 disables idle room cleanup.
    pub room_idle_timeout_secs: u64,
    /// Interval for cleanup sweeps (auth bans, idle rooms) and stats logging.
    pub cleanup_interval_secs: u64,
    /// Periodic stats log interval; 0 disables periodic stats.
    pub stats_interval_secs: u64,
    /// Maximum simultaneous bidirectional streams per QUIC connection.
    pub max_concurrent_streams: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: format!("0.0.0.0:{DEFAULT_PORT}"),
            public_host: String::new(),
            data_dir: "galaxy-data".to_string(),
            create_key: String::new(),
            cert: String::new(),
            key: String::new(),
            server_name: "Galaxy Together Server".to_string(),
            motd: "Welcome to Galaxy Together!".to_string(),
            max_members_per_room: 8,
            max_rooms: 100,
            max_rooms_per_ip: 2,
            max_connections: 512,
            max_connections_per_ip: 8,
            max_total_members: 1024,
            auth_failures_before_ban: 5,
            auth_failure_window_secs: 300,
            auth_ban_secs: 300,
            control_rate_per_sec: 20.0,
            control_burst: 40,
            connection_rate_per_sec: 2.0,
            connection_burst: 10,
            relay_messages_per_sec: 50.0,
            relay_message_burst: 100,
            relay_bytes_per_sec: 8.0 * 1024.0 * 1024.0,
            relay_byte_burst: 16 * 1024 * 1024,
            relay_max_in_flight_per_member: 16,
            relay_max_in_flight_per_target: 32,
            relay_timeout_secs: 180,
            keep_alive_secs: 10,
            idle_timeout_secs: 60,
            handshake_timeout_secs: 10,
            room_idle_timeout_secs: 6 * 3600,
            cleanup_interval_secs: 30,
            stats_interval_secs: 60,
            max_concurrent_streams: 128,
        }
    }
}

impl Config {
    /// Validate ranges after defaults/JSON/CLI have been applied.
    pub fn validate(&self) -> Result<()> {
        if !(2..=8).contains(&self.max_members_per_room) {
            bail!("max_members_per_room must be in 2..=8");
        }
        if self.max_rooms == 0 || self.max_rooms > 1_000_000 {
            bail!("max_rooms must be in 1..=1000000");
        }
        if self.max_rooms_per_ip == 0 {
            bail!("max_rooms_per_ip must be >= 1");
        }
        if self.max_connections == 0 || self.max_connections > 10_000_000 {
            bail!("max_connections must be in 1..=10000000");
        }
        if self.max_connections_per_ip == 0 {
            bail!("max_connections_per_ip must be >= 1");
        }
        if self.max_total_members < 2 {
            bail!("max_total_members must be >= 2");
        }
        if self.auth_failures_before_ban == 0 {
            bail!("auth_failures_before_ban must be >= 1");
        }
        if self.auth_failure_window_secs == 0 || self.auth_ban_secs == 0 {
            bail!("auth_failure_window_secs and auth_ban_secs must be >= 1");
        }
        check_rate("control_rate_per_sec", self.control_rate_per_sec)?;
        check_rate("connection_rate_per_sec", self.connection_rate_per_sec)?;
        check_rate("relay_messages_per_sec", self.relay_messages_per_sec)?;
        check_rate("relay_bytes_per_sec", self.relay_bytes_per_sec)?;
        if self.control_burst == 0
            || self.connection_burst == 0
            || self.relay_message_burst == 0
            || self.relay_byte_burst == 0
        {
            bail!("rate-limit bursts must be >= 1");
        }
        if self.relay_max_in_flight_per_member == 0 || self.relay_max_in_flight_per_target == 0 {
            bail!("relay in-flight limits must be >= 1");
        }
        if self.relay_timeout_secs == 0 || self.relay_timeout_secs > 86_400 {
            bail!("relay_timeout_secs must be in 1..=86400");
        }
        if self.keep_alive_secs == 0 || self.idle_timeout_secs < 5 {
            bail!("keep_alive_secs must be >= 1 and idle_timeout_secs >= 5");
        }
        if self.keep_alive_secs >= self.idle_timeout_secs {
            bail!("keep_alive_secs must be smaller than idle_timeout_secs");
        }
        if self.handshake_timeout_secs == 0 || self.handshake_timeout_secs > 300 {
            bail!("handshake_timeout_secs must be in 1..=300");
        }
        if self.cleanup_interval_secs == 0 || self.cleanup_interval_secs > 3600 {
            bail!("cleanup_interval_secs must be in 1..=3600");
        }
        if self.max_concurrent_streams < 4 {
            bail!("max_concurrent_streams must be >= 4");
        }
        if self.data_dir.trim().is_empty() {
            bail!("data_dir must not be empty");
        }
        let public_host = self.public_host.trim();
        if !public_host.is_empty()
            && (public_host.len() > 255
                || public_host
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == '#' || c == '/'))
        {
            bail!("public_host must be a plain host name or IP address (no scheme, port, path, '#', or whitespace)");
        }
        if self.server_name.trim().is_empty() || self.server_name.chars().count() > 64 {
            bail!("server_name must be 1..=64 characters");
        }
        if self.server_name.chars().any(|c| c.is_control()) {
            bail!("server_name must not contain control characters");
        }
        if self.motd.len() > 4096 {
            bail!("motd must be at most 4096 bytes");
        }
        if self
            .motd
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            bail!("motd must not contain control characters other than newline/tab");
        }
        if self.cert.trim().is_empty() != self.key.trim().is_empty() {
            bail!(
                "cert and key must be configured together (or both empty for auto-generated files)"
            );
        }
        self.bind_addr(None)?;
        Ok(())
    }

    /// Resolve `listen` (plus an optional `--port` override) to a socket address.
    pub fn bind_addr(&self, port_override: Option<u16>) -> Result<SocketAddr> {
        resolve_bind_addr(&self.listen, port_override)
    }

    pub fn relay_timeout(&self) -> Duration {
        Duration::from_secs(self.relay_timeout_secs)
    }
    pub fn keep_alive(&self) -> Duration {
        Duration::from_secs(self.keep_alive_secs)
    }
    pub fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.idle_timeout_secs)
    }
    pub fn handshake_timeout(&self) -> Duration {
        Duration::from_secs(self.handshake_timeout_secs)
    }
    pub fn room_idle_timeout(&self) -> Option<Duration> {
        if self.room_idle_timeout_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(self.room_idle_timeout_secs))
        }
    }

    pub fn cert_path(&self) -> PathBuf {
        if self.cert.trim().is_empty() {
            Path::new(&self.data_dir).join("cert.pem")
        } else {
            PathBuf::from(self.cert.trim())
        }
    }

    pub fn key_path(&self) -> PathBuf {
        if self.key.trim().is_empty() {
            Path::new(&self.data_dir).join("key.pem")
        } else {
            PathBuf::from(self.key.trim())
        }
    }
}

fn check_rate(name: &str, v: f64) -> Result<()> {
    if !v.is_finite() || v <= 0.0 {
        bail!("{name} must be a finite number > 0");
    }
    Ok(())
}

/// Resolve "IP:port", "IP", or "[IPv6]:port" (+ optional port override).
pub fn resolve_bind_addr(listen: &str, port_override: Option<u16>) -> Result<SocketAddr> {
    let listen = listen.trim();
    if listen.is_empty() {
        bail!("listen address must not be empty");
    }
    if let Ok(sa) = listen.parse::<SocketAddr>() {
        return Ok(SocketAddr::new(sa.ip(), port_override.unwrap_or(sa.port())));
    }
    if let Ok(ip) = listen.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port_override.unwrap_or(DEFAULT_PORT)));
    }
    // "[IPv6]" without a port.
    if let Some(inner) = listen.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if let Ok(ip) = inner.parse::<IpAddr>() {
            return Ok(SocketAddr::new(ip, port_override.unwrap_or(DEFAULT_PORT)));
        }
    }
    bail!("invalid listen address '{listen}' (use IP:port, e.g. 0.0.0.0:4433)");
}

/// Parsed command-line arguments.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cli {
    pub config: Option<PathBuf>,
    pub listen: Option<String>,
    pub public_host: Option<String>,
    pub port: Option<u16>,
    pub data_dir: Option<String>,
    pub create_key: Option<String>,
    pub cert: Option<String>,
    pub key: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CliOutcome {
    Run(Cli),
    Help,
    Version,
}

pub const USAGE: &str = "\
galaxy-server - QUIC relay/room server for Galaxy Together (UDP only)

USAGE:
    galaxy-server [OPTIONS]

OPTIONS:
    --config <PATH>         JSON config file (missing fields use defaults)
    --listen <ADDR>         UDP bind address, e.g. 0.0.0.0:4433 or 127.0.0.1:0
    --public-host <HOST>    Host name/IP printed in the connection string
    --port <PORT>           UDP port override (0 = OS-assigned ephemeral port)
    --data-dir <DIR>        Directory for cert.pem/key.pem/server.info
    --create-key <KEY>      Require this access key for CreateRoom (empty = open)
    --cert <PATH>           PEM certificate chain (default: <data-dir>/cert.pem)
    --key <PATH>            PEM private key (default: <data-dir>/key.pem)
    -h, --help              Show this help
    -V, --version           Show the version

The server binds UDP only and never opens a TCP listener.
";

pub fn parse_cli(args: &[String]) -> Result<CliOutcome> {
    let mut cli = Cli::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-h" || arg == "--help" {
            return Ok(CliOutcome::Help);
        }
        if arg == "-V" || arg == "--version" {
            return Ok(CliOutcome::Version);
        }
        if !arg.starts_with("--") {
            bail!("unexpected argument '{arg}' (try --help)");
        }
        let (name, inline_value) = match arg.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (arg.as_str(), None),
        };
        let takes_value = matches!(
            name,
            "--config"
                | "--listen"
                | "--public-host"
                | "--port"
                | "--data-dir"
                | "--create-key"
                | "--cert"
                | "--key"
        );
        if !takes_value {
            bail!("unknown option '{name}' (try --help)");
        }
        let value = match inline_value {
            Some(v) => v,
            None => {
                i += 1;
                if i >= args.len() {
                    bail!("option '{name}' requires a value");
                }
                args[i].clone()
            }
        };
        match name {
            "--config" => cli.config = Some(PathBuf::from(value)),
            "--listen" => cli.listen = Some(value),
            "--public-host" => cli.public_host = Some(value),
            "--port" => {
                let port: u16 = value
                    .parse()
                    .map_err(|_| anyhow!("invalid --port '{value}' (expected 0..=65535)"))?;
                cli.port = Some(port);
            }
            "--data-dir" => cli.data_dir = Some(value),
            "--create-key" => cli.create_key = Some(value),
            "--cert" => cli.cert = Some(value),
            "--key" => cli.key = Some(value),
            _ => unreachable!("handled above"),
        }
        i += 1;
    }
    Ok(CliOutcome::Run(cli))
}

/// Load defaults, optional JSON config and CLI overrides into a validated Config.
pub fn load_config(cli: &Cli) -> Result<Config> {
    let mut cfg = Config::default();
    if let Some(path) = &cli.config {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read config file {}", path.display()))?;
        cfg = serde_json::from_str::<Config>(&text)
            .with_context(|| format!("invalid config file {}", path.display()))?;
    }
    if let Some(v) = &cli.public_host {
        cfg.public_host = v.clone();
    }
    if let Some(v) = &cli.data_dir {
        cfg.data_dir = v.clone();
    }
    if let Some(v) = &cli.create_key {
        cfg.create_key = v.clone();
    }
    if let Some(v) = &cli.cert {
        cfg.cert = v.clone();
    }
    if let Some(v) = &cli.key {
        cfg.key = v.clone();
    }
    let listen = cli.listen.clone().unwrap_or_else(|| cfg.listen.clone());
    let bind = resolve_bind_addr(&listen, cli.port)?;
    cfg.listen = bind.to_string();
    cfg.validate()?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn defaults_are_valid() {
        let cfg = Config::default();
        cfg.validate().unwrap();
        assert_eq!(cfg.max_members_per_room, 8);
        assert_eq!(cfg.relay_timeout_secs, 180);
        assert!(cfg.create_key.is_empty());
        assert_eq!(
            cfg.bind_addr(None).unwrap(),
            "0.0.0.0:4433".parse().unwrap()
        );
        assert_eq!(
            cfg.cert_path(),
            PathBuf::from("galaxy-data").join("cert.pem")
        );
    }

    #[test]
    fn config_roundtrip_and_unknown_field() {
        let json = serde_json::to_string(&Config::default()).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back, Config::default());
        let partial = r#"{ "create_key": "abc", "max_rooms": 7 }"#;
        let cfg: Config = serde_json::from_str(partial).unwrap();
        assert_eq!(cfg.create_key, "abc");
        assert_eq!(cfg.max_rooms, 7);
        assert_eq!(cfg.max_connections, 512);
        assert!(serde_json::from_str::<Config>(r#"{ "no_such_field": 1 }"#).is_err());
    }

    #[test]
    fn validation_rejects_bad_values() {
        let mut c = Config::default();
        c.max_members_per_room = 9;
        assert!(c.validate().is_err());
        let mut c = Config::default();
        c.keep_alive_secs = 60;
        c.idle_timeout_secs = 60;
        assert!(c.validate().is_err());
        let mut c = Config::default();
        c.control_rate_per_sec = 0.0;
        assert!(c.validate().is_err());
        let mut c = Config::default();
        c.cert = "a.pem".into();
        assert!(c.validate().is_err());
        let mut c = Config::default();
        c.cert = "a.pem".into();
        c.key = "b.pem".into();
        assert!(c.validate().is_ok());
        assert_eq!(c.cert_path(), PathBuf::from("a.pem"));
        let mut c = Config::default();
        c.listen = "nonsense".into();
        assert!(c.validate().is_err());
    }

    #[test]
    fn resolve_bind_forms() {
        assert_eq!(
            resolve_bind_addr("0.0.0.0:4433", None).unwrap().to_string(),
            "0.0.0.0:4433"
        );
        assert_eq!(
            resolve_bind_addr("127.0.0.1", None).unwrap().to_string(),
            "127.0.0.1:4433"
        );
        assert_eq!(
            resolve_bind_addr("127.0.0.1", Some(0)).unwrap().to_string(),
            "127.0.0.1:0"
        );
        assert_eq!(
            resolve_bind_addr("127.0.0.1:5000", Some(6000))
                .unwrap()
                .to_string(),
            "127.0.0.1:6000"
        );
        assert_eq!(
            resolve_bind_addr("[::1]:5000", None).unwrap().to_string(),
            "[::1]:5000"
        );
        assert_eq!(
            resolve_bind_addr("[::1]", Some(1)).unwrap().to_string(),
            "[::1]:1"
        );
        assert!(resolve_bind_addr("", None).is_err());
        assert!(resolve_bind_addr("host:1", None).is_err());
        assert!(resolve_bind_addr("1.2.3.4:99999", None).is_err());
    }

    #[test]
    fn cli_parsing() {
        assert_eq!(parse_cli(&args(&["--help"])).unwrap(), CliOutcome::Help);
        assert_eq!(parse_cli(&args(&["-V"])).unwrap(), CliOutcome::Version);
        let CliOutcome::Run(cli) = parse_cli(&args(&[
            "--config",
            "c.json",
            "--listen=127.0.0.1:0",
            "--public-host",
            "play.example.com",
            "--port",
            "5000",
            "--data-dir",
            "d",
            "--create-key",
            "sekrit",
            "--cert",
            "c.pem",
            "--key=k.pem",
        ]))
        .unwrap() else {
            panic!("expected run");
        };
        assert_eq!(cli.config, Some(PathBuf::from("c.json")));
        assert_eq!(cli.listen.as_deref(), Some("127.0.0.1:0"));
        assert_eq!(cli.public_host.as_deref(), Some("play.example.com"));
        assert_eq!(cli.port, Some(5000));
        assert_eq!(cli.data_dir.as_deref(), Some("d"));
        assert_eq!(cli.create_key.as_deref(), Some("sekrit"));
        assert_eq!(cli.cert.as_deref(), Some("c.pem"));
        assert_eq!(cli.key.as_deref(), Some("k.pem"));

        let CliOutcome::Run(cli) = parse_cli(&args(&["--create-key="])).unwrap() else {
            panic!("expected run");
        };
        assert_eq!(cli.create_key.as_deref(), Some(""));
        assert!(parse_cli(&args(&["--bogus"])).is_err());
        assert!(parse_cli(&args(&["positional"])).is_err());
        assert!(parse_cli(&args(&["--port"])).is_err());
        assert!(parse_cli(&args(&["--port", "70000"])).is_err());
        assert!(parse_cli(&args(&["--port", "abc"])).is_err());
    }

    #[test]
    fn deploy_example_config_documents_every_field_and_is_valid() {
        use std::collections::BTreeSet;
        let text = include_str!("../../deploy/server.example.json");
        let cfg: Config =
            serde_json::from_str(text).expect("deploy/server.example.json must parse as Config");
        cfg.validate().expect("example config must be valid");
        let example: serde_json::Value = serde_json::from_str(text).unwrap();
        let example_keys: BTreeSet<String> = example.as_object().unwrap().keys().cloned().collect();
        let defaults = serde_json::to_value(Config::default()).unwrap();
        let default_keys: BTreeSet<String> =
            defaults.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            example_keys, default_keys,
            "server.example.json must document every Config field (no more, no fewer)"
        );
        // The example matches the built-in defaults and is intentionally friendly
        // for local testing: no create_key, public_host auto-derived. Production
        // guidance (set both) lives in deploy/README.md.
        assert_eq!(cfg.create_key, "");
        assert!(cfg.public_host.is_empty());
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn load_config_precedence() {
        let dir = std::env::temp_dir().join(format!("galaxy-cfg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cfg.json");
        std::fs::write(
            &path,
            r#"{ "listen": "127.0.0.1:1234", "create_key": "fromfile", "max_rooms": 9 }"#,
        )
        .unwrap();

        let mut cli = Cli::default();
        cli.config = Some(path.clone());
        let cfg = load_config(&cli).unwrap();
        assert_eq!(cfg.listen, "127.0.0.1:1234");
        assert_eq!(cfg.create_key, "fromfile");
        assert_eq!(cfg.max_rooms, 9);

        cli.port = Some(0);
        cli.create_key = Some("fromcli".into());
        let cfg = load_config(&cli).unwrap();
        assert_eq!(cfg.listen, "127.0.0.1:0");
        assert_eq!(cfg.create_key, "fromcli");

        cli.listen = Some("0.0.0.0".into());
        let cfg = load_config(&cli).unwrap();
        assert_eq!(cfg.listen, "0.0.0.0:0");

        cli.port = Some(7000);
        let cfg = load_config(&cli).unwrap();
        assert_eq!(cfg.listen, "0.0.0.0:7000");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
