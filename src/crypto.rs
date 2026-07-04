use std::collections::HashMap;
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::{fs::File, io::BufReader};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme,
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use webrtc_dtls::crypto::Certificate;

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Dtls(#[from] webrtc_dtls::Error),
    #[error(transparent)]
    Rustls(#[from] rustls::Error),
}

pub fn generate_fingerprint(cert: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(cert);
    let bytes = hash
        .finalize()
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>();
    bytes.join(":").to_lowercase()
}

pub fn certificate_fingerprint(cert: &Certificate) -> String {
    let certificate = cert.certificate.first().expect("certificate missing");
    generate_fingerprint(certificate)
}

/// Peer authenticator for the reliable data-plane (TLS) channel.
///
/// This mirrors the input-plane (DTLS) trust model: instead of a CA chain we
/// pin the peer's self-signed certificate by its SHA-256 fingerprint against
/// the shared `authorized_keys` map. Handshake signatures are still verified
/// (via the `ring` provider) so a peer must actually possess the private key.
#[derive(Debug)]
pub struct FingerprintVerifier {
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    supported: WebPkiSupportedAlgorithms,
}

impl FingerprintVerifier {
    fn new(authorized_keys: Arc<RwLock<HashMap<String, String>>>) -> Self {
        Self {
            authorized_keys,
            supported: rustls::crypto::ring::default_provider().signature_verification_algorithms,
        }
    }

    fn check_authorized(&self, end_entity: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        let fingerprint = generate_fingerprint(end_entity.as_ref());
        // recover from a poisoned lock instead of panicking inside the rustls
        // verifier (driven by an accept/dial task): a panic elsewhere must not
        // take down peer authentication.
        if self
            .authorized_keys
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&fingerprint)
        {
            Ok(())
        } else {
            Err(rustls::Error::General(format!(
                "unauthorized peer fingerprint: {fingerprint}"
            )))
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
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check_authorized(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

impl ClientCertVerifier for FingerprintVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.check_authorized(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

/// Extract the DER certificate chain and PKCS#8 private key from a DTLS
/// [`Certificate`] for reuse with `rustls` (same cert => same fingerprint).
fn cert_chain_and_key(
    cert: &Certificate,
) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    let chain = cert.certificate.clone();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        cert.private_key.serialized_der.clone(),
    ));
    (chain, key)
}

/// Build a `rustls` server config for the reliable data-plane channel, pinning
/// client certificates against `authorized_keys`.
pub fn rustls_server_config(
    cert: &Certificate,
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
) -> Result<Arc<ServerConfig>, Error> {
    let verifier = Arc::new(FingerprintVerifier::new(authorized_keys));
    let (chain, key) = cert_chain_and_key(cert);
    let mut config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain, key)?;
    // advertise data-plane heartbeat capability; older peers omit it and
    // negotiation yields no protocol, disabling the heartbeat toward them.
    config.alpn_protocols = vec![lan_mouse_share::channel::DATA_PLANE_ALPN.to_vec()];
    Ok(Arc::new(config))
}

/// Build a `rustls` client config for the reliable data-plane channel, pinning
/// the server certificate against `authorized_keys` and presenting our own
/// certificate for mutual authentication.
pub fn rustls_client_config(
    cert: &Certificate,
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
) -> Result<Arc<ClientConfig>, Error> {
    let verifier = Arc::new(FingerprintVerifier::new(authorized_keys));
    let (chain, key) = cert_chain_and_key(cert);
    let mut config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(chain, key)?;
    // advertise data-plane heartbeat capability; see server config.
    config.alpn_protocols = vec![lan_mouse_share::channel::DATA_PLANE_ALPN.to_vec()];
    Ok(Arc::new(config))
}

/// load certificate from file
pub fn load_certificate(path: &Path) -> Result<Certificate, Error> {
    let f = File::open(path)?;

    let mut reader = BufReader::new(f);
    let mut pem = String::new();
    reader.read_to_string(&mut pem)?;
    Ok(Certificate::from_pem(pem.as_str())?)
}

pub(crate) fn load_or_generate_key_and_cert(path: &Path) -> Result<Certificate, Error> {
    if path.exists() && path.is_file() {
        Ok(load_certificate(path)?)
    } else {
        generate_key_and_cert(path)
    }
}

pub(crate) fn generate_key_and_cert(path: &Path) -> Result<Certificate, Error> {
    let cert = Certificate::generate_self_signed(["ignored".to_owned()])?;
    let serialized = cert.serialize_pem();
    let parent = path.parent().expect("is a path");
    fs::create_dir_all(parent)?;
    let f = File::create(path)?;
    #[cfg(unix)]
    {
        let mut perm = f.metadata()?.permissions();
        perm.set_mode(0o400); /* r-- --- --- */
        f.set_permissions(perm)?;
    }
    /* FIXME windows permissions */
    let mut writer = BufWriter::new(f);
    writer.write_all(serialized.as_bytes())?;
    Ok(cert)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lan_mouse_share::channel;
    use lan_mouse_share::protocol::{DataMsg, read_frame, write_frame};
    use std::net::{Ipv4Addr, SocketAddr};

    fn test_cert() -> Certificate {
        Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert")
    }

    /// The data-plane reliable channel must complete a mutual-TLS handshake
    /// (pinned by fingerprint) and round-trip messages in both directions.
    #[tokio::test]
    async fn data_plane_authorized_roundtrip() {
        let cert = test_cert();
        let fingerprint = certificate_fingerprint(&cert);
        let authorized = Arc::new(RwLock::new(HashMap::from([(
            fingerprint.clone(),
            "test".to_string(),
        )])));

        let server_config = rustls_server_config(&cert, authorized.clone()).unwrap();
        let client_config = rustls_client_config(&cert, authorized.clone()).unwrap();

        let listener = channel::bind(0).await.unwrap();
        let addr = SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            listener.local_addr().unwrap().port(),
        );

        let server = async {
            let mut conn = channel::accept(&listener, server_config).await.unwrap();
            let got = read_frame(&mut conn.read).await.unwrap();
            write_frame(&mut conn.write, &DataMsg::ClipboardText("pong".into()))
                .await
                .unwrap();
            (conn.fingerprint, got)
        };
        let client = async {
            let mut conn = channel::dial(addr, client_config).await.unwrap();
            write_frame(&mut conn.write, &DataMsg::ClipboardText("ping".into()))
                .await
                .unwrap();
            let reply = read_frame(&mut conn.read).await.unwrap();
            (conn.fingerprint, reply)
        };

        let ((server_peer_fp, got), (client_peer_fp, reply)) = tokio::join!(server, client);

        // each side sees the other's (here identical) fingerprint
        assert_eq!(server_peer_fp, fingerprint);
        assert_eq!(client_peer_fp, fingerprint);
        assert!(matches!(got, DataMsg::ClipboardText(t) if t == "ping"));
        assert!(matches!(reply, DataMsg::ClipboardText(t) if t == "pong"));
    }

    /// Two current builds negotiate the data-plane heartbeat ALPN, while a peer
    /// that advertises no ALPN (an older build) is not marked heartbeat-capable
    /// on either side — so `Ping` is never sent to a peer that couldn't decode
    /// it.
    #[tokio::test]
    async fn heartbeat_alpn_is_negotiated_and_backward_compatible() {
        let cert = test_cert();
        let fingerprint = certificate_fingerprint(&cert);
        let authorized = Arc::new(RwLock::new(HashMap::from([(
            fingerprint,
            "test".to_string(),
        )])));
        let server_config = rustls_server_config(&cert, authorized.clone()).unwrap();
        let client_config = rustls_client_config(&cert, authorized.clone()).unwrap();
        // simulate an older client that predates the heartbeat: no ALPN offered.
        let mut legacy = (*client_config).clone();
        legacy.alpn_protocols.clear();
        let legacy_client_config = Arc::new(legacy);

        // both current -> heartbeat negotiated on both ends
        {
            let listener = channel::bind(0).await.unwrap();
            let addr = SocketAddr::new(
                Ipv4Addr::LOCALHOST.into(),
                listener.local_addr().unwrap().port(),
            );
            let server = async {
                channel::accept(&listener, server_config.clone())
                    .await
                    .unwrap()
            };
            let client = async { channel::dial(addr, client_config.clone()).await.unwrap() };
            let (s, c) = tokio::join!(server, client);
            assert!(s.heartbeat, "server should see heartbeat-capable peer");
            assert!(c.heartbeat, "client should see heartbeat-capable peer");
        }

        // legacy client (no ALPN) -> neither side enables the heartbeat, and the
        // handshake still succeeds (must not fail closed).
        {
            let listener = channel::bind(0).await.unwrap();
            let addr = SocketAddr::new(
                Ipv4Addr::LOCALHOST.into(),
                listener.local_addr().unwrap().port(),
            );
            let server = async {
                channel::accept(&listener, server_config.clone())
                    .await
                    .unwrap()
            };
            let client = async {
                channel::dial(addr, legacy_client_config.clone())
                    .await
                    .unwrap()
            };
            let (s, c) = tokio::join!(server, client);
            assert!(!s.heartbeat, "server must not probe a legacy peer");
            assert!(!c.heartbeat, "legacy client must not be marked capable");
        }
    }

    /// A peer whose fingerprint is not authorized must be rejected at handshake.
    #[tokio::test]
    async fn data_plane_rejects_unauthorized() {
        let cert = test_cert();
        let empty = Arc::new(RwLock::new(HashMap::new()));
        let server_config = rustls_server_config(&cert, empty.clone()).unwrap();
        let client_config = rustls_client_config(&cert, empty.clone()).unwrap();

        let listener = channel::bind(0).await.unwrap();
        let addr = SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            listener.local_addr().unwrap().port(),
        );

        let server = async {
            let _ = channel::accept(&listener, server_config).await;
        };
        let client = async { channel::dial(addr, client_config).await };
        let (_, dial_result) = tokio::join!(server, client);
        assert!(dial_result.is_err());
    }
}
