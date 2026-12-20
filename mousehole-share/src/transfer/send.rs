//! Reading files and streaming them to peers.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use local_channel::mpsc::Sender;
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::io::AsyncReadExt;
use tokio::task::spawn_local;

use super::batch::check_limits;
use crate::manager::ShareEvent;
use crate::peers::MessageQueue;
use crate::protocol::{DataMsg, FILE_CHUNK_SIZE, FileHash, FileMeta};

/// Stream `paths` to all `peers` in a background task and report the outcome as an event.
///
/// The queues are bounded, so files are read only as fast as the slowest peer takes them. A peer
/// that disconnects is dropped, and the others still get the whole batch.
pub fn spawn_send(
    batch: u64,
    paths: Vec<PathBuf>,
    mut peers: Vec<MessageQueue>,
    events: Sender<ShareEvent>,
) {
    spawn_local(async move {
        let (files, skipped) = regular_files(&paths).await;
        let result = stream_files(batch, files, async |msg| {
            let msg = Arc::new(msg);
            let mut connected = Vec::with_capacity(peers.len());
            for peer in peers.drain(..) {
                if peer.send(msg.clone()).await.is_ok() {
                    connected.push(peer);
                }
            }
            peers = connected;
            if peers.is_empty() {
                return Err(io::Error::other(
                    "the connection was lost before everything was sent",
                ));
            }
            Ok(())
        })
        .await;
        let event = match result {
            Ok(0) => ShareEvent::FilesSendFailed(
                list_skipped(&skipped).unwrap_or_else(|| "no files were chosen".into()),
            ),
            Ok(count) => ShareEvent::FilesSent {
                count,
                skipped: list_skipped(&skipped),
            },
            Err(e) => ShareEvent::FilesSendFailed(e.to_string()),
        };
        let _ = events.send(event);
    });
}

/// Name the files that are not sent, with the reason for each. `None` if there are none.
fn list_skipped(skipped: &[String]) -> Option<String> {
    /// more would not fit into a message
    const MAX_LISTED: usize = 3;
    if skipped.is_empty() {
        return None;
    }
    let mut list = skipped[..skipped.len().min(MAX_LISTED)].join(", ");
    if skipped.len() > MAX_LISTED {
        list.push_str(&format!(" and {} more", skipped.len() - MAX_LISTED));
    }
    Some(list)
}

/// Read `files` and pass the messages of one batch to `emit`. Returns the number of files sent.
async fn stream_files(
    batch: u64,
    files: Vec<(&Path, FileMeta)>,
    mut emit: impl AsyncFnMut(DataMsg) -> io::Result<()>,
) -> io::Result<usize> {
    if files.is_empty() {
        return Ok(0);
    }
    let (paths, files): (Vec<&Path>, Vec<FileMeta>) = files.into_iter().unzip();
    // the receiver would refuse the offer and cannot tell us
    check_limits(&files).map_err(io::Error::other)?;
    emit(DataMsg::FileOffer {
        batch,
        files: files.clone(),
    })
    .await?;

    let mut hashes = Vec::with_capacity(files.len());
    for (index, (path, meta)) in paths.into_iter().zip(&files).enumerate() {
        match stream_file(batch, index as u32, path, meta.size, &mut emit).await {
            Ok(hash) => hashes.push(hash),
            Err(e) => {
                // without hashes the receiver rejects the batch and deletes the partial files
                let hashes = Vec::new();
                let _ = emit(DataMsg::FileEnd { batch, hashes }).await;
                return Err(e);
            }
        }
    }
    emit(DataMsg::FileEnd { batch, hashes }).await?;
    Ok(files.len())
}

/// The files among `paths` that can be sent, and a description for the user of each other path. The
/// files may be gone by now: they were chosen or copied at some earlier time.
async fn regular_files(paths: &[PathBuf]) -> (Vec<(&Path, FileMeta)>, Vec<String>) {
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for path in paths {
        match file_meta(path).await {
            Ok(meta) => files.push((path.as_path(), meta)),
            Err(reason) => {
                log::warn!("not sending {path:?}: {reason}");
                let name = path.file_name().unwrap_or(path.as_os_str());
                skipped.push(format!("{} ({reason})", name.to_string_lossy()));
            }
        }
    }
    (files, skipped)
}

/// The name and size of a file, or why it cannot be sent.
async fn file_meta(path: &Path) -> Result<FileMeta, String> {
    let metadata = fs::metadata(path).await.map_err(|e| describe(&e))?;
    if metadata.is_dir() {
        return Err("folders cannot be sent".into());
    }
    if !metadata.is_file() {
        return Err("not a regular file".into());
    }
    // Once the files are announced, one that cannot be opened makes the whole batch fail.
    fs::File::open(path).await.map_err(|e| describe(&e))?;
    let name = path.file_name().and_then(|n| n.to_str());
    Ok(FileMeta {
        name: name.ok_or("its name is not valid")?.to_owned(),
        size: metadata.len(),
    })
}

fn describe(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::NotFound => "it no longer exists".into(),
        io::ErrorKind::PermissionDenied => "Mousehole is not allowed to read it".into(),
        _ => error.to_string(),
    }
}

/// Send exactly `size` bytes of a file, the amount that was offered. The receiver rejects
/// anything else, and a log file for example may grow while it is being sent.
async fn stream_file(
    batch: u64,
    index: u32,
    path: &Path,
    size: u64,
    emit: &mut impl AsyncFnMut(DataMsg) -> io::Result<()>,
) -> io::Result<FileHash> {
    let mut file = fs::File::open(path).await?.take(size);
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
            index,
            bytes: buf[..n].to_vec(),
        })
        .await?;
    }
    if file.limit() > 0 {
        let message = format!("{} became shorter while it was sent", path.display());
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, message));
    }
    Ok(hasher.finalize().into())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::testing::TestDir;
    use local_channel::mpsc::channel;
    use tokio::sync::mpsc;
    use tokio::task::LocalSet;

    /// All messages that sending `paths` produces.
    pub async fn messages(batch: u64, paths: &[PathBuf]) -> Vec<DataMsg> {
        let mut messages = Vec::new();
        let (files, _) = regular_files(paths).await;
        stream_files(batch, files, async |msg| {
            messages.push(msg);
            Ok(())
        })
        .await
        .unwrap();
        messages
    }

    fn sent_bytes(messages: &[DataMsg]) -> usize {
        let len = |msg: &DataMsg| match msg {
            DataMsg::FileChunk { bytes, .. } => bytes.len(),
            _ => 0,
        };
        messages.iter().map(len).sum()
    }

    /// Stream one file and replace its contents right after it was offered.
    async fn stream_while_changing(
        path: PathBuf,
        contents: &[u8],
    ) -> (io::Result<usize>, Vec<DataMsg>) {
        let mut messages = Vec::new();
        let (files, _) = regular_files(std::slice::from_ref(&path)).await;
        let result = stream_files(0, files, async |msg| {
            if matches!(msg, DataMsg::FileOffer { .. }) {
                std::fs::write(&path, contents)?;
            }
            messages.push(msg);
            Ok(())
        })
        .await;
        (result, messages)
    }

    #[tokio::test]
    async fn files_that_cannot_be_sent_are_named() {
        LocalSet::new()
            .run_until(async {
                let dir = TestDir::new();
                let file = dir.file("a.txt", b"data");
                let gone = dir.join("gone.txt");
                let folder = dir.join("photos");
                std::fs::create_dir(&folder).unwrap();
                let (queue, _peer) = mpsc::channel(8);
                let (events, mut event_rx) = channel();

                let paths = vec![gone.clone(), file, folder];
                spawn_send(0, paths, vec![queue.clone()], events.clone());
                let Some(ShareEvent::FilesSent { count, skipped }) = event_rx.recv().await else {
                    panic!("one file can be sent");
                };
                assert_eq!(count, 1);
                assert_eq!(
                    skipped.unwrap(),
                    "gone.txt (it no longer exists), photos (folders cannot be sent)"
                );

                spawn_send(1, vec![gone], vec![queue], events);
                let event = event_rx.recv().await;
                let Some(ShareEvent::FilesSendFailed(reason)) = event else {
                    panic!("nothing can be sent");
                };
                assert_eq!(reason, "gone.txt (it no longer exists)");
            })
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_file_does_not_stop_the_others() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new();
        let paths = [dir.file("secret", b"x"), dir.file("a.txt", b"x")];
        std::fs::set_permissions(&paths[0], PermissionsExt::from_mode(0o000)).unwrap();
        if std::fs::File::open(&paths[0]).is_ok() {
            return; // root may read everything
        }
        let (files, skipped) = regular_files(&paths).await;
        assert_eq!(files.len(), 1);
        assert_eq!(skipped, ["secret (Mousehole is not allowed to read it)"]);
    }

    #[test]
    fn only_a_few_skipped_files_are_listed() {
        assert_eq!(list_skipped(&[]), None);
        let names: Vec<_> = (0..5).map(|i| i.to_string()).collect();
        assert_eq!(list_skipped(&names[..3]).unwrap(), "0, 1, 2");
        assert_eq!(list_skipped(&names).unwrap(), "0, 1, 2 and 2 more");
    }

    #[tokio::test]
    async fn growing_file_is_sent_up_to_the_offered_size() {
        let dir = TestDir::new();
        let path = dir.file("log.txt", b"12345");
        let (result, messages) = stream_while_changing(path, b"1234567").await;
        assert_eq!(result.unwrap(), 1);
        assert_eq!(sent_bytes(&messages), 5);
    }

    #[tokio::test]
    async fn more_than_the_receiver_accepts_is_not_sent() {
        let dir = TestDir::new();
        let path = dir.file("large.bin", b"");
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        // the file has a size but takes no space on disk
        file.set_len(9 << 30).unwrap();
        let mut messages = 0;
        let paths = [path];
        let (files, _) = regular_files(&paths).await;
        let result = stream_files(0, files, async |_| {
            messages += 1;
            Ok(())
        })
        .await;
        assert!(result.unwrap_err().to_string().contains("8 GiB"));
        assert_eq!(messages, 0);
    }

    #[tokio::test]
    async fn failure_after_the_offer_ends_the_batch_without_hashes() {
        let dir = TestDir::new();
        let path = dir.file("a.txt", b"12345");
        let (result, messages) = stream_while_changing(path, b"1").await;
        assert!(result.is_err());
        let end = DataMsg::FileEnd {
            batch: 0,
            hashes: vec![],
        };
        assert_eq!(messages.last(), Some(&end));
    }

    #[tokio::test]
    async fn disconnect_during_transfer_is_reported_as_failure() {
        LocalSet::new()
            .run_until(async {
                let dir = TestDir::new();
                let path = dir.file("a.bin", &[0; FILE_CHUNK_SIZE * 4]);
                let (queue, mut peer) = mpsc::channel(1);
                let (events, mut event_rx) = channel();

                spawn_send(0, vec![path], vec![queue], events);
                peer.recv().await.unwrap();
                drop(peer);

                let event = event_rx.recv().await;
                assert!(matches!(event, Some(ShareEvent::FilesSendFailed(_))));
            })
            .await;
    }

    #[tokio::test]
    async fn one_disconnected_peer_does_not_stop_the_others() {
        LocalSet::new()
            .run_until(async {
                let dir = TestDir::new();
                let path = dir.file("a.txt", b"data");
                let (gone, _) = mpsc::channel(1);
                let (queue, mut peer) = mpsc::channel(8);
                let (events, mut event_rx) = channel();

                spawn_send(0, vec![path], vec![gone, queue], events);

                let event = event_rx.recv().await;
                assert!(matches!(
                    event,
                    Some(ShareEvent::FilesSent {
                        count: 1,
                        skipped: None
                    })
                ));
                let mut received = 0;
                while peer.recv().await.is_some() {
                    received += 1;
                }
                assert_eq!(received, 3, "offer, chunk and end");
            })
            .await;
    }
}
