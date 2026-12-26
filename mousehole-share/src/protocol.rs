//! Messages exchanged over a data connection.
//!
//! Each message is a `u32` big-endian length followed by a `bincode`-encoded [`DataMsg`].

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest accepted frame, so that a bad length prefix cannot cause a huge allocation.
pub const MAX_FRAME_SIZE: u32 = 128 * 1024 * 1024;

/// Payload size of a single [`DataMsg::FileChunk`].
pub const FILE_CHUNK_SIZE: usize = 64 * 1024;

pub type FileHash = [u8; 32];

/// One message between two peers.
///
/// `bincode` encodes a variant as its position in this enum. Computers with different builds talk
/// to each other, so new variants go at the end and existing ones are never moved or removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataMsg {
    ClipboardText(String),
    ClipboardImage(Image),
    /// Announces files that follow as [`DataMsg::FileChunk`]s. The sender chooses the `batch` id.
    FileOffer {
        batch: u64,
        files: Vec<FileMeta>,
    },
    /// The next bytes of the file at `index` in the offer.
    FileChunk {
        batch: u64,
        index: u32,
        bytes: Vec<u8>,
    },
    /// The batch is complete. `hashes` has the SHA-256 of each file, in the order of the offer.
    /// An empty list means that the sender gave up, and the receiver rejects the batch.
    FileEnd {
        batch: u64,
        hashes: Vec<FileHash>,
    },
    /// An item the peer pushed onto the clipboard shelf.
    ShelfItem(ShelfContent),
    /// Asks the peer for a `Pong`, to notice a computer that lost power or network without closing
    /// the connection. Only for peers that negotiated [`crate::channel::DATA_PLANE_ALPN`].
    Ping,
    Pong,
    /// Where the receiver should place the sender on its screen, so that both agree on the edge
    /// they share. The receiver applies it without sending its own position back.
    ReciprocalPosition(EdgePosition),
    /// Asks the peer to lock its session.
    LockAll,
    /// Where the sender wants the receiver to place it, and when the sender's user chose that.
    /// Sent when a computer is moved and whenever two computers connect, so that a move made
    /// while they were apart still reaches the other one. The receiver keeps the newer choice
    /// and answers with its own if that is the newer one.
    PositionClaim {
        edge: EdgePosition,
        /// milliseconds since the Unix epoch on the sender's clock, 0 if not known
        changed_at: u64,
    },
    /// The pointer speed that the sender knows for itself (`of_sender`) or for the receiver. Sent
    /// when it is changed and whenever two computers connect. The newer choice wins.
    PointerSpeed {
        of_sender: bool,
        percent: u16,
        /// like in [`DataMsg::PositionClaim`]
        changed_at: u64,
    },
    /// How large the units of the sender are on its screen, for suggesting a pointer speed.
    PointerScale(PointerScale),
    /// The shortcut that moves control to the sender (`of_sender`) or to the receiver, so that it is
    /// the same on all computers. Sent when it is changed and whenever two computers connect.
    Shortcut {
        of_sender: bool,
        /// for example `Ctrl+Alt+2`, empty if there is none
        shortcut: String,
        /// like in [`DataMsg::PositionClaim`]
        changed_at: u64,
    },
    /// Like [`DataMsg::PositionClaim`], for a place that an edge cannot express: where the sender
    /// wants the receiver to place it, with `x` to the right and `y` down.
    SlotClaim {
        x: i8,
        y: i8,
        changed_at: u64,
    },
    /// The place of one computer on the shared desk map. It may be a third computer, which is how
    /// computers that are not connected to each other learn where the others are. It grants
    /// nothing: a place only has an effect for a computer that the receiver has set up.
    DeskPlace {
        /// certificate fingerprint of that computer
        computer: String,
        x: i8,
        y: i8,
        /// like in [`DataMsg::PositionClaim`], 0 for a guess that any choice replaces
        changed_at: u64,
    },
    /// Whether the desk map is shared, which all computers have to agree on.
    DeskMode {
        shared: bool,
        changed_at: u64,
    },
    /// The key translation for keyboards of Macs (`from_mac`) or of PCs. Sent when a user changes
    /// it, whenever two computers connect and passed on when it is news. The newer choice wins.
    KeyTranslation {
        from_mac: bool,
        /// the layout of the modifier keys, by its place in `ModifierLayout::ALL`
        modifiers: u8,
        system_shortcuts: bool,
        /// a bit for each group of system shortcuts that is off
        off: u32,
        changed_at: u64,
    },
    /// Which system lock keys lock all computers, which all of them share. Sent like
    /// [`DataMsg::DeskMode`].
    SystemLock {
        /// by its place in `SystemLock::ALL`
        choice: u8,
        changed_at: u64,
    },
}

/// An RGBA image with 8 bits per channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Image {
    /// Whether the buffer has the size that the dimensions imply. Clipboard backends may panic or
    /// read out of bounds otherwise, so this must be checked for images from a peer.
    pub fn is_well_formed(&self) -> bool {
        (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            == Some(self.rgba.len())
    }
}

/// One file in a [`DataMsg::FileOffer`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMeta {
    /// file name without directories; the receiver does not rely on that
    pub name: String,
    /// size in bytes
    pub size: u64,
}

/// Content of one entry on the clipboard shelf.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShelfContent {
    Text(String),
    Image(Image),
}

/// How a computer measures pointer movement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointerScale {
    /// How many of the units in which it reports and emulates movement fit into a metre of its
    /// screen. 0 if the size of the screen is not known.
    pub units_per_metre: u32,
}

/// The screen edge a peer sits on, from the point of view of the computer describing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgePosition {
    Left,
    Right,
    Top,
    Bottom,
}

impl EdgePosition {
    /// The same edge seen from the other computer.
    pub fn opposite(self) -> Self {
        match self {
            EdgePosition::Left => EdgePosition::Right,
            EdgePosition::Right => EdgePosition::Left,
            EdgePosition::Top => EdgePosition::Bottom,
            EdgePosition::Bottom => EdgePosition::Top,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("frame too large: {0} bytes (max {MAX_FRAME_SIZE})")]
    TooLarge(u64),
    #[error("failed to encode/decode message: {0}")]
    Codec(#[from] bincode::Error),
}

/// Write one message. Fails with anything other than [`FrameError::Io`] only before the first
/// byte is written, so the connection can still be used then.
pub async fn write_frame<W>(w: &mut W, msg: &DataMsg) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
{
    let body = bincode::serialize(msg)?;
    if body.len() as u64 > MAX_FRAME_SIZE as u64 {
        return Err(FrameError::TooLarge(body.len() as u64));
    }
    w.write_all(&(body.len() as u32).to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await?;
    Ok(())
}

/// Read one message.
///
/// The whole frame is read before it is decoded. After [`FrameError::Codec`] the stream is
/// therefore at the start of the next frame, and the caller can skip a message that only a newer
/// build understands. After any other error the connection is unusable.
pub async fn read_frame<R>(r: &mut R) -> Result<DataMsg, FrameError>
where
    R: AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf);
    if len > MAX_FRAME_SIZE {
        return Err(FrameError::TooLarge(len.into()));
    }
    let mut body = vec![0u8; len as usize];
    r.read_exact(&mut body).await?;
    Ok(bincode::deserialize(&body)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_EDGES: [EdgePosition; 4] = [
        EdgePosition::Left,
        EdgePosition::Right,
        EdgePosition::Top,
        EdgePosition::Bottom,
    ];

    fn image() -> Image {
        Image {
            width: 1,
            height: 2,
            rgba: vec![1, 2, 3, 4, 5, 6, 7, 8],
        }
    }

    #[tokio::test]
    async fn messages_survive_a_round_trip() {
        let mut messages = vec![
            DataMsg::ClipboardText("héllo 🌍".into()),
            DataMsg::ClipboardImage(image()),
            DataMsg::FileOffer {
                batch: 1,
                files: vec![FileMeta {
                    name: "a.txt".into(),
                    size: 3,
                }],
            },
            DataMsg::FileChunk {
                batch: 1,
                index: 0,
                bytes: vec![1, 2, 3],
            },
            DataMsg::FileEnd {
                batch: 1,
                hashes: vec![[7; 32]],
            },
            DataMsg::ShelfItem(ShelfContent::Text("on the shelf".into())),
            DataMsg::ShelfItem(ShelfContent::Image(image())),
            DataMsg::Ping,
            DataMsg::Pong,
            DataMsg::LockAll,
            DataMsg::PointerSpeed {
                of_sender: true,
                percent: 150,
                changed_at: 1_700_000_000_000,
            },
            DataMsg::PointerScale(PointerScale {
                units_per_metre: 3211,
            }),
            DataMsg::Shortcut {
                of_sender: true,
                shortcut: "Ctrl+Alt+2".into(),
                changed_at: 1_700_000_000_000,
            },
        ];
        messages.extend([
            DataMsg::SlotClaim {
                x: -2,
                y: 1,
                changed_at: 5,
            },
            DataMsg::DeskPlace {
                computer: "ab:cd".into(),
                x: 1,
                y: -1,
                changed_at: 5,
            },
            DataMsg::DeskMode {
                shared: true,
                changed_at: 5,
            },
            DataMsg::KeyTranslation {
                from_mac: true,
                modifiers: 1,
                system_shortcuts: true,
                off: 1,
                changed_at: 5,
            },
            DataMsg::SystemLock {
                choice: 1,
                changed_at: 5,
            },
        ]);
        messages.extend(ALL_EDGES.map(DataMsg::ReciprocalPosition));
        messages.extend(ALL_EDGES.map(|edge| DataMsg::PositionClaim {
            edge,
            changed_at: 1_700_000_000_000,
        }));

        let (mut a, mut b) = tokio::io::duplex(1024 * 1024);
        for msg in messages {
            write_frame(&mut a, &msg).await.unwrap();
            assert_eq!(read_frame(&mut b).await.unwrap(), msg);
        }
    }

    /// Fails if a variant is moved, which would break communication with other builds.
    #[test]
    fn variant_tags_are_stable() {
        let text = String::new;
        let expected = [
            DataMsg::ClipboardText(text()),
            DataMsg::ClipboardImage(image()),
            DataMsg::FileOffer {
                batch: 0,
                files: vec![],
            },
            DataMsg::FileChunk {
                batch: 0,
                index: 0,
                bytes: vec![],
            },
            DataMsg::FileEnd {
                batch: 0,
                hashes: vec![],
            },
            DataMsg::ShelfItem(ShelfContent::Text(text())),
            DataMsg::Ping,
            DataMsg::Pong,
            DataMsg::ReciprocalPosition(EdgePosition::Left),
            DataMsg::LockAll,
            DataMsg::PositionClaim {
                edge: EdgePosition::Left,
                changed_at: 0,
            },
            DataMsg::PointerSpeed {
                of_sender: false,
                percent: 100,
                changed_at: 0,
            },
            DataMsg::PointerScale(PointerScale::default()),
            DataMsg::Shortcut {
                of_sender: false,
                shortcut: text(),
                changed_at: 0,
            },
            DataMsg::SlotClaim {
                x: 0,
                y: 0,
                changed_at: 0,
            },
            DataMsg::DeskPlace {
                computer: text(),
                x: 0,
                y: 0,
                changed_at: 0,
            },
            DataMsg::DeskMode {
                shared: false,
                changed_at: 0,
            },
            DataMsg::KeyTranslation {
                from_mac: true,
                modifiers: 1,
                system_shortcuts: true,
                off: 1,
                changed_at: 5,
            },
            DataMsg::SystemLock {
                choice: 1,
                changed_at: 5,
            },
        ];
        for (tag, msg) in expected.iter().enumerate() {
            let bytes = bincode::serialize(msg).unwrap();
            assert_eq!(bytes[..4], (tag as u32).to_le_bytes(), "{msg:?}");
        }
    }

    #[test]
    fn image_encoding_is_stable() {
        let mut fields = Vec::new();
        fields.extend(1u32.to_le_bytes());
        fields.extend(2u32.to_le_bytes());
        fields.extend(8u64.to_le_bytes());
        fields.extend([1, 2, 3, 4, 5, 6, 7, 8]);

        let clipboard = bincode::serialize(&DataMsg::ClipboardImage(image())).unwrap();
        assert_eq!(clipboard, [&1u32.to_le_bytes()[..], &fields].concat());

        let shelf = DataMsg::ShelfItem(ShelfContent::Image(image()));
        let shelf = bincode::serialize(&shelf).unwrap();
        let tags = [5u32.to_le_bytes(), 1u32.to_le_bytes()].concat();
        assert_eq!(shelf, [tags, fields].concat());
    }

    /// Integers are little endian, and texts and lists start with a length of 8 bytes.
    #[test]
    fn other_encodings_are_stable() {
        fn assert_encoding(msg: DataMsg, parts: &[&[u8]]) {
            assert_eq!(bincode::serialize(&msg).unwrap(), parts.concat(), "{msg:?}");
        }
        let (tag, length) = (u32::to_le_bytes, u64::to_le_bytes);
        let batch = 0x0807_0605_0403_0201_u64;

        assert_encoding(
            DataMsg::ClipboardText("ab".into()),
            &[&tag(0), &length(2), b"ab"],
        );
        let files = vec![FileMeta {
            name: "a.txt".into(),
            size: 3,
        }];
        assert_encoding(
            DataMsg::FileOffer { batch, files },
            &[
                &tag(2),
                &batch.to_le_bytes(),
                &length(1),
                &length(5),
                b"a.txt",
                &3u64.to_le_bytes(),
            ],
        );
        assert_encoding(
            DataMsg::FileChunk {
                batch,
                index: 9,
                bytes: vec![1, 2],
            },
            &[
                &tag(3),
                &batch.to_le_bytes(),
                &9u32.to_le_bytes(),
                &length(2),
                &[1, 2],
            ],
        );
        assert_encoding(
            DataMsg::FileEnd {
                batch,
                hashes: vec![[7; 32]],
            },
            &[&tag(4), &batch.to_le_bytes(), &length(1), &[7; 32]],
        );
        assert_encoding(
            DataMsg::ShelfItem(ShelfContent::Text("ab".into())),
            &[&tag(5), &tag(0), &length(2), b"ab"],
        );
        for (edge, number) in ALL_EDGES.into_iter().zip(0..) {
            assert_encoding(DataMsg::ReciprocalPosition(edge), &[&tag(8), &tag(number)]);
            assert_encoding(
                DataMsg::PositionClaim {
                    edge,
                    changed_at: 5,
                },
                &[&tag(10), &tag(number), &5u64.to_le_bytes()],
            );
        }
    }

    #[tokio::test]
    async fn frame_after_an_unknown_variant_is_readable() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        let unknown_tag = 9999u32.to_le_bytes();
        a.write_all(&4u32.to_be_bytes()).await.unwrap();
        a.write_all(&unknown_tag).await.unwrap();
        write_frame(&mut a, &DataMsg::Ping).await.unwrap();

        let err = read_frame(&mut b).await.unwrap_err();
        assert!(matches!(err, FrameError::Codec(_)));
        assert_eq!(read_frame(&mut b).await.unwrap(), DataMsg::Ping);
    }

    #[tokio::test]
    async fn oversized_length_prefix_is_rejected() {
        let mut buf: &[u8] = &(MAX_FRAME_SIZE + 1).to_be_bytes();
        let err = read_frame(&mut buf).await.unwrap_err();
        assert!(matches!(err, FrameError::TooLarge(_)));
    }

    #[test]
    fn image_with_wrong_buffer_size_is_not_well_formed() {
        assert!(image().is_well_formed());
        let short = Image {
            rgba: vec![0; 3],
            ..image()
        };
        assert!(!short.is_well_formed());
        let overflowing = Image {
            width: u32::MAX,
            height: u32::MAX,
            rgba: vec![],
        };
        assert!(!overflowing.is_well_formed());
    }

    #[test]
    fn opposite_edge_is_symmetric() {
        for edge in ALL_EDGES {
            assert_eq!(edge.opposite().opposite(), edge);
            assert_ne!(edge.opposite(), edge);
        }
    }
}
