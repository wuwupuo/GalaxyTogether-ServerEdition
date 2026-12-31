//! rustls 0.23 configuration for the native client.
//!
//! The server uses a self-signed certificate, so the client does not build a
//! WebPKI chain. Instead it pins the SHA-256 of the server certificate (the
//! same fingerprint printed in the `galaxy://` connection string) with a
//! custom `ServerCertVerifier`. The TLS 1.3 handshake signature is still
//! verified with the certificate's public key, so possession of the private
//! key is proven. 0-RTT is never used.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use galaxy_proto::ALPN;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::ClientError;

/// SNI name used on the wire. The pinned self-signed certificate is not
/// validated against this name, but TLS 1.3 requires a syntactically valid
/// DNS name for SNI.
pub const SNI_SERVER_NAME: &str = "galaxy-server";

static INSTALL_PROVIDER: Once = Once::new();

/// rustls 0.23.48+ marks the ring provider constructor as deprecated because it
/// has no post-quantum key exchange. The design doc requires the ring provider,
/// so we use it explicitly and silence that notice.
#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn ensure_crypto_provider() {
    INSTALL_PROVIDER.call_once(|| {
        // Ignore the error: if another default provider was already installed
        // by the embedding process, our configs below still pass ring explicitly.
        let _ = ring_provider().install_default();
    });
}

/// Verifies that the server's end-entity certificate has exactly the pinned
/// SHA-256 fingerprint; all other WebPKI checks are intentionally bypassed.
#[derive(Debug)]
pub struct FingerprintVerifier {
    expected: [u8; 32],
    mismatch: Arc<AtomicBool>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl FingerprintVerifier {
    pub fn new(expected: [u8; 32], mismatch: Arc<AtomicBool>) -> Self {
        let provider = ring_provider();
        Self {
            expected,
            mismatch,
            algorithms: provider.signature_verification_algorithms,
        }
    }
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let digest = Sha256::digest(end_entity.as_ref());
        let matches = digest.len() == self.expected.len()
            && bool::from(digest.as_slice().ct_eq(&self.expected));
        if matches {
            Ok(ServerCertVerified::assertion())
        } else {
            self.mismatch.store(true, Ordering::SeqCst);
            Err(TlsError::General(
                "certificate fingerprint mismatch".to_string(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        // QUIC only uses TLS 1.3; refuse to fall back.
        Err(TlsError::General(
            "TLS 1.2 is not supported by the QUIC client".to_string(),
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// Build a quinn client config pinned to `fingerprint`. The returned flag is
/// set if certificate verification failed because of a pin mismatch.
pub fn build_client_config(
    fingerprint: [u8; 32],
) -> Result<(quinn::ClientConfig, Arc<AtomicBool>), ClientError> {
    ensure_crypto_provider();
    let mismatch = Arc::new(AtomicBool::new(false));
    let verifier = Arc::new(FingerprintVerifier::new(fingerprint, mismatch.clone()));
    let provider = ring_provider();
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| ClientError::Internal(format!("could not select TLS protocol versions: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    // No 0-RTT / early data.
    tls.enable_early_data = false;

    let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| {
        ClientError::Internal(format!("could not build QUIC client TLS config: {e}"))
    })?;

    let mut cfg = quinn::ClientConfig::new(Arc::new(quic));
    let mut transport = quinn::TransportConfig::default();
    // BBR congestion control (better throughput on lossy/high-RTT links than Cubic).
    transport.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(128));
    transport.max_concurrent_uni_streams(quinn::VarInt::from_u32(0));
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    transport.max_idle_timeout(Some(
        quinn::IdleTimeout::try_from(Duration::from_secs(60))
            .map_err(|e| ClientError::Internal(format!("bad idle timeout: {e}")))?,
    ));
    // Relay frames are at most ~1 MiB; keep window sizes modest but sufficient
    // for a full frame plus control responses.
    transport.stream_receive_window(quinn::VarInt::from_u32(2 * 1024 * 1024));
    transport.receive_window(quinn::VarInt::from_u32(8 * 1024 * 1024));
    cfg.transport_config(Arc::new(transport));
    Ok((cfg, mismatch))
}
