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
    }
}
