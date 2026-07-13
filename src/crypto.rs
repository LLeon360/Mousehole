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
    // Tighten permissions to the current user *before* writing any key
    // material, so the secret is never momentarily exposed at a broad ACL.
    // Fail closed: on error, remove the file rather than leave a private key
    // that other local users might read.
    if let Err(e) = restrict_key_file_permissions(path, &f) {
        drop(f);
        let _ = fs::remove_file(path);
        return Err(e);
    }
    let mut writer = BufWriter::new(f);
    // Flush explicitly: BufWriter's Drop swallows flush errors, which would let
    // us return Ok while leaving a truncated key that later fails to load. On
    // any write/flush failure, remove the partial file so the next startup
    // regenerates rather than choking on an unparsable key.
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

/// Restrict the freshly-created private-key file so only the current user can
/// read it: mode `0o400` on Unix, an explicit owner-only DACL on Windows.
#[cfg(unix)]
fn restrict_key_file_permissions(_path: &Path, file: &File) -> Result<(), Error> {
    let mut perm = file.metadata()?.permissions();
    perm.set_mode(0o400); /* r-- --- --- */
    file.set_permissions(perm)?;
    Ok(())
}

/// Restrict the private-key file to the current user via an explicit,
/// inheritance-protected DACL.
///
/// Verified to compile against `windows-sys` but the resulting ACL still needs
/// checking on real Windows hardware.
#[cfg(windows)]
fn restrict_key_file_permissions(path: &Path, _file: &File) -> Result<(), Error> {
    windows_permissions::restrict_to_current_user(path).map_err(|e| {
        // Not silent: surface the failure loudly. The caller removes the file
        // so we never leave a world-readable private key on disk.
        log::warn!(
            "could not restrict private-key file ACL to the current user ({e}); \
             the key file will be removed to avoid leaving it readable by other \
             local users"
        );
        Error::Io(e)
    })
}

/// Fallback for targets that are neither Unix nor Windows. Lan Mouse only
/// supports Linux/macOS (Unix) and Windows, so this should be unreachable; it
/// exists so the workspace still builds elsewhere without silently persisting
/// an unprotected key.
#[cfg(not(any(unix, windows)))]
fn restrict_key_file_permissions(_path: &Path, _file: &File) -> Result<(), Error> {
    Err(Error::Io(io::Error::new(
        io::ErrorKind::Unsupported,
        "restricting private-key file permissions is not implemented on this platform",
    )))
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

    /// Replace the file's DACL with a single ACE granting the current user full
    /// access, marking it protected so inherited (broader) ACEs are dropped.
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

            // First call sizes the buffer; the second fills it.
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

            // `buf` is a `Vec<u8>` (align 1) but `TOKEN_USER` needs pointer
            // alignment, so copy it out with `read_unaligned` rather than
            // materializing a misaligned `&TOKEN_USER` (which would be UB). The
            // copied `Sid` still points into `buf`, which outlives the ACL call.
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
    use lan_mouse_share::channel;
    use lan_mouse_share::protocol::{DataMsg, read_frame, write_frame};
    use std::net::{Ipv4Addr, SocketAddr};

    fn test_cert() -> Certificate {
        Certificate::generate_self_signed(["ignored".to_owned()]).expect("cert")
    }

    /// A freshly generated private-key file must be owner-only on Unix so other
    /// local users cannot read the key backing fingerprint-based mutual auth
    ///. The Windows ACL equivalent needs real-hardware verification.
    #[cfg(unix)]
    #[test]
    fn generated_key_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("mousehole-key-test-{nonce}"));
        let path = dir.join("key.pem");

        generate_key_and_cert(&path).expect("generate key and cert");

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o400,
            "private key must be owner read-only (r--------)"
        );
        assert_eq!(mode & 0o077, 0, "no group/other access to the private key");

        // key must still be loadable by its owner despite the tight mode.
        load_certificate(&path).expect("owner can still read the key");

        fs::remove_dir_all(&dir).ok();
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
