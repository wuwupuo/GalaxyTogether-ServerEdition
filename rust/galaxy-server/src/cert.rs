//! Self-signed certificate generation/persistence, certificate pinning
//! fingerprint, quinn server TLS configuration and the `server.info` file.

use std::fs;
#[cfg(unix)]
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use galaxy_proto::ALPN;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::Config;

/// Generated or loaded server identity. The PEM text is kept so the key can be
/// parsed into the TLS config at startup.
pub struct ServerIdentity {
    pub cert_pem: String,
    pub key_pem: String,
    pub certs: Vec<CertificateDer<'static>>,
    pub fingerprint: [u8; 32],
    pub fingerprint_hex: String,
    pub generated: bool,
}

fn fingerprint_of(cert: &CertificateDer<'_>) -> [u8; 32] {
    let digest = Sha256::digest(cert.as_ref());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn parse_certs(cert_pem: &str) -> Result<Vec<CertificateDer<'static>>> {
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_pem.as_bytes())
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("could not parse PEM certificate(s)")?;
    if certs.is_empty() {
        bail!("certificate PEM file contains no CERTIFICATE blocks");
    }
    Ok(certs)
}

fn parse_key(key_pem: &str) -> Result<PrivateKeyDer<'static>> {
    rustls_pemfile::private_key(&mut key_pem.as_bytes())
        .context("could not parse PEM private key")?
        .ok_or_else(|| anyhow!("private key PEM file contains no PRIVATE KEY block"))
}

fn identity_from_pem(cert_pem: String, key_pem: String, generated: bool) -> Result<ServerIdentity> {
    let certs = parse_certs(&cert_pem)?;
    // Fail early if the key is unusable.
    let _ = parse_key(&key_pem)?;
    let fingerprint = fingerprint_of(&certs[0]);
    Ok(ServerIdentity {
        cert_pem,
        key_pem,
        certs,
        fingerprint,
        fingerprint_hex: hex::encode(fingerprint),
        generated,
    })
}

fn write_key_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("could not write private key {}", path.display()))?;
        file.write_all(content.as_bytes())
            .with_context(|| format!("could not write private key {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        // Windows has no POSIX mode bits; the key inherits the data-dir ACL.
        fs::write(path, content)
            .with_context(|| format!("could not write private key {}", path.display()))?;
    }
    Ok(())
}

fn generate_identity() -> Result<(String, String)> {
    let certified = rcgen::generate_simple_self_signed(vec![
        "galaxy-server".to_string(),
        "localhost".to_string(),
    ])
    .map_err(|e| anyhow!("rcgen could not generate a self-signed certificate: {e}"))?;
    Ok((certified.cert.pem(), certified.key_pair.serialize_pem()))
}

/// Load the certificate/key pair from disk, generating and persisting a new
/// self-signed pair when neither file exists. A half-present pair is an error
/// (the operator should restore or remove both files deliberately).
pub fn ensure_identity(cert_path: &Path, key_path: &Path) -> Result<ServerIdentity> {
    let cert_exists = cert_path.exists();
    let key_exists = key_path.exists();
    match (cert_exists, key_exists) {
        (true, true) => {
            let cert_pem = fs::read_to_string(cert_path).with_context(|| format!("could not read {}", cert_path.display()))?;
            let key_pem = fs::read_to_string(key_path).with_context(|| format!("could not read {}", key_path.display()))?;
            identity_from_pem(cert_pem, key_pem, false)
        }
        (false, false) => {
            let (cert_pem, key_pem) = generate_identity()?;
            let identity = identity_from_pem(cert_pem, key_pem, true)?;
            if let Some(parent) = cert_path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent).with_context(|| format!("could not create {}", parent.display()))?;
                }
            }
            fs::write(cert_path, identity.cert_pem.as_bytes()).with_context(|| format!("could not write {}", cert_path.display()))?;
            write_key_file(key_path, &identity.key_pem)?;
            Ok(identity)
        }
        (true, false) => bail!(
            "certificate {} exists but private key {} is missing; restore the key or remove the certificate so a new pair can be generated",
            cert_path.display(),
            key_path.display()
        ),
        (false, true) => bail!(
            "private key {} exists but certificate {} is missing; restore the certificate or remove the key so a new pair can be generated",
            key_path.display(),
            cert_path.display()
        ),
    }
}

/// rustls 0.23.48+ deprecates the ring provider constructor (no post-quantum
/// key exchange). The design requires the ring provider, so we use it directly.
#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Build the quinn server configuration: TLS 1.3 with the server's certificate,
/// ALPN `galaxy-together/1`, no 0-RTT, keep-alive/idle timeouts and stream caps
/// from the config. Only UDP is used by quinn.
pub fn build_quinn_server_config(
    identity: &ServerIdentity,
    cfg: &Config,
) -> Result<quinn::ServerConfig> {
    let provider = ring_provider();
    let _ = provider.clone().install_default();
    let key = parse_key(&identity.key_pem)?;
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .context("could not select TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(identity.certs.clone(), key)
        .context("certificate/private key pair is not usable for TLS")?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    // 0-RTT is intentionally never enabled (rustls default max_early_data_size=0).
    let quic = quinn::crypto::rustls::QuicServerConfig::try_from(tls)
        .context("could not build QUIC server TLS config")?;
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(quic));

    let mut transport = quinn::TransportConfig::default();
    // BBR congestion control (quinn's BBR implementation) on the server side too.
    transport.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(cfg.max_concurrent_streams));
    transport.max_concurrent_uni_streams(quinn::VarInt::from_u32(0));
    transport.keep_alive_interval(Some(Duration::from_secs(cfg.keep_alive_secs)));
    transport.max_idle_timeout(Some(
        quinn::IdleTimeout::try_from(Duration::from_secs(cfg.idle_timeout_secs))
            .context("invalid idle timeout")?,
    ));
    // A single relay frame is at most ~1 MiB; allow one whole frame plus
    // headroom per stream and enough aggregate credit for concurrent relays.
    transport.stream_receive_window(quinn::VarInt::from_u32(2 * 1024 * 1024));
    transport.receive_window(quinn::VarInt::from_u32(16 * 1024 * 1024));
    transport.send_window(16 * 1024 * 1024);
    server.transport_config(Arc::new(transport));
    Ok(server)
}

/// Machine-readable contents of `<data_dir>/server.info`. Contains no secrets
/// (the fingerprint and connection string are public).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerInfoDoc {
    pub connection_string: String,
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub alpn: String,
    pub protocol: u16,
    pub build: u32,
    pub server_name: String,
    pub max_members_per_room: u8,
    pub create_key_required: bool,
    pub generated_certificate: bool,
    pub bound_addr: String,
}

/// Write `server.info` atomically in the data directory.
pub fn write_server_info(data_dir: &Path, doc: &ServerInfoDoc) -> Result<()> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("could not create data dir {}", data_dir.display()))?;
    let text = format!("{}\n", serde_json::to_string_pretty(doc)?);
    let final_path = data_dir.join("server.info");
    let tmp_path = data_dir.join("server.info.tmp");
    fs::write(&tmp_path, text.as_bytes())
        .with_context(|| format!("could not write {}", tmp_path.display()))?;
    if fs::rename(&tmp_path, &final_path).is_err() {
        // Windows rename-over-existing should work, but fall back just in case.
        let _ = fs::remove_file(&final_path);
        fs::rename(&tmp_path, &final_path)
            .with_context(|| format!("could not finalize {}", final_path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("cert.pem");
        let key = dir.path().join("key.pem");
        (dir, cert, key)
    }

    #[test]
    fn generates_persists_and_reloads_identity() {
        let (_dir, cert, key) = temp_paths();
        let first = ensure_identity(&cert, &key).unwrap();
        assert!(first.generated);
        assert_eq!(first.fingerprint_hex.len(), 64);
        assert!(cert.exists() && key.exists());
        assert!(first.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(first.key_pem.contains("PRIVATE KEY"));

        let second = ensure_identity(&cert, &key).unwrap();
        assert!(!second.generated);
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(first.cert_pem, second.cert_pem);
        assert_eq!(first.key_pem, second.key_pem);
    }

    #[test]
    fn half_present_pair_is_an_error() {
        let (_dir, cert, key) = temp_paths();
        ensure_identity(&cert, &key).unwrap();
        fs::remove_file(&key).unwrap();
        let err = match ensure_identity(&cert, &key) {
            Ok(_) => panic!("half-present pair must fail"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("private key"), "{err}");

        let (_dir2, cert2, key2) = temp_paths();
        ensure_identity(&cert2, &key2).unwrap();
        fs::remove_file(&cert2).unwrap();
        let err = match ensure_identity(&cert2, &key2) {
            Ok(_) => panic!("half-present pair must fail"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("certificate"), "{err}");
    }

    #[test]
    fn invalid_pem_is_rejected() {
        let (_dir, cert, key) = temp_paths();
        fs::write(&cert, "not a certificate").unwrap();
        fs::write(&key, "not a key").unwrap();
        assert!(ensure_identity(&cert, &key).is_err());
    }

    #[test]
    fn builds_quinn_config_and_fingerprint_matches_cert() {
        let (_dir, cert, key) = temp_paths();
        let identity = ensure_identity(&cert, &key).unwrap();
        let cfg = Config::default();
        let _server_cfg = build_quinn_server_config(&identity, &cfg).unwrap();
        // Fingerprint is SHA-256 of the first DER certificate.
        let expect = Sha256::digest(identity.certs[0].as_ref());
        assert_eq!(hex::encode(expect), identity.fingerprint_hex);
    }

    #[test]
    fn server_info_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let doc = ServerInfoDoc {
            connection_string: "galaxy://127.0.0.1:4433#abcd".into(),
            host: "127.0.0.1".into(),
            port: 4433,
            fingerprint: "abcd".into(),
            alpn: "galaxy-together/1".into(),
            protocol: 1,
            build: 766861,
            server_name: "srv".into(),
            max_members_per_room: 8,
            create_key_required: false,
            generated_certificate: true,
            bound_addr: "127.0.0.1:4433".into(),
        };
        write_server_info(dir.path(), &doc).unwrap();
        let text = fs::read_to_string(dir.path().join("server.info")).unwrap();
        let back: ServerInfoDoc = serde_json::from_str(&text).unwrap();
        assert_eq!(back, doc);
        assert!(
            !text.contains("\"create_key\""),
            "server.info must never contain the access key"
        );
        assert!(text.contains("create_key_required"));
    }
}
