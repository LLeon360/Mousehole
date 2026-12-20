//! Batches being received from peers, and complete ones waiting for the user to accept them.

use std::collections::{BTreeMap, HashMap};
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

/// The batch that a message from a peer belongs to. The peer chooses the number, and may use it
/// again for other files later.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BatchKey {
    fingerprint: String,
    batch: u64,
}

pub struct IncomingFiles {
    dest_dir: PathBuf,
    /// ask the user before a batch is committed
    prompt: bool,
    assemblers: HashMap<BatchKey, Assembler>,
    /// By [`Assembler::id`]. The user's answer names this id, so it can never apply to other
    /// files than the ones that were shown.
    held: BTreeMap<u64, HeldBatch>,
    next_id: u64,
    reports: Sender<BatchReport>,
    events: Sender<ShareEvent>,
}

/// Handle to the task that writes one batch to disk. Writing in a separate task keeps the event
/// loop free for clipboard messages and other batches. Dropping the handle before the batch is
/// complete makes the task delete what it has written.
struct Assembler {
    tx: mpsc::Sender<AssemblerMsg>,
    /// chosen by this computer and never used again
    id: u64,
}

enum AssemblerMsg {
    Chunk { index: u32, bytes: Vec<u8> },
    End { hashes: Vec<FileHash> },
}

/// Sent by an assembler when it stops, to be passed to [`IncomingFiles::handle_report`].
pub struct BatchReport {
    key: BatchKey,
    id: u64,
    /// all chunks and the hashes to check them against, or why writing failed
    result: Result<(IncomingBatch, Vec<FileHash>), TransferError>,
}

struct HeldBatch {
    /// the peer that sent it
    fingerprint: String,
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
            held: BTreeMap::new(),
            next_id: 0,
            reports,
            events,
        }
    }

    pub async fn offer(&mut self, fingerprint: &str, batch: u64, files: &[FileMeta]) {
        let key = BatchKey {
            fingerprint: fingerprint.to_owned(),
            batch,
        };
        match self.open_batch(&key, files).await {
            Ok(incoming) => {
                let assembler = self.spawn_assembler(key.clone(), incoming);
                self.assemblers.insert(key, assembler);
            }
            Err(e) => self.report_failure(fingerprint, &e),
        }
    }

    async fn open_batch(
        &self,
        key: &BatchKey,
        files: &[FileMeta],
    ) -> Result<IncomingBatch, TransferError> {
        if self.assemblers.contains_key(key) {
            let reason = "the other computer mixed up two transfers";
            return Err(TransferError::rejected(reason));
        }
        let from_peer = |fingerprint: &&String| **fingerprint == key.fingerprint;
        let unfinished = self.assemblers.keys().map(|k| &k.fingerprint);
        let held = self.held.values().map(|h| &h.fingerprint);
        if unfinished.chain(held).filter(from_peer).count() >= MAX_INFLIGHT_BATCHES_PER_PEER {
            let reason = "too many earlier transfers are unfinished or wait for your answer";
            return Err(TransferError::rejected(reason));
        }
        IncomingBatch::new(&self.dest_dir, key.batch, files).await
    }

    fn report_failure(&self, fingerprint: &str, error: &TransferError) {
        let mut reason = error.to_string();
        if matches!(error, TransferError::Io(_)) {
            // the user may have deleted, moved or protected the folder
            reason.push_str(&format!(". The folder is {}", self.dest_dir.display()));
        }
        log::warn!("could not receive files from {fingerprint}: {error}");
        let _ = self.events.send(ShareEvent::FilesReceiveFailed {
            fingerprint: fingerprint.to_owned(),
            reason,
        });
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
        let id = self.next_id;
        self.next_id += 1;
        let (tx, rx) = mpsc::channel(INBOUND_CHUNK_BOUND);
        let reports = self.reports.clone();
        spawn_local(async move {
            if let Some(result) = assemble(incoming, rx).await {
                let _ = reports.send(BatchReport { key, id, result });
            }
        });
        Assembler { tx, id }
    }

    /// Verify a batch that has been written. Returns the final paths, unless the batch is faulty
    /// or has to wait for the user's answer.
    pub async fn handle_report(&mut self, report: BatchReport) -> Option<Vec<PathBuf>> {
        let BatchReport { key, id, result } = report;
        let (mut batch, hashes) = match result {
            Ok(complete) => complete,
            Err(e) => {
                // the peer may have used the number for another batch in the meantime
                if self.assemblers.get(&key).is_some_and(|a| a.id == id) {
                    self.assemblers.remove(&key);
                }
                self.report_failure(&key.fingerprint, &e);
                return None;
            }
        };
        let fingerprint = key.fingerprint;
        if let Err(e) = batch.verify(&hashes).await {
            batch.abort().await;
            self.report_failure(&fingerprint, &e);
            return None;
        }
        if self.prompt {
            self.hold(id, fingerprint, batch);
            return None;
        }
        self.commit(&fingerprint, batch).await
    }

    async fn commit(&self, fingerprint: &str, batch: IncomingBatch) -> Option<Vec<PathBuf>> {
        let result = batch.commit().await;
        result
            .inspect_err(|e| self.report_failure(fingerprint, e))
            .ok()
    }

    fn hold(&mut self, id: u64, fingerprint: String, batch: IncomingBatch) {
        let files = batch.file_names();
        log::info!(
            "holding {} file(s) from {fingerprint} pending user approval",
            files.len(),
        );
        let _ = self.events.send(ShareEvent::IncomingFilesPending {
            fingerprint: fingerprint.clone(),
            batch: id,
            files,
            total_bytes: batch.total_bytes(),
        });
        let held = HeldBatch {
            fingerprint,
            batch,
            since: Instant::now(),
        };
        self.held.insert(id, held);
    }

    /// Accept or decline a held batch. Returns the final paths if it was accepted.
    pub async fn respond(
        &mut self,
        fingerprint: String,
        id: u64,
        accept: bool,
    ) -> Option<Vec<PathBuf>> {
        if self.held.get(&id).map(|h| &h.fingerprint) != Some(&fingerprint) {
            log::debug!("response for unknown or expired file offer {id} from {fingerprint}");
            return None;
        }
        let HeldBatch { batch, .. } = self.held.remove(&id)?;
        if !accept {
            log::info!("declined file offer {id} from {fingerprint}");
            batch.abort().await;
            return None;
        }
        self.commit(&fingerprint, batch).await
    }

    /// The batches waiting for an answer, oldest first.
    pub fn held_offers(&self) -> Vec<HeldOffer> {
        self.held
            .iter()
            .map(|(id, held)| HeldOffer {
                fingerprint: held.fingerprint.clone(),
                batch: *id,
                files: held.batch.file_names(),
                total_bytes: held.batch.total_bytes(),
            })
            .collect()
    }

    /// Delete held batches that the user has not answered in time.
    pub async fn expire_held(&mut self, now: Instant) {
        self.drop_held(FileOfferExpiredReason::TimedOut, |held| {
            now.duration_since(held.since) >= HELD_BATCH_TTL
        })
        .await;
    }

    /// Delete everything received from a disconnected peer that is not committed.
    pub async fn abort_from(&mut self, fingerprint: &str) {
        let mut interrupted = false;
        self.assemblers.retain(|key, assembler| {
            let keep = key.fingerprint != fingerprint;
            // a task that has stopped reports its own failure
            interrupted |= !keep && !assembler.tx.is_closed();
            keep
        });
        if interrupted {
            let reason = "the connection was lost before all of them had arrived";
            self.report_failure(fingerprint, &TransferError::rejected(reason));
        }
        self.drop_held(FileOfferExpiredReason::PeerDisconnected, |held| {
            held.fingerprint == fingerprint
        })
        .await;
    }

    /// Delete everything that is not committed.
    pub async fn abort_all(&mut self) {
        self.assemblers.clear();
        for held in std::mem::take(&mut self.held).into_values() {
            held.batch.abort().await;
        }
    }

    /// Delete the matching held batches and tell the frontend to remove its prompts for them.
    async fn drop_held(
        &mut self,
        reason: FileOfferExpiredReason,
        matches: impl Fn(&HeldBatch) -> bool,
    ) {
        let (dropped, kept): (BTreeMap<_, _>, BTreeMap<_, _>) = std::mem::take(&mut self.held)
            .into_iter()
            .partition(|(_, held)| matches(held));
        self.held = kept;
        for (id, held) in dropped {
            let fingerprint = held.fingerprint;
            log::info!("discarding file offer {id} from {fingerprint} ({reason:?})");
            held.batch.abort().await;
            let _ = self.events.send(ShareEvent::FileOfferExpired {
                fingerprint,
                batch: id,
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

        /// The reason of the next event, which must be a failed transfer.
        async fn next_failure(&mut self) -> String {
            match self.next_event().await {
                ShareEvent::FilesReceiveFailed { reason, .. } => reason,
                event => panic!("unexpected event: {event:?}"),
            }
        }

        /// The id of the next event, which must be a question to the user.
        async fn next_offer(&mut self) -> u64 {
            match self.next_event().await {
                ShareEvent::IncomingFilesPending { batch, .. } => batch,
                event => panic!("unexpected event: {event:?}"),
            }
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
    async fn rejected_batch_is_deleted_and_reported() {
        run(async {
            let mut t = Fixture::new(false);
            t.offer(1).await;
            t.incoming.end(PEER, 1, vec![]).await;
            let report = t.next_report().await;
            assert!(t.incoming.handle_report(report).await.is_none());
            assert!(t.dir.is_empty());
            assert!(t.next_failure().await.contains("could not read"));
        })
        .await;
    }

    #[tokio::test]
    async fn refused_offer_is_reported() {
        run(async {
            let mut t = Fixture::new(false);
            let files = [FileMeta {
                name: "a.bin".into(),
                size: u64::MAX,
            }];
            t.incoming.offer(PEER, 1, &files).await;
            assert!(t.next_failure().await.contains("larger than 8 GiB"));
        })
        .await;
    }

    #[tokio::test]
    async fn failure_to_save_files_is_reported() {
        run(async {
            let mut t = Fixture::new(true);
            t.offer(1).await;
            std::fs::remove_dir_all(&*t.dir).unwrap();
            t.finish(1).await;
            let report = t.next_report().await;
            assert!(t.incoming.handle_report(report).await.is_none());
            assert!(t.next_failure().await.contains("could not be saved"));

            t.receive(2).await;
            let offer = t.next_offer().await;
            std::fs::remove_dir_all(&*t.dir).unwrap();
            assert!(t.incoming.respond(PEER.into(), offer, true).await.is_none());
            assert!(t.next_failure().await.contains("could not be saved"));
        })
        .await;
    }

    #[tokio::test]
    async fn unusable_folder_is_named() {
        run(async {
            let mut t = Fixture::new(false);
            let folder = t.dir.file("not a folder", b"");
            t.incoming.dest_dir = folder.clone();
            t.offer(1).await;
            let reason = t.next_failure().await;
            assert!(reason.contains(&folder.display().to_string()), "{reason}");
        })
        .await;
    }

    #[tokio::test]
    async fn interrupted_batch_is_deleted_and_reported() {
        run(async {
            let mut t = Fixture::new(false);
            t.offer(1).await;
            t.incoming.chunk(PEER, 1, 0, b"da".into()).await;
            assert!(!t.dir.is_empty());
            t.incoming.abort_from(PEER).await;
            t.dir.wait_until_empty().await;
            assert!(t.next_failure().await.contains("connection was lost"));
        })
        .await;
    }

    #[tokio::test]
    async fn offer_with_the_number_of_an_unfinished_batch_is_refused() {
        run(async {
            let mut t = Fixture::new(false);
            t.offer(1).await;
            t.offer(1).await;
            assert!(t.next_failure().await.contains("mixed up"));

            t.finish(1).await;
            let report = t.next_report().await;
            assert!(t.incoming.handle_report(report).await.is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn late_reports_do_not_affect_a_later_batch_with_the_same_number() {
        run(async {
            let mut t = Fixture::new(false);
            t.offer(1).await;
            t.finish(1).await;
            let complete = t.next_report().await;
            t.offer(1).await;
            t.incoming.chunk(PEER, 1, 0, b"too long".into()).await;
            let failed = t.next_report().await;
            t.incoming.end(PEER, 1, vec![]).await;
            t.offer(1).await;

            assert!(t.incoming.handle_report(complete).await.is_some());
            assert!(t.incoming.handle_report(failed).await.is_none());

            t.finish(1).await;
            let report = t.next_report().await;
            assert!(t.incoming.handle_report(report).await.is_some());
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
            assert!(t.receive(7).await.is_none());
            assert!(t.receive(8).await.is_none());
            let first = t.next_offer().await;
            let second = t.next_offer().await;
            let offers = t.incoming.held_offers();
            assert_eq!(offers.len(), 2);
            assert_eq!((offers[0].batch, offers[0].total_bytes), (first, 4));
            assert_eq!(offers[1].batch, second);

            let mut answer =
                async |peer: &str, id, accept| t.incoming.respond(peer.into(), id, accept).await;
            assert!(answer(PEER, first, false).await.is_none());
            assert!(!t.dir.join("batch-7").exists());
            assert!(answer("someone else", second, true).await.is_none());
            let paths = answer(PEER, second, true).await.unwrap();
            assert_eq!(std::fs::read(&paths[0]).unwrap(), b"data");
            assert!(answer(PEER, second, true).await.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn answer_applies_to_the_files_that_were_shown() {
        run(async {
            let mut t = Fixture::new(true);
            t.receive(1).await;
            let shown = t.next_offer().await;
            let others = [FileMeta {
                name: "other.bin".into(),
                size: 4,
            }];
            t.incoming.offer(PEER, 1, &others).await;
            t.finish(1).await;
            let report = t.next_report().await;
            t.incoming.handle_report(report).await;

            let paths = t.incoming.respond(PEER.into(), shown, true).await.unwrap();
            assert_eq!(paths[0].file_name().unwrap(), "a.bin");
        })
        .await;
    }

    #[tokio::test]
    async fn unanswered_batch_expires() {
        run(async {
            let mut t = Fixture::new(true);
            t.receive(7).await;
            let offer = t.next_offer().await;

            t.incoming.expire_held(Instant::now()).await;
            assert_eq!(t.incoming.held.len(), 1);

            t.incoming
                .expire_held(Instant::now() + HELD_BATCH_TTL)
                .await;
            assert!(t.dir.is_empty());
            assert!(matches!(
                t.next_event().await,
                ShareEvent::FileOfferExpired {
                    batch,
                    reason: FileOfferExpiredReason::TimedOut,
                    ..
                } if batch == offer
            ));
        })
        .await;
    }

    #[tokio::test]
    async fn held_batch_is_dropped_when_its_peer_disconnects() {
        run(async {
            let mut t = Fixture::new(true);
            t.receive(1).await;
            let offer = t.next_offer().await;

            t.incoming.abort_from("someone else").await;
            assert_eq!(t.incoming.held.len(), 1);

            t.incoming.abort_from(PEER).await;
            assert!(t.dir.is_empty());
            assert!(matches!(
                t.next_event().await,
                ShareEvent::FileOfferExpired {
                    batch,
                    reason: FileOfferExpiredReason::PeerDisconnected,
                    ..
                } if batch == offer
            ));
        })
        .await;
    }
}
