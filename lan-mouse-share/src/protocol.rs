//! Wire format for the reliable data-plane side-channel.
//!
//! Unlike [`lan_mouse_proto::ProtoEvent`] (fixed-size UDP/DTLS datagrams for
//! the latency-sensitive input path), data-plane messages are variable length
//! and carried over a reliable, ordered stream (TCP + TLS, see [`crate::channel`]).
//! Each message is length-prefixed (`u32` big-endian) followed by a
//! `bincode`-encoded [`DataMsg`].

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Upper bound on a single frame, to avoid unbounded allocation from a
/// malicious or corrupt length prefix.
pub const MAX_FRAME_SIZE: u32 = 128 * 1024 * 1024;

/// Payload size of a single [`DataMsg::FileChunk`]. Kept well below
/// [`MAX_FRAME_SIZE`] so chunks stream smoothly without large allocations.
pub const FILE_CHUNK_SIZE: usize = 64 * 1024;

/// Metadata announced for one file in a [`DataMsg::FileOffer`]. The actual
/// bytes follow in [`DataMsg::FileChunk`]s and the integrity hash arrives in
/// [`DataMsg::FileEnd`], so a sender can stream while hashing in a single pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMeta {
    /// file name only (no directory components); the receiver re-sanitizes
    pub name: String,
    /// total size in bytes
    pub size: u64,
}

/// Content of one clipboard-shelf entry. Mirrors the clipboard payloads but is
/// carried explicitly (the user *pushes* an item) rather than auto-synced, so
/// it never participates in the live clipboard echo-dedup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShelfContent {
    /// plain UTF-8 text
    Text(String),
    /// raw RGBA image (`rgba.len() == width * height * 4`)
    Image {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
}

impl ShelfContent {
    /// Enforce the `rgba.len() == width * height * 4` invariant for images
    /// (text is always valid). A peer is authenticated but not trusted to be
    /// bug-free, so a malformed image must never reach the clipboard backend,
    /// which may otherwise panic or read out of bounds. Checked arithmetic
    /// guards against `width * height * 4` overflowing `usize` on 32-bit.
    pub fn valid_dims(&self) -> bool {
        match self {
            ShelfContent::Text(_) => true,
            ShelfContent::Image {
                width,
                height,
                rgba,
            } => {
                (*width as usize)
                    .checked_mul(*height as usize)
                    .and_then(|px| px.checked_mul(4))
                    == Some(rgba.len())
            }
        }
    }
}

/// Which screen edge a peer sits on, relative to the machine describing it.
/// Carried by [`DataMsg::ReciprocalPosition`] so two paired machines agree on
/// their shared edge instead of each configuring it independently.
///
/// Kept as a self-contained enum (rather than reusing `lan_mouse_ipc::Position`)
/// so the `lan-mouse-share` crate stays free of an IPC dependency; `Service`
/// converts to/from its own `Position` at the boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgePosition {
    Left,
    Right,
    Top,
    Bottom,
}

impl EdgePosition {
    /// The edge as seen from the other side of the same shared boundary: a peer
    /// on my `Left` has me on its `Right`, and so on. Used to derive the
    /// position each side should assign the other so the edge geometry matches.
    pub fn opposite(self) -> Self {
        match self {
            EdgePosition::Left => EdgePosition::Right,
            EdgePosition::Right => EdgePosition::Left,
            EdgePosition::Top => EdgePosition::Bottom,
            EdgePosition::Bottom => EdgePosition::Top,
        }
    }
}

/// A single data-plane message exchanged between two peers.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum DataMsg {
    /// plain UTF-8 clipboard text
    ClipboardText(String),
    /// raw RGBA clipboard image (`rgba.len() == width * height * 4`)
    ClipboardImage {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// announce a batch of files about to be streamed; `batch` is a
    /// sender-chosen id that ties the following chunks/end together
    FileOffer { batch: u64, files: Vec<FileMeta> },
    /// a chunk of bytes for the file at `index` within `batch`, appended in
    /// the order received (TCP preserves ordering within a connection)
    FileChunk {
        batch: u64,
        index: u32,
        bytes: Vec<u8>,
    },
    /// all files in `batch` have been fully sent; `hashes` holds the SHA-256 of
    /// each file in `FileOffer` order so the receiver can verify integrity
    FileEnd { batch: u64, hashes: Vec<[u8; 32]> },
    /// an item the peer explicitly pushed onto the shared clipboard shelf
    /// (see [`crate::shelf`]). Receivers add it to their own shelf.
    ///
    /// NOTE: appended at the end on purpose. `bincode` encodes enum variants by
    /// positional index, so new variants MUST be added last to keep the indices
    /// of existing messages (clipboard / file transfer) stable for peers running
    /// an older build.
    ShelfItem(ShelfContent),
    /// data-plane liveness probe. Sent periodically to every peer that
    /// negotiated the heartbeat ALPN (`channel::DATA_PLANE_ALPN`); the receiver
    /// answers with a [`DataMsg::Pong`]. Lets a peer detect a silently-dead
    /// connection (abrupt power-off / cable pull, where TCP never sends a FIN)
    /// by timing out on the absence of any inbound frame. Crucially it is
    /// only ever sent to peers that advertised support via ALPN, so a peer
    /// running an older build (no ALPN) is never sent a `Ping`/`Pong` it
    /// couldn't decode — keeping mixed-version connections alive.
    Ping,
    /// reply to a [`DataMsg::Ping`].
    Pong,
    /// the sender's view of where *this* receiver should place *the sender* on
    /// screen, so both machines agree on their shared edge. Sent whenever
    /// a machine changes a peer's position locally; the receiver applies it
    /// verbatim to that peer and does not echo it back.
    ///
    /// NOTE: appended last for the same `bincode` positional-index compatibility
    /// reason as `ShelfItem` above. An older peer that cannot decode this variant
    /// keeps its independently-configured position, but note the decode error
    /// closes its data-plane connection (the reader loop treats any decode error
    /// as a close); the automatic redial re-establishes it, so the disruption is
    /// transient and only recurs on an actual position change.
    ReciprocalPosition(EdgePosition),
    /// request that the receiving peer lock its own session. An explicit, parameterless variant — never a command string —
    /// so a peer can only trigger the OS lock, not arbitrary execution.
    ///
    /// Appended last to preserve already-released variant indices (see the note
    /// above): `ShelfItem`/`Ping`/`Pong` shipped first, then `ReciprocalPosition`
    /// took index 8, so `LockAll` is index 9.
    LockAll,
}

/// Errors that can occur while framing/deframing [`DataMsg`]s.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("frame too large: {0} bytes (max {MAX_FRAME_SIZE})")]
    TooLarge(u32),
    #[error("failed to encode/decode message: {0}")]
    Codec(#[from] bincode::Error),
}

impl FrameError {
    /// Whether the stream is still frame-aligned after this error, so the reader
    /// may skip the offending frame and keep the connection alive.
    ///
    /// [`read_frame`] reads the entire length-delimited body into memory
    /// (`read_exact`) *before* handing it to `bincode`, so a [`Codec`] failure
    /// occurs only after the frame's bytes have already been consumed — the next
    /// `read_frame` therefore starts on a clean frame boundary. This is what
    /// makes the wire format forward-compatible: a peer receiving a
    /// message variant it doesn't understand (a newer build appended a
    /// [`DataMsg`] variant) can drop just that frame instead of tearing the
    /// connection down and reconnect-looping.
    ///
    /// [`Io`](FrameError::Io) (the peer/socket is gone) and
    /// [`TooLarge`](FrameError::TooLarge) (rejected *before* the body is read,
    /// so the stream is misaligned) are **not** recoverable.
    ///
    /// This classification is coupled to [`read_frame`]'s read-into-buffer-then-
    /// decode implementation: it holds only because the whole body is consumed
    /// before decoding. If `read_frame` were ever changed to stream directly
    /// into `bincode` (e.g. `deserialize_from`), a decode error could leave
    /// bytes in the stream and `Codec` would no longer be recoverable (the
    /// `unknown_variant_is_recoverable_and_stream_stays_aligned` test guards
    /// this by reading a valid frame after a bad one).
    ///
    /// [`Codec`]: FrameError::Codec
    pub fn is_recoverable(&self) -> bool {
        matches!(self, FrameError::Codec(_))
    }
}

/// Write a single length-prefixed, `bincode`-encoded [`DataMsg`] to `w`.
pub async fn write_frame<W>(w: &mut W, msg: &DataMsg) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
{
    let body = bincode::serialize(msg)?;
    if body.len() as u64 > MAX_FRAME_SIZE as u64 {
        return Err(FrameError::TooLarge(body.len() as u32));
    }
    w.write_all(&(body.len() as u32).to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await?;
    Ok(())
}

/// Read a single length-prefixed, `bincode`-encoded [`DataMsg`] from `r`.
pub async fn read_frame<R>(r: &mut R) -> Result<DataMsg, FrameError>
where
    R: AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf);
    if len > MAX_FRAME_SIZE {
        return Err(FrameError::TooLarge(len));
    }
    let mut body = vec![0u8; len as usize];
    r.read_exact(&mut body).await?;
    Ok(bincode::deserialize(&body)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn roundtrip(msg: DataMsg) -> DataMsg {
        let (mut a, mut b) = tokio::io::duplex(1024 * 1024);
        write_frame(&mut a, &msg).await.expect("write");
        read_frame(&mut b).await.expect("read")
    }

    #[tokio::test]
    async fn text_roundtrip() {
        let out = roundtrip(DataMsg::ClipboardText("héllo 🌍".into())).await;
        match out {
            DataMsg::ClipboardText(s) => assert_eq!(s, "héllo 🌍"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn image_roundtrip() {
        let rgba = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        let out = roundtrip(DataMsg::ClipboardImage {
            width: 1,
            height: 2,
            rgba: rgba.clone(),
        })
        .await;
        match out {
            DataMsg::ClipboardImage {
                width,
                height,
                rgba: r,
            } => {
                assert_eq!((width, height), (1, 2));
                assert_eq!(r, rgba);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn heartbeat_roundtrip() {
        assert!(matches!(roundtrip(DataMsg::Ping).await, DataMsg::Ping));
        assert!(matches!(roundtrip(DataMsg::Pong).await, DataMsg::Pong));
    }

    /// Forward-compat: a frame whose variant tag is unknown to this build
    /// must fail *recoverably* (the whole body was consumed, so the stream stays
    /// frame-aligned) and a following valid frame must still decode. This is the
    /// invariant the reader loop relies on to skip newer/unknown variants
    /// instead of tearing the connection down.
    #[tokio::test]
    async fn unknown_variant_is_recoverable_and_stream_stays_aligned() {
        let (mut a, mut b) = tokio::io::duplex(1024 * 1024);

        // hand-craft a frame with a bincode variant index far past any real
        // `DataMsg` variant (u32-LE tag = 9999, no fields). bincode rejects the
        // index before reading any fields, so the 4-byte body is the whole frame.
        let bogus_body = 9999u32.to_le_bytes();
        write_frame_raw(&mut a, &bogus_body).await;
        // a normal frame right behind it
        write_frame(&mut a, &DataMsg::Ping).await.expect("write");

        let err = read_frame(&mut b).await.expect_err("unknown variant");
        assert!(matches!(err, FrameError::Codec(_)));
        assert!(err.is_recoverable(), "unknown variant must be recoverable");

        // the stream is still aligned: the next frame reads cleanly
        assert!(matches!(
            read_frame(&mut b).await.expect("read"),
            DataMsg::Ping
        ));
    }

    /// IO/oversize errors are *not* recoverable (the stream is either gone or
    /// misaligned), so the reader loop must close on them.
    #[test]
    fn io_and_oversize_errors_are_not_recoverable() {
        assert!(!FrameError::TooLarge(MAX_FRAME_SIZE + 1).is_recoverable());
        assert!(
            !FrameError::Io(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))
                .is_recoverable()
        );
    }

    /// Write a length-prefixed frame with an arbitrary (possibly undecodable)
    /// body, bypassing `bincode` so tests can simulate an unknown variant.
    async fn write_frame_raw<W>(w: &mut W, body: &[u8])
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        w.write_all(&(body.len() as u32).to_be_bytes())
            .await
            .expect("len");
        w.write_all(body).await.expect("body");
        w.flush().await.expect("flush");
    }

    #[tokio::test]
    async fn rejects_oversized_length_prefix() {
        let mut buf: &[u8] = &(MAX_FRAME_SIZE + 1).to_be_bytes()[..];
        let err = read_frame(&mut buf).await.expect_err("should reject");
        assert!(matches!(err, FrameError::TooLarge(_)));
    }

    #[tokio::test]
    async fn shelf_item_roundtrip() {
        let text = roundtrip(DataMsg::ShelfItem(ShelfContent::Text(
            "on the shelf".into(),
        )))
        .await;
        match text {
            DataMsg::ShelfItem(ShelfContent::Text(s)) => assert_eq!(s, "on the shelf"),
            other => panic!("unexpected: {other:?}"),
        }
        let img = roundtrip(DataMsg::ShelfItem(ShelfContent::Image {
            width: 1,
            height: 2,
            rgba: vec![1, 2, 3, 4, 5, 6, 7, 8],
        }))
        .await;
        match img {
            DataMsg::ShelfItem(ShelfContent::Image {
                width,
                height,
                rgba,
            }) => {
                assert_eq!((width, height), (1, 2));
                assert_eq!(rgba, vec![1, 2, 3, 4, 5, 6, 7, 8]);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// `bincode` encodes enum variants by positional index, so the on-the-wire
    /// tag of every existing `DataMsg` variant MUST stay fixed or a peer running
    /// an older build will misinterpret messages (e.g. decode a `FileOffer` as a
    /// `ShelfItem`). New variants must be *appended*. This test fails loudly if
    /// anyone reorders the enum.
    #[test]
    fn datamsg_variant_indices_are_stable() {
        fn tag(msg: DataMsg) -> u32 {
            let bytes = bincode::serialize(&msg).expect("serialize");
            u32::from_le_bytes(bytes[..4].try_into().expect("variant tag prefix"))
        }
        assert_eq!(tag(DataMsg::ClipboardText(String::new())), 0);
        assert_eq!(
            tag(DataMsg::ClipboardImage {
                width: 0,
                height: 0,
                rgba: vec![],
            }),
            1
        );
        assert_eq!(
            tag(DataMsg::FileOffer {
                batch: 0,
                files: vec![],
            }),
            2
        );
        assert_eq!(
            tag(DataMsg::FileChunk {
                batch: 0,
                index: 0,
                bytes: vec![],
            }),
            3
        );
        assert_eq!(
            tag(DataMsg::FileEnd {
                batch: 0,
                hashes: vec![],
            }),
            4
        );
        assert_eq!(
            tag(DataMsg::ShelfItem(ShelfContent::Text(String::new()))),
            5
        );
        assert_eq!(tag(DataMsg::Ping), 6);
        assert_eq!(tag(DataMsg::Pong), 7);
        assert_eq!(tag(DataMsg::ReciprocalPosition(EdgePosition::Left)), 8);
        assert_eq!(tag(DataMsg::LockAll), 9);
    }

    #[tokio::test]
    async fn reciprocal_position_roundtrip() {
        for pos in [
            EdgePosition::Left,
            EdgePosition::Right,
            EdgePosition::Top,
            EdgePosition::Bottom,
        ] {
            match roundtrip(DataMsg::ReciprocalPosition(pos)).await {
                DataMsg::ReciprocalPosition(got) => assert_eq!(got, pos),
                other => panic!("unexpected: {other:?}"),
            }
        }
    }

    #[test]
    fn edge_position_opposite_is_involutive() {
        for pos in [
            EdgePosition::Left,
            EdgePosition::Right,
            EdgePosition::Top,
            EdgePosition::Bottom,
        ] {
            assert_eq!(pos.opposite().opposite(), pos);
            assert_ne!(pos.opposite(), pos);
        }
    }
}
