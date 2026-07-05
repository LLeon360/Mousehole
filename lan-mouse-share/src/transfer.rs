//! File transfer over the reliable data-plane channel.
//!
//! A *batch* is a set of files sent together. The sender emits a
//! [`DataMsg::FileOffer`] (names + sizes), streams each file as ordered
//! [`DataMsg::FileChunk`]s while hashing it, and finishes with a
//! [`DataMsg::FileEnd`] carrying the per-file SHA-256. The receiver writes the
//! bytes into a fresh directory and verifies size + hash before surfacing the
//! final paths, so a corrupt or truncated transfer is rejected rather than
//! silently delivered.

use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::protocol::{DataMsg, FILE_CHUNK_SIZE, FileMeta};

/// Safety cap on a batch's declared total size; a larger offer is refused
/// rather than allowed to fill the disk.
pub const MAX_BATCH_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Cap on the number of simultaneously in-flight inbound batches from a single
/// peer. Bounds disk / file-descriptor use if a peer opens offers it never
/// completes (e.g. crashes after `FileOffer`).
pub const MAX_INFLIGHT_BATCHES_PER_PEER: usize = 16;

/// Reasons a received batch is rejected.
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("offer rejected: {0}")]
    Rejected(String),
    #[error("file {name:?}: size mismatch (expected {expected}, got {actual})")]
    SizeMismatch {
        name: String,
        expected: u64,
        actual: u64,
    },
    #[error("file {name:?}: hash mismatch")]
    HashMismatch { name: String },
}

/// Base directory received files are written into. Honors `XDG_DOWNLOAD_DIR`,
/// then `~/Downloads`, falling back to the system temp dir, with a `Mousehole`
/// subfolder so transfers are grouped and easy to find.
pub fn received_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DOWNLOAD_DIR")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join("Downloads")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("Mousehole")
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Reduce a received name to a safe basename, rejecting empty names, path
/// separators and `..` so a peer cannot write outside the batch directory.
fn sanitize_name(name: &str) -> Option<String> {
    let base = Path::new(name).file_name()?.to_str()?;
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    Some(base.to_string())
}

/// Build a collision-free variant of `name` by inserting `-{i}` before the
/// extension (e.g. `report.pdf` -> `report-2.pdf`).
fn disambiguate(name: &str, i: usize) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}-{i}.{ext}"),
        _ => format!("{name}-{i}"),
    }
}

/// Read `paths`, emitting the `FileOffer` / `FileChunk` / `FileEnd` sequence for
/// a single batch via `emit`. Files that cannot be opened/read are skipped (an
/// offer is only made for files we can actually stat). Returns the number of
/// files offered.
pub async fn stream_files<F, Fut>(batch: u64, paths: &[PathBuf], mut emit: F) -> io::Result<usize>
where
    F: FnMut(DataMsg) -> Fut,
    Fut: std::future::Future<Output = io::Result<()>>,
{
    // collect (path, meta) for files we can stat, deriving a clean name
    let mut staged: Vec<(PathBuf, FileMeta)> = Vec::new();
    for path in paths {
        let meta = match fs::metadata(path).await {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                log::warn!("skipping non-file path: {path:?}");
                continue;
            }
            Err(e) => {
                log::warn!("skipping unreadable path {path:?}: {e}");
                continue;
            }
        };
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string());
        match name {
            Some(name) => staged.push((
                path.clone(),
                FileMeta {
                    name,
                    size: meta.len(),
                },
            )),
            None => log::warn!("skipping path with no usable name: {path:?}"),
        }
    }

    if staged.is_empty() {
        return Ok(0);
    }

    emit(DataMsg::FileOffer {
        batch,
        files: staged.iter().map(|(_, m)| m.clone()).collect(),
    })
    .await?;

    let mut hashes: Vec<[u8; 32]> = Vec::with_capacity(staged.len());
    for (index, (path, _)) in staged.iter().enumerate() {
        let mut file = fs::File::open(path).await?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; FILE_CHUNK_SIZE];
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            emit(DataMsg::FileChunk {
                batch,
                index: index as u32,
                bytes: buf[..n].to_vec(),
            })
            .await?;
        }
        hashes.push(hasher.finalize().into());
    }

    emit(DataMsg::FileEnd { batch, hashes }).await?;
    Ok(staged.len())
}

/// State for one incoming batch being assembled to disk.
pub struct IncomingBatch {
    dir: PathBuf,
    files: Vec<IncomingFile>,
}

struct IncomingFile {
    /// where bytes are written while the transfer is in progress
    tmp_path: PathBuf,
    /// final path; only created (via rename) once the batch is fully verified
    final_path: PathBuf,
    file: fs::File,
    hasher: Sha256,
    written: u64,
    expected: u64,
    name: String,
}

impl IncomingBatch {
    /// Validate an offer and create a fresh, unique directory under `base`
    /// with a `.part` file per entry, ready to receive chunks. The final file
    /// names only appear once the whole batch is verified (see [`Self::finish`]),
    /// so an observer never sees a partially-written or corrupt file.
    pub async fn new(base: &Path, batch: u64, offer: &[FileMeta]) -> Result<Self, TransferError> {
        if offer.is_empty() {
            return Err(TransferError::Rejected("empty offer".into()));
        }
        // saturating so a crafted offer summing past u64::MAX cannot wrap below
        // the cap and bypass the check
        let total: u64 = offer.iter().fold(0u64, |acc, f| acc.saturating_add(f.size));
        if total > MAX_BATCH_BYTES {
            return Err(TransferError::Rejected(format!(
                "batch too large: {total} bytes (max {MAX_BATCH_BYTES})"
            )));
        }

        let dir = unique_dir(base, batch).await?;
        let mut files = Vec::with_capacity(offer.len());
        let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (i, meta) in offer.iter().enumerate() {
            let base_name = sanitize_name(&meta.name).ok_or_else(|| {
                TransferError::Rejected(format!("unsafe file name: {:?}", meta.name))
            })?;
            // disambiguate duplicate names within the batch, retrying until the
            // candidate collides with nothing already used
            let mut name = base_name.clone();
            let mut attempt = i;
            while used.contains(&name) {
                name = disambiguate(&base_name, attempt);
                attempt += 1;
            }
            used.insert(name.clone());
            let final_path = dir.join(&name);
            let tmp_path = dir.join(format!(".{name}.part"));
            let file = fs::File::create(&tmp_path).await?;
            files.push(IncomingFile {
                tmp_path,
                final_path,
                file,
                hasher: Sha256::new(),
                written: 0,
                expected: meta.size,
                name,
            });
        }
        Ok(Self { dir, files })
    }

    /// Append a chunk to the file at `index`.
    pub async fn write_chunk(&mut self, index: u32, bytes: &[u8]) -> Result<(), TransferError> {
        let f = self
            .files
            .get_mut(index as usize)
            .ok_or_else(|| TransferError::Rejected(format!("chunk for unknown index {index}")))?;
        // guard against a peer overrunning the declared size
        if f.written + bytes.len() as u64 > f.expected {
            return Err(TransferError::SizeMismatch {
                name: f.name.clone(),
                expected: f.expected,
                actual: f.written + bytes.len() as u64,
            });
        }
        f.file.write_all(bytes).await?;
        f.hasher.update(bytes);
        f.written += bytes.len() as u64;
        Ok(())
    }

    /// Flush and verify every file's size and SHA-256 against `hashes`, then
    /// atomically rename each `.part` to its final name and return those paths.
    /// On any mismatch the whole batch directory is removed, so a failed
    /// transfer leaves nothing behind.
    pub async fn finish(mut self, hashes: &[[u8; 32]]) -> Result<Vec<PathBuf>, TransferError> {
        if let Err(e) = self.verify(hashes).await {
            // `abort` drops the open write handles before `remove_dir_all` so the
            // cleanup can't be blocked by them on Windows (see `abort`).
            self.abort().await;
            return Err(e);
        }
        self.commit().await
    }

    /// Number of files in this batch.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Total declared size of the batch, in bytes.
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.expected).sum()
    }

    /// The (sanitized) names of the files in this batch.
    pub fn file_names(&self) -> Vec<String> {
        self.files.iter().map(|f| f.name.clone()).collect()
    }

    /// Abandon an in-progress (or held) batch, removing its directory and any
    /// `.part` files. Used when a transfer is interrupted (chunk error,
    /// superseding offer, peer disconnect) or a held batch is declined / times
    /// out, so nothing is left on disk.
    pub async fn abort(self) {
        // drop the write handles before removing the directory: on Windows an
        // open file handle can block `remove_dir_all` (depending on share
        // mode), leaving orphaned `.part` files behind — harmless on Unix.
        // Mirrors the explicit drop in `commit`.
        let Self { dir, files } = self;
        drop(files);
        let _ = fs::remove_dir_all(&dir).await;
    }

    /// Flush and verify every file's size and SHA-256 against `hashes`, without
    /// publishing the final names. Leaves the verified `.part` files staged so a
    /// held batch can be committed later (on user accept) or removed (on
    /// decline) — see [`Self::commit`] / [`Self::abort`]. Finalizes each hasher,
    /// so this must be called at most once per batch.
    pub async fn verify(&mut self, hashes: &[[u8; 32]]) -> Result<(), TransferError> {
        if hashes.len() != self.files.len() {
            return Err(TransferError::Rejected(format!(
                "hash count {} != file count {}",
                hashes.len(),
                self.files.len()
            )));
        }
        for (f, expected_hash) in self.files.iter_mut().zip(hashes) {
            f.file.flush().await?;
            if f.written != f.expected {
                return Err(TransferError::SizeMismatch {
                    name: f.name.clone(),
                    expected: f.expected,
                    actual: f.written,
                });
            }
            let actual: [u8; 32] = std::mem::take(&mut f.hasher).finalize().into();
            if &actual != expected_hash {
                return Err(TransferError::HashMismatch {
                    name: f.name.clone(),
                });
            }
        }
        Ok(())
    }

    /// Publish a verified batch by atomically renaming each `.part` to its final
    /// name, returning those paths. Must only be called after [`Self::verify`]
    /// has succeeded. On a rename error the whole directory is removed so a
    /// partially-published batch never leaks.
    pub async fn commit(self) -> Result<Vec<PathBuf>, TransferError> {
        let Self { dir, files } = self;
        let mut paths = Vec::with_capacity(files.len());
        let mut files = files.into_iter();
        while let Some(f) = files.next() {
            // drop the write handle before renaming: on Windows a `MoveFile`
            // can fail while a handle is still open, depending on share mode
            // (harmless on Unix). The bytes were already flushed in `verify`.
            let IncomingFile {
                tmp_path,
                final_path,
                file,
                ..
            } = f;
            drop(file);
            if let Err(e) = fs::rename(&tmp_path, &final_path).await {
                // close the handles of the not-yet-renamed files before removing
                // the directory, else `remove_dir_all` can fail on Windows and
                // leak the remaining `.part` files (same reason as `abort`).
                drop(files);
                let _ = fs::remove_dir_all(&dir).await;
                return Err(e.into());
            }
            paths.push(final_path);
        }
        Ok(paths)
    }
}

/// Create a unique directory under `base` for a batch (appends a counter on the
/// rare collision so concurrent batches never clobber each other).
async fn unique_dir(base: &Path, batch: u64) -> io::Result<PathBuf> {
    fs::create_dir_all(base).await?;
    for suffix in 0..1000 {
        let candidate = if suffix == 0 {
            base.join(format!("batch-{batch}"))
        } else {
            base.join(format!("batch-{batch}-{suffix}"))
        };
        match fs::create_dir(&candidate).await {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique batch directory",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_base() -> PathBuf {
        std::env::temp_dir().join(format!(
            "mh-transfer-test-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// A full round-trip: stream two files, replay the resulting messages into
    /// an `IncomingBatch`, and confirm the bytes (and hashes) match.
    #[tokio::test]
    async fn round_trip_two_files() {
        let src = unique_base();
        fs::create_dir_all(&src).await.unwrap();
        let a = src.join("a.txt");
        let b = src.join("b.bin");
        fs::write(&a, b"hello world").await.unwrap();
        fs::write(&b, vec![7u8; FILE_CHUNK_SIZE * 2 + 5])
            .await
            .unwrap();

        let mut msgs = Vec::new();
        let n = stream_files(42, &[a.clone(), b.clone()], |m| {
            msgs.push(m);
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
        assert_eq!(n, 2);

        let dst = unique_base();
        let mut batch: Option<IncomingBatch> = None;
        let mut out = Vec::new();
        for m in msgs {
            match m {
                DataMsg::FileOffer { batch: id, files } => {
                    batch = Some(IncomingBatch::new(&dst, id, &files).await.unwrap());
                }
                DataMsg::FileChunk { index, bytes, .. } => {
                    batch
                        .as_mut()
                        .unwrap()
                        .write_chunk(index, &bytes)
                        .await
                        .unwrap();
                }
                DataMsg::FileEnd { hashes, .. } => {
                    out = batch.take().unwrap().finish(&hashes).await.unwrap();
                }
                _ => panic!("unexpected message"),
            }
        }

        assert_eq!(out.len(), 2);
        assert_eq!(fs::read(&out[0]).await.unwrap(), b"hello world");
        assert_eq!(
            fs::read(&out[1]).await.unwrap().len(),
            FILE_CHUNK_SIZE * 2 + 5
        );

        fs::remove_dir_all(&src).await.ok();
        fs::remove_dir_all(&dst).await.ok();
    }

    /// A corrupted chunk must fail hash verification and remove the directory.
    #[tokio::test]
    async fn corrupt_payload_rejected() {
        let dst = unique_base();
        let files = vec![FileMeta {
            name: "x.bin".into(),
            size: 4,
        }];
        let mut batch = IncomingBatch::new(&dst, 1, &files).await.unwrap();
        batch.write_chunk(0, b"abcd").await.unwrap();
        // a hash that does not match "abcd"
        let err = batch.finish(&[[0u8; 32]]).await.unwrap_err();
        assert!(matches!(err, TransferError::HashMismatch { .. }));
        // directory cleaned up on failure
        assert!(!dst.join("batch-1").exists());
        fs::remove_dir_all(&dst).await.ok();
    }

    /// Two files with the same basename in one batch must not clobber.
    #[tokio::test]
    async fn duplicate_names_disambiguated() {
        let dst = unique_base();
        let files = vec![
            FileMeta {
                name: "dup.txt".into(),
                size: 1,
            },
            FileMeta {
                name: "dup.txt".into(),
                size: 1,
            },
        ];
        let mut batch = IncomingBatch::new(&dst, 7, &files).await.unwrap();
        batch.write_chunk(0, b"a").await.unwrap();
        batch.write_chunk(1, b"b").await.unwrap();
        let h_a: [u8; 32] = Sha256::digest(b"a").into();
        let h_b: [u8; 32] = Sha256::digest(b"b").into();
        let paths = batch.finish(&[h_a, h_b]).await.unwrap();
        assert_eq!(paths.len(), 2);
        assert_ne!(paths[0], paths[1]);
        assert!(paths.iter().all(|p| p.exists()));
        fs::remove_dir_all(&dst).await.ok();
    }

    /// A pre-disambiguated name colliding with a generated one must still
    /// resolve to three distinct files (regression for the disambiguation loop).
    #[tokio::test]
    async fn disambiguation_avoids_secondary_collision() {
        let dst = unique_base();
        let files = vec![
            FileMeta {
                name: "file-1.txt".into(),
                size: 1,
            },
            FileMeta {
                name: "file.txt".into(),
                size: 1,
            },
            FileMeta {
                name: "file.txt".into(),
                size: 1,
            },
        ];
        let mut batch = IncomingBatch::new(&dst, 9, &files).await.unwrap();
        batch.write_chunk(0, b"a").await.unwrap();
        batch.write_chunk(1, b"b").await.unwrap();
        batch.write_chunk(2, b"c").await.unwrap();
        let hashes = [
            Sha256::digest(b"a").into(),
            Sha256::digest(b"b").into(),
            Sha256::digest(b"c").into(),
        ];
        let paths = batch.finish(&hashes).await.unwrap();
        assert_eq!(paths.len(), 3);
        let unique: std::collections::HashSet<_> = paths.iter().collect();
        assert_eq!(unique.len(), 3, "all final paths must be distinct");
        fs::remove_dir_all(&dst).await.ok();
    }

    /// An offer whose declared sizes wrap past `u64::MAX` must still be rejected
    /// by the size cap rather than passing via wrapping addition.
    #[tokio::test]
    async fn oversized_offer_via_overflow_rejected() {
        let dst = unique_base();
        let files = vec![
            FileMeta {
                name: "a".into(),
                size: u64::MAX / 2 + 1,
            },
            FileMeta {
                name: "b".into(),
                size: u64::MAX / 2 + 1,
            },
        ];
        match IncomingBatch::new(&dst, 11, &files).await {
            Err(TransferError::Rejected(_)) => {}
            other => panic!("expected Rejected, got {:?}", other.err()),
        }
        fs::remove_dir_all(&dst).await.ok();
    }

    /// The `verify` / `commit` split backs the `accept_files = prompt` hold:
    /// after `verify` the bytes are staged (correct metadata, nothing published
    /// under the final names yet); `commit` then publishes them atomically.
    #[tokio::test]
    async fn verify_holds_then_commit_publishes() {
        let dst = unique_base();
        let files = vec![
            FileMeta {
                name: "held.txt".into(),
                size: 5,
            },
            FileMeta {
                name: "held.bin".into(),
                size: 3,
            },
        ];
        let mut batch = IncomingBatch::new(&dst, 3, &files).await.unwrap();
        batch.write_chunk(0, b"hello").await.unwrap();
        batch.write_chunk(1, b"abc").await.unwrap();

        // metadata accessors used to populate the frontend prompt
        assert_eq!(batch.file_count(), 2);
        assert_eq!(batch.total_bytes(), 8);
        assert_eq!(batch.file_names(), vec!["held.txt", "held.bin"]);

        let h0: [u8; 32] = Sha256::digest(b"hello").into();
        let h1: [u8; 32] = Sha256::digest(b"abc").into();
        batch.verify(&[h0, h1]).await.unwrap();

        // verified but unpublished: final names absent, staged dir present
        let final0 = dst.join("batch-3").join("held.txt");
        let final1 = dst.join("batch-3").join("held.bin");
        assert!(!final0.exists());
        assert!(!final1.exists());
        assert!(dst.join("batch-3").exists());

        let paths = batch.commit().await.unwrap();
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().all(|p| p.exists()));
        assert_eq!(fs::read(&paths[0]).await.unwrap(), b"hello");

        fs::remove_dir_all(&dst).await.ok();
    }

    /// Declining a held batch (drop it via `abort` instead of `commit`) leaves
    /// nothing on disk, even though the bytes had already been verified.
    #[tokio::test]
    async fn verified_then_aborted_leaves_nothing() {
        let dst = unique_base();
        let files = vec![FileMeta {
            name: "secret.txt".into(),
            size: 4,
        }];
        let mut batch = IncomingBatch::new(&dst, 9, &files).await.unwrap();
        batch.write_chunk(0, b"data").await.unwrap();
        let h: [u8; 32] = Sha256::digest(b"data").into();
        batch.verify(&[h]).await.unwrap();
        // user declines (or the held-batch TTL expires)
        batch.abort().await;
        assert!(!dst.join("batch-9").exists());
        fs::remove_dir_all(&dst).await.ok();
    }

    #[test]
    fn rejects_path_traversal_names() {
        assert!(
            sanitize_name("../../etc/passwd")
                .map(|s| s == "passwd")
                .unwrap_or(false)
        );
        assert_eq!(sanitize_name("/abs/evil"), Some("evil".to_string()));
        assert_eq!(sanitize_name(".."), None);
        assert_eq!(sanitize_name(""), None);
    }
}
