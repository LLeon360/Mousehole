//! The certificate of this computer, and the check of the certificates of others.
//!
//! All certificates are self-signed. A peer is trusted if the user has authorized the SHA-256
//! fingerprint of its certificate, for input (DTLS) as well as for clipboard and files (TLS).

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
use webrtc_dtls::{conn::DTLSConn, crypto::Certificate};
use webrtc_util::Conn;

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

/// Fingerprint of the certificate of the other side of a DTLS connection.
pub(crate) async fn peer_fingerprint(conn: &Arc<dyn Conn + Send + Sync>) -> Option<String> {
    let conn: &DTLSConn = conn.as_any().downcast_ref()?;
    let certs = conn.connection_state().await.peer_certificates;
    certs.first().map(|cert| generate_fingerprint(cert))
}

/// Accepts a TLS peer if its certificate is authorized. The signature is checked too, since
/// anyone could present a copy of the certificate without having its private key.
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

/// The certificate used for DTLS, in the form `rustls` needs.
fn cert_chain_and_key(
    cert: &Certificate,
) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    let chain = cert.certificate.clone();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        cert.private_key.serialized_der.clone(),
    ));
    (chain, key)
}

/// The TLS settings for accepting data-plane connections.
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
    config.alpn_protocols = vec![mousehole_share::channel::DATA_PLANE_ALPN.to_vec()];
    // A resumed session skips the certificate check, which would let a computer
    // reconnect after its authorization was withdrawn.
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}

/// The TLS settings for making data-plane connections.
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
    config.alpn_protocols = vec![mousehole_share::channel::DATA_PLANE_ALPN.to_vec()];
    // see rustls_server_config
    config.resumption = rustls::client::Resumption::disabled();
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
    // before the key is written, so that other users can never read it
    if let Err(e) = restrict_key_file_permissions(path) {
        drop(f);
        let _ = fs::remove_file(path);
        return Err(e.into());
    }
    let mut writer = BufWriter::new(f);
    // An incomplete file would keep the daemon from starting. Dropping a `BufWriter` ignores
    // errors, so it has to be flushed here.
    if let Err(e) = writer
        .write_all(serialized.as_bytes())
        .and_then(|()| writer.flush())
    {
        drop(writer);
        let _ = fs::remove_file(path);
        return Err(e.into());
    }
    Ok(cert)
}

/// Make the private key file readable by the current user only.
#[cfg(unix)]
pub(crate) fn restrict_key_file_permissions(path: &Path) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o400))
}

/// Make the private key file readable by the current user only.
#[cfg(windows)]
pub(crate) fn restrict_key_file_permissions(path: &Path) -> io::Result<()> {
    windows_permissions::restrict_to_current_user(path)
}

#[cfg(windows)]
mod windows_permissions {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_SUCCESS, GENERIC_ALL, HANDLE, HLOCAL, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SET_ACCESS, SetEntriesInAclW,
        SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetTokenInformation, NO_INHERITANCE,
        PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// Give the current user full access, and remove all inherited access of others.
    pub(super) fn restrict_to_current_user(path: &Path) -> io::Result<()> {
        // SAFETY: every pointer handed to the Win32 calls is either a valid
        // stack local or a heap buffer we own for the duration of the call, and
        // the SID borrowed from `buf` outlives the `SetEntriesInAclW` call that
        // copies it into the new ACL.
        unsafe {
            let mut token: HANDLE = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }

            // the first call returns the size of the buffer
            let mut needed: u32 = 0;
            GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
            let mut buf = vec![0u8; needed as usize];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr() as *mut _,
                needed,
                &mut needed,
            );
            CloseHandle(token);
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }

            // `buf` may not be aligned for a `TOKEN_USER`, so it cannot be used as a reference to
            // one. The copied `Sid` still points into `buf`.
            let token_user = ptr::read_unaligned(buf.as_ptr() as *const TOKEN_USER);
            let sid = token_user.User.Sid;

            let mut ea: EXPLICIT_ACCESS_W = std::mem::zeroed();
            ea.grfAccessPermissions = GENERIC_ALL;
            ea.grfAccessMode = SET_ACCESS;
            ea.grfInheritance = NO_INHERITANCE;
            ea.Trustee = TRUSTEE_W {
                pMultipleTrustee: ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: sid as *mut u16,
            };

            let mut acl: *mut ACL = ptr::null_mut();
            let err = SetEntriesInAclW(1, &ea, ptr::null_mut(), &mut acl);
            if err != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(err as i32));
            }

            let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
            wide.push(0);
            let err = SetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                acl,
                ptr::null_mut(),
            );
            LocalFree(acl as HLOCAL);
            if err != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mousehole_share::channel;
    use mousehole_share::protocol::{DataMsg, read_frame, write_frame};
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::net::TcpListener;

    fn test_cert() -> Certificate {
        Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert")
    }

    fn keys_with(cert: &Certificate) -> Arc<RwLock<HashMap<String, String>>> {
        let key = (certificate_fingerprint(cert), "test".to_string());
        Arc::new(RwLock::new(HashMap::from([key])))
    }

    async fn listen() -> (TcpListener, SocketAddr) {
        let listener = channel::bind(0).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
    }

    #[cfg(unix)]
    #[test]
    fn generated_key_file_is_owner_only() {
        let dir = std::env::temp_dir().join(format!("mousehole-key-{}", std::process::id()));
        let path = dir.join("key.pem");

        generate_key_and_cert(&path).expect("generate key and cert");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o400);
        load_certificate(&path).expect("the owner can read the key");

        fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn authorized_peers_exchange_messages() {
        let (server_cert, client_cert) = (test_cert(), test_cert());
        let server_config = rustls_server_config(&server_cert, keys_with(&client_cert)).unwrap();
        let client_config = rustls_client_config(&client_cert, keys_with(&server_cert)).unwrap();
        let (listener, addr) = listen().await;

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

        let ((client_fp, got), (server_fp, reply)) = tokio::join!(server, client);
        assert_eq!(client_fp, certificate_fingerprint(&client_cert));
        assert_eq!(server_fp, certificate_fingerprint(&server_cert));
        assert!(matches!(got, DataMsg::ClipboardText(t) if t == "ping"));
        assert!(matches!(reply, DataMsg::ClipboardText(t) if t == "pong"));
    }

    /// Peers that do not offer the ALPN protocol cannot decode a heartbeat, so they must not
    /// be sent any. They can still connect.
    #[tokio::test]
    async fn heartbeat_is_used_only_if_both_sides_support_it() {
        let cert = test_cert();
        let server_config = rustls_server_config(&cert, keys_with(&cert)).unwrap();
        let client_config = rustls_client_config(&cert, keys_with(&cert)).unwrap();
        let mut without_alpn = (*client_config).clone();
        without_alpn.alpn_protocols.clear();
        let (listener, addr) = listen().await;

        for (client_config, heartbeat) in [(client_config, true), (Arc::new(without_alpn), false)] {
            let (server, client) = tokio::join!(
                channel::accept(&listener, server_config.clone()),
                channel::dial(addr, client_config)
            );
            assert_eq!(server.unwrap().heartbeat, heartbeat);
            assert_eq!(client.unwrap().heartbeat, heartbeat);
        }
    }

    /// A resumed TLS session skips the certificate check, so it would let in a
    /// computer whose authorization was withdrawn since its last connection.
    #[tokio::test]
    async fn withdrawn_peer_cannot_reconnect() {
        let (server_cert, client_cert) = (test_cert(), test_cert());
        let server_keys = keys_with(&client_cert);
        let client_keys = keys_with(&server_cert);
        let server_config = rustls_server_config(&server_cert, server_keys.clone()).unwrap();
        let client_config = rustls_client_config(&client_cert, client_keys.clone()).unwrap();
        let (listener, addr) = listen().await;

        // Exchange a message each way, so that the client has read any session ticket.
        let exchange = || async {
            let server = async {
                let mut conn = channel::accept(&listener, server_config.clone())
                    .await
                    .ok()?;
                write_frame(&mut conn.write, &DataMsg::Ping).await.ok()?;
                read_frame(&mut conn.read).await.ok()
            };
            let client = async {
                let mut conn = channel::dial(addr, client_config.clone()).await.ok()?;
                write_frame(&mut conn.write, &DataMsg::Ping).await.ok()?;
                read_frame(&mut conn.read).await.ok()
            };
            let (server, client) = tokio::join!(server, client);
            (server.is_some(), client.is_some())
        };

        assert_eq!(exchange().await, (true, true));
        server_keys.write().unwrap().clear();
        assert_eq!(exchange().await, (false, false));
        server_keys
            .write()
            .unwrap()
            .extend(keys_with(&client_cert).read().unwrap().clone());
        assert_eq!(exchange().await, (true, true));
        client_keys.write().unwrap().clear();
        assert_eq!(exchange().await, (false, false));
    }

    #[tokio::test]
    async fn data_plane_rejects_unauthorized() {
        let cert = test_cert();
        let server_config = rustls_server_config(&cert, Default::default()).unwrap();
        let client_config = rustls_client_config(&cert, Default::default()).unwrap();
        let (listener, addr) = listen().await;
        let (_, dialed) = tokio::join!(
            channel::accept(&listener, server_config),
            channel::dial(addr, client_config)
        );
        assert!(dialed.is_err());
    }
}
