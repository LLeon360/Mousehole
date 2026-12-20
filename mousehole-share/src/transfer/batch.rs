//! Writing one received batch to disk.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::AsyncWriteExt;

use crate::protocol::{FileHash, FileMeta};

/// Limits on one batch, so that a faulty peer cannot fill the disk.
const MAX_BATCH_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_BATCH_FILES: usize = 10_000;

/// Why a batch was not received. The messages are shown to the user.
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("{}", describe_io_error(.0))]
    Io(#[from] io::Error),
    #[error("{0}")]
    Rejected(String),
    #[error("{name:?} has {actual} bytes instead of {expected}")]
    SizeMismatch {
        name: String,
        expected: u64,
        actual: u64,
    },
    #[error("{name:?} was damaged on the way")]
    HashMismatch { name: String },
}

impl TransferError {
    pub fn rejected(reason: impl Into<String>) -> Self {
        Self::Rejected(reason.into())
    }
}

fn describe_io_error(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::StorageFull => "the disk is full".into(),
        _ => format!("they could not be saved ({error})"),
    }
}

/// Check the number and the total size of files that are sent together.
pub fn check_limits(files: &[FileMeta]) -> Result<(), TransferError> {
    if files.len() > MAX_BATCH_FILES {
        return Err(TransferError::rejected(format!(
            "these are {} files, and at most {MAX_BATCH_FILES} can be sent at once",
            files.len()
        )));
    }
    // a plain sum could overflow to a small number
    let total = files.iter().fold(0u64, |sum, f| sum.saturating_add(f.size));
    if total > MAX_BATCH_BYTES {
        return Err(TransferError::rejected(format!(
            "together they are larger than {} GiB, the most that can be sent at once",
            MAX_BATCH_BYTES >> 30
        )));
    }
    Ok(())
}

/// A batch in its own directory, with each file under a temporary name until [`Self::commit`].
///
/// Dropping it leaves the files on disk. Call [`Self::abort`] to remove them.
#[derive(Debug)]
pub struct IncomingBatch {
    dir: PathBuf,
    files: Vec<IncomingFile>,
    /// The file being written, by index. Only one is open at a time, because a batch may have
    /// more files than a process may open.
    open: Option<(usize, fs::File)>,
}

#[derive(Debug)]
struct IncomingFile {
    name: String,
    tmp_path: PathBuf,
    final_path: PathBuf,
    expected: u64,
    written: u64,
    hasher: Sha256,
}

impl IncomingBatch {
    /// Check an offer and create a directory under `base` with an empty temporary file for each
    /// entry.
    pub async fn new(base: &Path, batch: u64, offer: &[FileMeta]) -> Result<Self, TransferError> {
        if offer.is_empty() {
            return Err(TransferError::rejected("the list of files was empty"));
        }
        check_limits(offer)?;
        let names = local_names(offer)?;

        let dir = create_unique_dir(base, batch).await?;
        let files = names
            .into_iter()
            .zip(offer)
            .map(|(name, meta)| IncomingFile {
                tmp_path: dir.join(tmp_name(&name)),
                final_path: dir.join(&name),
                name,
                expected: meta.size,
                written: 0,
                hasher: Sha256::new(),
            })
            .collect();
        let batch = Self {
            dir,
            files,
            open: None,
        };
        for file in &batch.files {
            if let Err(e) = fs::File::create(&file.tmp_path).await {
                batch.abort().await;
                return Err(e.into());
            }
        }
        Ok(batch)
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.expected).sum()
    }

    pub fn file_names(&self) -> Vec<String> {
        self.files.iter().map(|f| f.name.clone()).collect()
    }

    /// Append a chunk to the file at `index`.
    pub async fn write_chunk(&mut self, index: u32, bytes: &[u8]) -> Result<(), TransferError> {
        let index = index as usize;
        let file = self
            .files
            .get_mut(index)
            .ok_or_else(|| TransferError::rejected("more files arrived than were announced"))?;
        let written = file.written + bytes.len() as u64;
        if written > file.expected {
            return Err(file.size_mismatch(written));
        }
        let mut handle = match self.open.take() {
            Some((open_index, handle)) if open_index == index => handle,
            other => {
                close(other).await?;
                let mut append = fs::OpenOptions::new();
                append.append(true).open(&file.tmp_path).await?
            }
        };
        let result = handle.write_all(bytes).await;
        self.open = Some((index, handle));
        result?;
        file.hasher.update(bytes);
        file.written = written;
        Ok(())
    }

    /// Check every file against its offered size and `hashes`. Call this once, before
    /// [`Self::commit`].
    pub async fn verify(&mut self, hashes: &[FileHash]) -> Result<(), TransferError> {
        close(self.open.take()).await?;
        if hashes.is_empty() {
            let reason = "the other computer could not read all of them";
            return Err(TransferError::rejected(reason));
        }
        if hashes.len() != self.files.len() {
            return Err(TransferError::rejected("some checksums are missing"));
        }
        for (file, expected_hash) in self.files.iter_mut().zip(hashes) {
            if file.written != file.expected {
                return Err(file.size_mismatch(file.written));
            }
            let actual: FileHash = std::mem::take(&mut file.hasher).finalize().into();
            if &actual != expected_hash {
                let name = file.name.clone();
                return Err(TransferError::HashMismatch { name });
            }
        }
        Ok(())
    }

    /// Rename the files to their final names and return the paths. If one fails, the whole batch
    /// is removed.
    pub async fn commit(self) -> Result<Vec<PathBuf>, TransferError> {
        for file in &self.files {
            if let Err(e) = fs::rename(&file.tmp_path, &file.final_path).await {
                self.abort().await;
                return Err(e.into());
            }
        }
        Ok(self.files.into_iter().map(|f| f.final_path).collect())
    }

    /// Delete the batch directory.
    pub async fn abort(self) {
        // Windows may refuse to delete a directory that contains an open file
        let _ = close(self.open).await;
        if let Err(e) = fs::remove_dir_all(&self.dir).await {
            log::warn!("could not remove {}: {e}", self.dir.display());
        }
    }
}

impl IncomingFile {
    fn size_mismatch(&self, actual: u64) -> TransferError {
        TransferError::SizeMismatch {
            name: self.name.clone(),
            expected: self.expected,
            actual,
        }
    }
}

/// `tokio` writes files in the background, so an error may only show when flushing.
async fn close(open: Option<(usize, fs::File)>) -> io::Result<()> {
    match open {
        Some((_, mut file)) => file.flush().await,
        None => Ok(()),
    }
}

fn tmp_name(name: &str) -> String {
    format!(".{name}.part")
}

/// Choose a distinct local file name for each offered file.
fn local_names(offer: &[FileMeta]) -> Result<Vec<String>, TransferError> {
    // Windows and macOS usually ignore case in file names, so `a.txt` and `A.txt` collide there
    let key = |name: &str| name.to_lowercase();
    let mut used: HashSet<String> = HashSet::new();
    let mut names = Vec::with_capacity(offer.len());
    for (index, file) in offer.iter().enumerate() {
        let wanted = sanitize_name(&file.name).ok_or_else(|| {
            TransferError::rejected(format!("{:?} is not a file name", file.name))
        })?;
        let mut name = wanted.clone();
        let mut suffix = index;
        // an offered name may also equal the temporary name of another file
        while used.contains(&key(&name)) || used.contains(&key(&tmp_name(&name))) {
            name = with_suffix(&wanted, suffix);
            suffix += 1;
        }
        used.insert(key(&name));
        used.insert(key(&tmp_name(&name)));
        names.push(name);
    }
    Ok(names)
}

/// Strip directories from a name sent by a peer, so that it cannot write outside the batch
/// directory. Returns `None` if nothing usable is left.
fn sanitize_name(name: &str) -> Option<String> {
    let name = Path::new(name).file_name()?.to_str()?;
    Some(if cfg!(windows) {
        windows_name(name)
    } else {
        name.to_owned()
    })
}

/// Change a file name from another system to one that Windows accepts.
///
/// Some of the other names do not fail but do something else: `a.txt:b` is a hidden part of
/// `a.txt`, and `con.txt` is the console.
fn windows_name(name: &str) -> String {
    let mut name: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\x1f' => '_',
            c => c,
        })
        .collect();
    // Windows drops dots and spaces at the end
    name.truncate(name.trim_end_matches(['.', ' ']).len());
    let stem = name.split('.').next().unwrap_or_default();
    if name.is_empty() || is_windows_device(stem.trim_end()) {
        name.insert(0, '_');
    }
    name
}

/// Whether Windows reserves this name for a device, whatever extension follows it.
fn is_windows_device(stem: &str) -> bool {
    let stem = stem.to_ascii_uppercase();
    match stem.strip_prefix("COM").or(stem.strip_prefix("LPT")) {
        Some(port) => {
            let mut chars = port.chars();
            matches!(chars.next(), Some('0'..='9' | '¹' | '²' | '³')) && chars.next().is_none()
        }
        None => matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ),
    }
}

/// Insert a number before the extension: `report.pdf` becomes `report-2.pdf`.
fn with_suffix(name: &str, suffix: usize) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}-{suffix}.{ext}"),
        _ => format!("{name}-{suffix}"),
    }
}

/// Batch ids start over when the sender restarts, so the directory may exist from earlier.
async fn create_unique_dir(base: &Path, batch: u64) -> io::Result<PathBuf> {
    fs::create_dir_all(base).await?;
    for suffix in 0..1000 {
        let candidate = match suffix {
            0 => base.join(format!("batch-{batch}")),
            _ => base.join(format!("batch-{batch}-{suffix}")),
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
    use crate::testing::TestDir;

    fn offer(files: &[(&str, u64)]) -> Vec<FileMeta> {
        files
            .iter()
            .map(|&(name, size)| FileMeta {
                name: name.into(),
                size,
            })
            .collect()
    }

    fn names(files: &[&str]) -> Vec<String> {
        let files: Vec<_> = files.iter().map(|&name| (name, 0)).collect();
        local_names(&offer(&files)).unwrap()
    }

    fn hash(bytes: &[u8]) -> FileHash {
        Sha256::digest(bytes).into()
    }

    #[tokio::test]
    async fn files_appear_under_their_names_only_after_commit() {
        let dir = TestDir::new();
        let files = offer(&[("a.txt", 5), ("empty", 0), ("b.bin", 3)]);
        let mut batch = IncomingBatch::new(&dir, 3, &files).await.unwrap();
        // chunks of different files may alternate
        batch.write_chunk(0, b"he").await.unwrap();
        batch.write_chunk(2, b"abc").await.unwrap();
        batch.write_chunk(0, b"llo").await.unwrap();
        assert_eq!(batch.file_names(), ["a.txt", "empty", "b.bin"]);
        assert_eq!(batch.total_bytes(), 8);

        let hashes = [hash(b"hello"), hash(b""), hash(b"abc")];
        batch.verify(&hashes).await.unwrap();
        assert!(!dir.join("batch-3/a.txt").exists());

        let paths = batch.commit().await.unwrap();
        let contents: Vec<_> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
        assert_eq!(contents, [&b"hello"[..], b"", b"abc"]);
    }

    #[tokio::test]
    async fn wrong_contents_are_rejected() {
        let dir = TestDir::new();
        let files = offer(&[("a.bin", 4)]);

        let mut corrupt = IncomingBatch::new(&dir, 0, &files).await.unwrap();
        corrupt.write_chunk(0, b"abcd").await.unwrap();
        let err = corrupt.verify(&[hash(b"other")]).await.unwrap_err();
        assert!(matches!(err, TransferError::HashMismatch { .. }));

        let mut truncated = IncomingBatch::new(&dir, 1, &files).await.unwrap();
        truncated.write_chunk(0, b"ab").await.unwrap();
        let err = truncated.verify(&[hash(b"ab")]).await.unwrap_err();
        assert!(matches!(err, TransferError::SizeMismatch { .. }));

        let mut oversized = IncomingBatch::new(&dir, 2, &files).await.unwrap();
        let err = oversized.write_chunk(0, b"abcde").await.unwrap_err();
        assert!(matches!(err, TransferError::SizeMismatch { .. }));

        let mut cancelled = IncomingBatch::new(&dir, 3, &files).await.unwrap();
        let err = cancelled.verify(&[]).await.unwrap_err();
        assert!(matches!(err, TransferError::Rejected(_)));

        for batch in [corrupt, truncated, oversized, cancelled] {
            batch.abort().await;
        }
        assert!(dir.is_empty());
    }

    #[tokio::test]
    async fn unacceptable_offers_leave_nothing_on_disk() {
        let dir = TestDir::new();
        let offers = [
            vec![],
            offer(&[("a", u64::MAX / 2 + 1), ("b", u64::MAX / 2 + 1)]),
            offer(&[("fine.txt", 1), ("..", 1)]),
            offer(&vec![("a", 0); MAX_BATCH_FILES + 1]),
        ];
        for files in offers {
            let err = IncomingBatch::new(&dir, 0, &files).await.unwrap_err();
            assert!(matches!(err, TransferError::Rejected(_)));
        }
        assert!(dir.is_empty());
    }

    /// The name fits the limit of the file system, but the longer temporary name does not.
    #[cfg(unix)]
    #[tokio::test]
    async fn failure_to_create_a_file_leaves_nothing_on_disk() {
        let dir = TestDir::new();
        let files = offer(&[("a.txt", 1), (&"x".repeat(255), 1)]);
        let err = IncomingBatch::new(&dir, 0, &files).await.unwrap_err();
        assert!(matches!(err, TransferError::Io(_)));
        assert!(dir.is_empty());
    }

    #[test]
    fn colliding_names_are_made_distinct() {
        assert_eq!(names(&["a.txt", "a.txt"]), ["a.txt", "a-1.txt"]);
        assert_eq!(names(&["A.txt", "a.txt"]), ["A.txt", "a-1.txt"]);
        // the generated name is itself taken
        assert_eq!(
            names(&["a-2.txt", "a.txt", "a.txt"]),
            ["a-2.txt", "a.txt", "a-3.txt"]
        );
        // the temporary name of `x` is `.x.part`
        assert_eq!(names(&["x", ".x.part"]), ["x", ".x-1.part"]);
        assert_eq!(names(&[".x.part", "x"]), [".x.part", "x-1"]);
    }

    #[test]
    fn full_disk_is_named_as_the_reason() {
        let error = TransferError::from(io::Error::from(io::ErrorKind::StorageFull));
        assert_eq!(error.to_string(), "the disk is full");
    }

    #[test]
    fn names_are_changed_to_what_windows_allows() {
        for (name, expected) in [
            ("report 12:30.pdf", "report 12_30.pdf"),
            ("a.txt:hidden", "a.txt_hidden"),
            ("<a> \"b\" | c/d\\e?*\t", "_a_ _b_ _ c_d_e___"),
            ("con.txt", "_con.txt"),
            ("Com1", "_Com1"),
            ("LPT³.tar.gz", "_LPT³.tar.gz"),
            ("nul .txt", "_nul .txt"),
            ("CONOUT$", "_CONOUT$"),
            ("ends with a dot.", "ends with a dot"),
            ("con. .", "_con"),
            ("...", "_"),
        ] {
            assert_eq!(windows_name(name), expected);
        }
        for name in [
            "report.pdf",
            ".profile",
            "console.txt",
            "com10",
            "héllo 🌍.txt",
        ] {
            assert_eq!(windows_name(name), name);
        }
    }

    #[test]
    fn directories_are_stripped_from_names() {
        assert_eq!(sanitize_name("../../etc/passwd").unwrap(), "passwd");
        assert_eq!(sanitize_name("/abs/evil").unwrap(), "evil");
        assert_eq!(sanitize_name(".."), None);
        assert_eq!(sanitize_name("."), None);
        assert_eq!(sanitize_name("/"), None);
        assert_eq!(sanitize_name(""), None);
    }
}
