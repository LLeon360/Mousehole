//! Batches being received from peers, and complete ones waiting for the user to accept them.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use local_channel::mpsc::Sender;
use tokio::sync::mpsc;
use tokio::task::spawn_local;

use super::batch::{IncomingBatch, TransferError};
use crate::manager::{FileOfferExpiredReason, HeldOffer, ShareEvent};
use crate::protocol::{FileHash, FileMeta};

/// How long a complete batch waits for the user's answer before it is deleted.
const HELD_BATCH_TTL: Duration = Duration::from_secs(120);

/// Limit on unfinished and held batches per peer, so that offers which are never completed or
/// answered cannot pile up on disk.
const MAX_INFLIGHT_BATCHES_PER_PEER: usize = 16;

/// Chunks that may wait for the disk, per batch (2 MiB at 64 KiB each). When the queue is full the
/// peer is throttled.
const INBOUND_CHUNK_BOUND: usize = 32;

/// Batch ids are chosen by the sender and only unique for that peer.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct BatchKey {
    fingerprint: String,
    batch: u64,
}

pub struct IncomingFiles {
    dest_dir: PathBuf,
    /// ask the user before a batch is committed
    prompt: bool,
    assemblers: HashMap<BatchKey, Assembler>,
    held: HashMap<BatchKey, HeldBatch>,
    next_generation: u64,
    reports: Sender<BatchReport>,
    events: Sender<ShareEvent>,
}

/// Handle to the task that writes one batch to disk. Writing in a separate task keeps the event
/// loop free for clipboard messages and other batches. Dropping the handle before the batch is
/// complete makes the task delete what it has written.
struct Assembler {
    tx: mpsc::Sender<AssemblerMsg>,
    /// Tells this assembler from a later one for the same key, after the peer reused a batch id.
    generation: u64,
}

enum AssemblerMsg {
    Chunk { index: u32, bytes: Vec<u8> },
    End { hashes: Vec<FileHash> },
}

/// Sent by an assembler when it stops, to be passed to [`IncomingFiles::handle_report`].
pub struct BatchReport {
    key: BatchKey,
    generation: u64,
    /// all chunks and the hashes to check them against, or why writing failed
    result: Result<(IncomingBatch, Vec<FileHash>), TransferError>,
}

struct HeldBatch {
    batch: IncomingBatch,
    since: Instant,
}

impl IncomingFiles {
    pub fn new(
        dest_dir: PathBuf,
        prompt: bool,
        reports: Sender<BatchReport>,
        events: Sender<ShareEvent>,
    ) -> Self {
        Self {
            dest_dir,
            prompt,
            assemblers: HashMap::new(),
            held: HashMap::new(),
            next_generation: 0,
            reports,
            events,
        }
    }

    pub async fn offer(&mut self, fingerprint: &str, batch: u64, files: &[FileMeta]) {
        let key = BatchKey {
            fingerprint: fingerprint.to_owned(),
            batch,
        };
        // an offer with a known id replaces the earlier batch
        self.assemblers.remove(&key);
        if let Some(old) = self.held.remove(&key) {
            old.batch.abort().await;
        }
        let from_peer = |k: &&BatchKey| k.fingerprint == fingerprint;
        let inflight = self.assemblers.keys().filter(from_peer).count()
            + self.held.keys().filter(from_peer).count();
        if inflight >= MAX_INFLIGHT_BATCHES_PER_PEER {
            log::warn!("too many unfinished batches from {fingerprint}; rejecting offer {batch}");
            return;
        }
        match IncomingBatch::new(&self.dest_dir, batch, files).await {
            Ok(incoming) => {
                let assembler = self.spawn_assembler(key.clone(), incoming);
                self.assemblers.insert(key, assembler);
            }
            Err(e) => log::warn!("rejecting file offer from {fingerprint}: {e}"),
        }
    }

    /// Queue a chunk for writing. Waits while the queue of its batch is full.
    pub async fn chunk(&mut self, fingerprint: &str, batch: u64, index: u32, bytes: Vec<u8>) {
        let key = BatchKey {
            fingerprint: fingerprint.to_owned(),
            batch,
        };
        if let Some(assembler) = self.assemblers.get(&key) {
            // an error means that the task has stopped, which it also reports
            let _ = assembler
                .tx
                .send(AssemblerMsg::Chunk { index, bytes })
                .await;
        }
    }

    pub async fn end(&mut self, fingerprint: &str, batch: u64, hashes: Vec<FileHash>) {
        let key = BatchKey {
            fingerprint: fingerprint.to_owned(),
            batch,
        };
        if let Some(assembler) = self.assemblers.remove(&key) {
            let _ = assembler.tx.send(AssemblerMsg::End { hashes }).await;
        }
    }

    fn spawn_assembler(&mut self, key: BatchKey, incoming: IncomingBatch) -> Assembler {
        let generation = self.next_generation;
        self.next_generation += 1;
        let (tx, rx) = mpsc::channel(INBOUND_CHUNK_BOUND);
        let reports = self.reports.clone();
        spawn_local(async move {
            if let Some(result) = assemble(incoming, rx).await {
                let _ = reports.send(BatchReport {
                    key,
                    generation,
                    result,
                });
            }
        });
        Assembler { tx, generation }
    }

    /// Verify a batch that has been written. Returns the final paths, unless the batch is faulty
    /// or has to wait for the user's answer.
    pub async fn handle_report(&mut self, report: BatchReport) -> Option<Vec<PathBuf>> {
        let BatchReport {
            key,
            generation,
            result,
        } = report;
        // the peer may have reused the id while the report was on its way
        let replaced = self
            .assemblers
            .get(&key)
            .is_some_and(|a| a.generation != generation);
        let fingerprint = &key.fingerprint;
        let (mut batch, hashes) = match result {
            Ok(complete) => complete,
            Err(e) => {
                log::warn!("file transfer from {fingerprint} aborted: {e}");
                if !replaced {
                    self.assemblers.remove(&key);
                }
                return None;
            }
        };
        if replaced {
            log::debug!("discarding replaced batch {} from {fingerprint}", key.batch);
            batch.abort().await;
            return None;
        }
        if let Err(e) = batch.verify(&hashes).await {
            log::warn!("file transfer from {fingerprint} rejected: {e}");
            batch.abort().await;
            return None;
        }
        if self.prompt {
            self.hold(key, batch).await;
            return None;
        }
        match batch.commit().await {
            Ok(paths) => Some(paths),
            Err(e) => {
                log::warn!("file transfer from {fingerprint} rejected: {e}");
                None
            }
        }
    }

    async fn hold(&mut self, key: BatchKey, batch: IncomingBatch) {
        let files = batch.file_names();
        log::info!(
            "holding {} file(s) from {} pending user approval",
            files.len(),
            key.fingerprint
        );
        let _ = self.events.send(ShareEvent::IncomingFilesPending {
            fingerprint: key.fingerprint.clone(),
            batch: key.batch,
            files,
            total_bytes: batch.total_bytes(),
        });
        let since = Instant::now();
        if let Some(old) = self.held.insert(key, HeldBatch { batch, since }) {
            old.batch.abort().await;
        }
    }

    /// Accept or decline a held batch. Returns the final paths if it was accepted.
    pub async fn respond(
        &mut self,
        fingerprint: String,
        batch: u64,
        accept: bool,
    ) -> Option<Vec<PathBuf>> {
        let key = BatchKey { fingerprint, batch };
        let Some(held) = self.held.remove(&key) else {
            log::debug!("response for unknown or expired file offer: {key:?}");
            return None;
        };
        if !accept {
            log::info!("declined file offer {batch} from {}", key.fingerprint);
            held.batch.abort().await;
            return None;
        }
        match held.batch.commit().await {
            Ok(paths) => Some(paths),
            Err(e) => {
                log::warn!(
                    "could not save accepted files from {}: {e}",
                    key.fingerprint
                );
                None
            }
        }
    }

    /// The batches waiting for an answer, in a stable order.
    pub fn held_offers(&self) -> Vec<HeldOffer> {
        let mut held: Vec<_> = self.held.iter().collect();
        held.sort_by_key(|(key, _)| *key);
        held.into_iter()
            .map(|(key, HeldBatch { batch, .. })| HeldOffer {
                fingerprint: key.fingerprint.clone(),
                batch: key.batch,
                files: batch.file_names(),
                total_bytes: batch.total_bytes(),
            })
            .collect()
    }

    /// Delete held batches that the user has not answered in time.
    pub async fn expire_held(&mut self, now: Instant) {
        self.drop_held(FileOfferExpiredReason::TimedOut, |_, held| {
            now.duration_since(held.since) >= HELD_BATCH_TTL
        })
        .await;
    }

    /// Delete everything received from a disconnected peer that is not committed.
    pub async fn abort_from(&mut self, fingerprint: &str) {
        self.assemblers
            .retain(|key, _| key.fingerprint != fingerprint);
        self.drop_held(FileOfferExpiredReason::PeerDisconnected, |key, _| {
            key.fingerprint == fingerprint
        })
        .await;
    }

    /// Delete everything that is not committed.
    pub async fn abort_all(&mut self) {
        self.assemblers.clear();
        for (_, held) in self.held.drain() {
            held.batch.abort().await;
        }
    }

    /// Delete the matching held batches and tell the frontend to remove its prompts for them.
    async fn drop_held(
        &mut self,
        reason: FileOfferExpiredReason,
        matches: impl Fn(&BatchKey, &HeldBatch) -> bool,
    ) {
        let keys: Vec<_> = self
            .held
            .iter()
            .filter(|(key, held)| matches(key, held))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            let Some(held) = self.held.remove(&key) else {
                continue;
            };
            log::info!("discarding held file offer ({reason:?}): {key:?}");
            held.batch.abort().await;
            let _ = self.events.send(ShareEvent::FileOfferExpired {
                fingerprint: key.fingerprint,
                batch: key.batch,
                reason,
            });
        }
    }
}

/// Write chunks to `batch` until its end message arrives. Returns `None` if the handle was dropped
/// before that.
async fn assemble(
    mut batch: IncomingBatch,
    mut rx: mpsc::Receiver<AssemblerMsg>,
) -> Option<Result<(IncomingBatch, Vec<FileHash>), TransferError>> {
    while let Some(msg) = rx.recv().await {
        match msg {
            AssemblerMsg::Chunk { index, bytes } => {
                if let Err(e) = batch.write_chunk(index, &bytes).await {
                    batch.abort().await;
                    return Some(Err(e));
                }
            }
            AssemblerMsg::End { hashes } => return Some(Ok((batch, hashes))),
        }
    }
    batch.abort().await;
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{DataMsg, FILE_CHUNK_SIZE};
    use crate::testing::TestDir;
    use crate::transfer::send;
    use local_channel::mpsc::{Receiver, channel};
    use sha2::{Digest, Sha256};
    use std::future::Future;
    use tokio::task::LocalSet;

    const PEER: &str = "peer";

    struct Fixture {
        dir: TestDir,
        incoming: IncomingFiles,
        reports: Receiver<BatchReport>,
        events: Receiver<ShareEvent>,
    }

    impl Fixture {
        fn new(prompt: bool) -> Self {
            let dir = TestDir::new();
            let (report_tx, reports) = channel();
            let (event_tx, events) = channel();
            let incoming = IncomingFiles::new(dir.to_path_buf(), prompt, report_tx, event_tx);
            Self {
                dir,
                incoming,
                reports,
                events,
            }
        }

        async fn offer(&mut self, batch: u64) {
            let files = [FileMeta {
                name: "a.bin".into(),
                size: 4,
            }];
            self.incoming.offer(PEER, batch, &files).await;
        }

        async fn finish(&mut self, batch: u64) {
            self.incoming.chunk(PEER, batch, 0, b"data".into()).await;
            let hashes = vec![Sha256::digest(b"data").into()];
            self.incoming.end(PEER, batch, hashes).await;
        }

        async fn next_report(&mut self) -> BatchReport {
            self.reports.recv().await.unwrap()
        }

        /// Receive a batch completely and process its report.
        async fn receive(&mut self, batch: u64) -> Option<Vec<PathBuf>> {
            self.offer(batch).await;
            self.finish(batch).await;
            let report = self.next_report().await;
            self.incoming.handle_report(report).await
        }

        async fn next_event(&mut self) -> ShareEvent {
            self.events.recv().await.unwrap()
        }
    }

    async fn run(test: impl Future<Output = ()>) {
        LocalSet::new().run_until(test).await;
    }

    #[tokio::test]
    async fn sent_files_arrive_unchanged() {
        run(async {
            let source = TestDir::new();
            let large = vec![9u8; FILE_CHUNK_SIZE * 2 + 3];
            let paths = [
                source.file("a.txt", b"hello world"),
                source.file("b.bin", &large),
            ];
            let mut t = Fixture::new(false);
            for msg in send::tests::messages(7, &paths).await {
                match msg {
                    DataMsg::FileOffer { batch, files } => {
                        t.incoming.offer(PEER, batch, &files).await
                    }
                    DataMsg::FileChunk {
                        batch,
                        index,
                        bytes,
                    } => t.incoming.chunk(PEER, batch, index, bytes).await,
                    DataMsg::FileEnd { batch, hashes } => t.incoming.end(PEER, batch, hashes).await,
                    other => panic!("unexpected message: {other:?}"),
                }
            }
            let report = t.next_report().await;
            let received = t.incoming.handle_report(report).await.unwrap();
            let contents: Vec<_> = received.iter().map(|p| std::fs::read(p).unwrap()).collect();
            assert_eq!(contents, [b"hello world".to_vec(), large]);
        })
        .await;
    }

    #[tokio::test]
    async fn queuing_a_chunk_does_not_wait_for_the_disk() {
        run(async {
            let mut t = Fixture::new(false);
            t.offer(1).await;
            t.incoming.chunk(PEER, 1, 0, b"data".into()).await;
            let part = t.dir.join("batch-1/.a.bin.part");
            assert_eq!(std::fs::metadata(part).unwrap().len(), 0);
        })
        .await;
    }

    #[tokio::test]
    async fn batches_are_received_independently() {
        run(async {
            let mut t = Fixture::new(false);
            t.offer(1).await;
            assert!(t.receive(2).await.is_some());
            t.finish(1).await;
            let report = t.next_report().await;
            assert!(t.incoming.handle_report(report).await.is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn rejected_batch_is_deleted() {
        run(async {
            let mut t = Fixture::new(false);
            t.offer(1).await;
            t.incoming.end(PEER, 1, vec![]).await;
            let report = t.next_report().await;
            assert!(t.incoming.handle_report(report).await.is_none());
            assert!(t.dir.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn interrupted_batch_is_deleted() {
        run(async {
            let mut t = Fixture::new(false);
            t.offer(1).await;
            t.incoming.chunk(PEER, 1, 0, b"da".into()).await;
            assert!(!t.dir.is_empty());
            t.incoming.abort_from(PEER).await;
            t.dir.wait_until_empty().await;
        })
        .await;
    }

    #[tokio::test]
    async fn report_of_a_replaced_batch_is_ignored() {
        run(async {
            let mut t = Fixture::new(false);
            // both reports are handled only after the peer has reused the batch id
            t.offer(1).await;
            t.finish(1).await;
            let complete = t.next_report().await;
            t.offer(1).await;
            t.incoming.chunk(PEER, 1, 0, b"too long".into()).await;
            let failed = t.next_report().await;
            t.offer(1).await;

            assert!(t.incoming.handle_report(complete).await.is_none());
            assert!(t.incoming.handle_report(failed).await.is_none());

            t.finish(1).await;
            let report = t.next_report().await;
            let paths = t.incoming.handle_report(report).await.unwrap();
            assert_eq!(std::fs::read(&paths[0]).unwrap(), b"data");
            let entries = std::fs::read_dir(&*t.dir).unwrap().count();
            assert_eq!(entries, 1, "only the last batch must remain");
        })
        .await;
    }

    #[tokio::test]
    async fn unfinished_batches_per_peer_are_limited() {
        run(async {
            let mut t = Fixture::new(false);
            for batch in 0..MAX_INFLIGHT_BATCHES_PER_PEER as u64 + 1 {
                t.offer(batch).await;
            }
            assert_eq!(t.incoming.assemblers.len(), MAX_INFLIGHT_BATCHES_PER_PEER);
        })
        .await;
    }

    #[tokio::test]
    async fn held_batch_waits_for_the_answer() {
        run(async {
            let mut t = Fixture::new(true);
            assert!(t.receive(1).await.is_none());
            assert!(t.receive(2).await.is_none());
            assert!(matches!(
                t.next_event().await,
                ShareEvent::IncomingFilesPending {
                    batch: 1,
                    total_bytes: 4,
                    ..
                }
            ));
            let offers: Vec<_> = t.incoming.held_offers().iter().map(|o| o.batch).collect();
            assert_eq!(offers, [1, 2]);

            assert!(t.incoming.respond(PEER.into(), 1, false).await.is_none());
            assert!(!t.dir.join("batch-1").exists());
            let paths = t.incoming.respond(PEER.into(), 2, true).await.unwrap();
            assert_eq!(std::fs::read(&paths[0]).unwrap(), b"data");
            assert!(t.incoming.respond(PEER.into(), 2, true).await.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn unanswered_batch_expires() {
        run(async {
            let mut t = Fixture::new(true);
            t.receive(7).await;
            t.next_event().await;

            t.incoming.expire_held(Instant::now()).await;
            assert_eq!(t.incoming.held.len(), 1);

            t.incoming
                .expire_held(Instant::now() + HELD_BATCH_TTL)
                .await;
            assert!(t.dir.is_empty());
            assert!(matches!(
                t.next_event().await,
                ShareEvent::FileOfferExpired {
                    batch: 7,
                    reason: FileOfferExpiredReason::TimedOut,
                    ..
                }
            ));
        })
        .await;
    }

    #[tokio::test]
    async fn held_batch_is_dropped_when_its_peer_disconnects() {
        run(async {
            let mut t = Fixture::new(true);
            t.receive(1).await;
            t.next_event().await;

            t.incoming.abort_from("someone else").await;
            assert_eq!(t.incoming.held.len(), 1);

            t.incoming.abort_from(PEER).await;
            assert!(t.dir.is_empty());
            assert!(matches!(
                t.next_event().await,
                ShareEvent::FileOfferExpired {
                    batch: 1,
                    reason: FileOfferExpiredReason::PeerDisconnected,
                    ..
                }
            ));
        })
        .await;
    }
}
