//! Helpers shared by the tests of this crate.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::DuplexStream;

use crate::channel::Connection;

/// A path that does not exist yet, unique to one test, deleted on drop.
pub struct TestDir(PathBuf);

impl TestDir {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("mousehole-share-test-{}-{n}", std::process::id());
        Self(std::env::temp_dir().join(name))
    }

    /// Create a file in the directory and return its path.
    pub fn file(&self, name: &str, contents: &[u8]) -> PathBuf {
        std::fs::create_dir_all(&self.0).unwrap();
        let path = self.0.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    pub fn is_empty(&self) -> bool {
        std::fs::read_dir(&self.0).map_or(true, |mut entries| entries.next().is_none())
    }

    /// Wait for a background task to delete everything in the directory.
    pub async fn wait_until_empty(&self) {
        let deleted = async {
            while !self.is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), deleted)
            .await
            .expect("files must be deleted");
    }
}

impl std::ops::Deref for TestDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// TLS configs for both ends of a connection. Both ends use one certificate and trust only it.
pub struct TlsIdentity {
    pub server_config: Arc<ServerConfig>,
    pub client_config: Arc<ClientConfig>,
}

impl TlsIdentity {
    pub fn generate() -> Self {
        let generated = rcgen::generate_simple_self_signed(["mousehole".to_owned()]).unwrap();
        let cert: CertificateDer<'static> = generated.cert.der().clone();
        let key =
            || PrivateKeyDer::from(PrivatePkcs8KeyDer::from(generated.key_pair.serialize_der()));
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = RootCertStore::empty();
        roots.add(cert.clone()).unwrap();
        let roots = Arc::new(roots);

        let verifier = WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone())
            .build()
            .unwrap();
        let server_config = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(vec![cert.clone()], key())
            .unwrap();
        let client_config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(vec![cert], key())
            .unwrap();
        Self {
            server_config: Arc::new(server_config),
            client_config: Arc::new(client_config),
        }
    }
}

/// A connection to the peer with this fingerprint, and the stream at the peer's end.
pub fn duplex_connection(fingerprint: &str) -> (Connection, DuplexStream) {
    let (local, remote) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(local);
    let connection = Connection {
        fingerprint: fingerprint.into(),
        peer: ([192, 0, 2, 1], 4242).into(),
        heartbeat: true,
        started: Instant::now(),
        read: Box::new(read),
        write: Box::new(write),
    };
    (connection, remote)
}
