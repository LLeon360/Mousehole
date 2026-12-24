//! The messages of the input connection, which carries keyboard and mouse between two computers.
//!
//! Each message is one datagram: the number of its [`EventType`] followed by its fields in
//! big-endian order. The two computers may run different versions, so existing numbers and
//! layouts must not change. A receiver ignores numbers it does not know, so new messages can be
//! added at the end.

use input_event::{Event as InputEvent, KeyboardEvent, PointerEvent};
use num_enum::{IntoPrimitive, TryFromPrimitive, TryFromPrimitiveError};
use paste::paste;
use std::{
    fmt::{Debug, Display, Formatter},
    mem::size_of,
};
use thiserror::Error;

/// defines the maximum size an encoded event can take up
/// this is currently the pointer motion event
/// type: u8, time: u32, dx: f64, dy: f64
pub const MAX_EVENT_SIZE: usize = size_of::<u8>() + size_of::<u32>() + 2 * size_of::<f64>();

/// error type for protocol violations
#[derive(Debug, Error)]
pub enum ProtocolError {
    /// event type does not exist
    #[error("invalid event id: `{0}`")]
    InvalidEventId(#[from] TryFromPrimitiveError<EventType>),
    /// position type does not exist
    #[error("invalid position: `{0}`")]
    InvalidPosition(#[from] TryFromPrimitiveError<Position>),
}

/// Position of a client
#[derive(Clone, Copy, Debug, TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Display for Position {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

/// A message of the input connection.
#[derive(Clone, Copy, Debug)]
pub enum ProtoEvent {
    /// notify a client that the cursor entered its region at the given position.
    /// Answered with [`ProtoEvent::Ack`]; input is only sent after that.
    Enter(Position),
    /// The pointer goes back. The controlling computer sends this when it stops controlling the
    /// other one, which answers with [`ProtoEvent::Ack`]. The controlled computer sends it when
    /// the pointer reaches the edge it came from; that is not acknowledged, but the controlling
    /// computer sends its own `Leave` in response.
    /// The serial is not used and always 0.
    Leave(u32),
    /// acknowledge an [`ProtoEvent::Enter`] or [`ProtoEvent::Leave`] event.
    /// The serial is not used and always 0.
    Ack(u32),
    /// Input event
    Input(InputEvent),
    /// Ping event for tracking unresponsive clients.
    /// A client has to respond with [`ProtoEvent::Pong`].
    Ping,
    /// Response to [`ProtoEvent::Ping`], true if emulation is enabled / available
    Pong(bool),
    /// The short commit hash of the sender's build in ASCII, used to warn about different
    /// versions. The connecting side sends it once and the listening side answers with its own.
    Hello { commit: [u8; 8] },
    /// Whether the controlled computer is in game mode, in which it takes no input from others. Sent
    /// before each `Pong(false)` while it is, and once when it ends. It only explains the
    /// `Pong(false)`, so it does no harm if it is lost or not understood.
    GameMode(bool),
    /// Which system the sender runs, see [`SYSTEM_WINDOWS`] and the others. The connecting side
    /// sends it a few times on a new connection, and the listening side answers with its own. It decides
    /// how keys are translated, so a peer that does not send it gets them unchanged.
    System(u8),
    /// The controlling computer lists the edges of the controlled one behind which its arrangement
    /// has another computer, one bit for each [`Position`]. It repeats this while it has control. A
    /// controlled computer that receives it reports those edges with [`ProtoEvent::EdgeReached`]
    /// and does not move on to computers of its own.
    Onward(u8),
    /// The pointer on the controlled computer reached one of the edges listed by
    /// [`ProtoEvent::Onward`]. The controlling computer decides where control goes.
    EdgeReached(Position),
}

pub const SYSTEM_WINDOWS: u8 = 1;
pub const SYSTEM_MAC: u8 = 2;
pub const SYSTEM_LINUX: u8 = 3;

impl Display for ProtoEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoEvent::Enter(s) => write!(f, "Enter({s})"),
            ProtoEvent::Leave(s) => write!(f, "Leave({s})"),
            ProtoEvent::Ack(s) => write!(f, "Ack({s})"),
            ProtoEvent::Input(e) => write!(f, "{e}"),
            ProtoEvent::Ping => write!(f, "ping"),
            ProtoEvent::Pong(alive) => {
                write!(
                    f,
                    "pong: {}",
                    if *alive { "alive" } else { "not available" }
                )
            }
            ProtoEvent::Hello { commit } => {
                let s = std::str::from_utf8(commit).unwrap_or("????????");
                write!(f, "Hello({s})")
            }
            ProtoEvent::GameMode(on) => write!(f, "GameMode({on})"),
            ProtoEvent::System(system) => write!(f, "System({system})"),
            ProtoEvent::Onward(edges) => write!(f, "Onward({edges:#06b})"),
            ProtoEvent::EdgeReached(pos) => write!(f, "EdgeReached({pos})"),
        }
    }
}

/// The first byte of a message. Add new ones only at the end.
#[derive(TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum EventType {
    PointerMotion,
    PointerButton,
    PointerAxis,
    PointerAxisValue120,
    KeyboardKey,
    KeyboardModifiers,
    Ping,
    Pong,
    Enter,
    Leave,
    Ack,
    Hello,
    GameMode,
    System,
    Onward,
    EdgeReached,
}

impl ProtoEvent {
    fn event_type(&self) -> EventType {
        match self {
            ProtoEvent::Input(e) => match e {
                InputEvent::Pointer(p) => match p {
                    PointerEvent::Motion { .. } => EventType::PointerMotion,
                    PointerEvent::Button { .. } => EventType::PointerButton,
                    PointerEvent::Axis { .. } => EventType::PointerAxis,
                    PointerEvent::AxisDiscrete120 { .. } => EventType::PointerAxisValue120,
                },
                InputEvent::Keyboard(k) => match k {
                    KeyboardEvent::Key { .. } => EventType::KeyboardKey,
                    KeyboardEvent::Modifiers { .. } => EventType::KeyboardModifiers,
                },
            },
            ProtoEvent::Ping => EventType::Ping,
            ProtoEvent::Pong(_) => EventType::Pong,
            ProtoEvent::Enter(_) => EventType::Enter,
            ProtoEvent::Leave(_) => EventType::Leave,
            ProtoEvent::Ack(_) => EventType::Ack,
            ProtoEvent::Hello { .. } => EventType::Hello,
            ProtoEvent::GameMode(_) => EventType::GameMode,
            ProtoEvent::System(_) => EventType::System,
            ProtoEvent::Onward(_) => EventType::Onward,
            ProtoEvent::EdgeReached(_) => EventType::EdgeReached,
        }
    }
}

impl TryFrom<[u8; MAX_EVENT_SIZE]> for ProtoEvent {
    type Error = ProtocolError;

    fn try_from(buf: [u8; MAX_EVENT_SIZE]) -> Result<Self, Self::Error> {
        let mut buf = &buf[..];
        let event_type = decode_u8(&mut buf)?;
        match EventType::try_from(event_type)? {
            EventType::PointerMotion => {
                Ok(Self::Input(InputEvent::Pointer(PointerEvent::Motion {
                    time: decode_u32(&mut buf)?,
                    dx: decode_f64(&mut buf)?,
                    dy: decode_f64(&mut buf)?,
                })))
            }
            EventType::PointerButton => {
                Ok(Self::Input(InputEvent::Pointer(PointerEvent::Button {
                    time: decode_u32(&mut buf)?,
                    button: decode_u32(&mut buf)?,
                    state: decode_u32(&mut buf)?,
                })))
            }
            EventType::PointerAxis => Ok(Self::Input(InputEvent::Pointer(PointerEvent::Axis {
                time: decode_u32(&mut buf)?,
                axis: decode_u8(&mut buf)?,
                value: decode_f64(&mut buf)?,
            }))),
            EventType::PointerAxisValue120 => Ok(Self::Input(InputEvent::Pointer(
                PointerEvent::AxisDiscrete120 {
                    axis: decode_u8(&mut buf)?,
                    value: decode_i32(&mut buf)?,
                },
            ))),
            EventType::KeyboardKey => Ok(Self::Input(InputEvent::Keyboard(KeyboardEvent::Key {
                time: decode_u32(&mut buf)?,
                key: decode_u32(&mut buf)?,
                state: decode_u8(&mut buf)?,
            }))),
            EventType::KeyboardModifiers => Ok(Self::Input(InputEvent::Keyboard(
                KeyboardEvent::Modifiers {
                    depressed: decode_u32(&mut buf)?,
                    latched: decode_u32(&mut buf)?,
                    locked: decode_u32(&mut buf)?,
                    group: decode_u32(&mut buf)?,
                },
            ))),
            EventType::Ping => Ok(Self::Ping),
            EventType::Pong => Ok(Self::Pong(decode_u8(&mut buf)? != 0)),
            EventType::Enter => Ok(Self::Enter(decode_u8(&mut buf)?.try_into()?)),
            EventType::Leave => Ok(Self::Leave(decode_u32(&mut buf)?)),
            EventType::Ack => Ok(Self::Ack(decode_u32(&mut buf)?)),
            EventType::Hello => {
                let mut commit = [0u8; 8];
                for b in commit.iter_mut() {
                    *b = decode_u8(&mut buf)?;
                }
                Ok(Self::Hello { commit })
            }
            EventType::GameMode => Ok(Self::GameMode(decode_u8(&mut buf)? != 0)),
            EventType::System => Ok(Self::System(decode_u8(&mut buf)?)),
            EventType::Onward => Ok(Self::Onward(decode_u8(&mut buf)?)),
            EventType::EdgeReached => Ok(Self::EdgeReached(decode_u8(&mut buf)?.try_into()?)),
        }
    }
}

impl From<ProtoEvent> for ([u8; MAX_EVENT_SIZE], usize) {
    fn from(event: ProtoEvent) -> Self {
        let mut buf = [0u8; MAX_EVENT_SIZE];
        let mut len = 0usize;
        {
            let mut buf = &mut buf[..];
            let buf = &mut buf;
            let len = &mut len;
            encode_u8(buf, len, event.event_type() as u8);
            match event {
                ProtoEvent::Input(event) => match event {
                    InputEvent::Pointer(p) => match p {
                        PointerEvent::Motion { time, dx, dy } => {
                            encode_u32(buf, len, time);
                            encode_f64(buf, len, dx);
                            encode_f64(buf, len, dy);
                        }
                        PointerEvent::Button {
                            time,
                            button,
                            state,
                        } => {
                            encode_u32(buf, len, time);
                            encode_u32(buf, len, button);
                            encode_u32(buf, len, state);
                        }
                        PointerEvent::Axis { time, axis, value } => {
                            encode_u32(buf, len, time);
                            encode_u8(buf, len, axis);
                            encode_f64(buf, len, value);
                        }
                        PointerEvent::AxisDiscrete120 { axis, value } => {
                            encode_u8(buf, len, axis);
                            encode_i32(buf, len, value);
                        }
                    },
                    InputEvent::Keyboard(k) => match k {
                        KeyboardEvent::Key { time, key, state } => {
                            encode_u32(buf, len, time);
                            encode_u32(buf, len, key);
                            encode_u8(buf, len, state);
                        }
                        KeyboardEvent::Modifiers {
                            depressed,
                            latched,
                            locked,
                            group,
                        } => {
                            encode_u32(buf, len, depressed);
                            encode_u32(buf, len, latched);
                            encode_u32(buf, len, locked);
                            encode_u32(buf, len, group);
                        }
                    },
                },
                ProtoEvent::Ping => {}
                ProtoEvent::Pong(alive) => encode_u8(buf, len, alive as u8),
                ProtoEvent::GameMode(on) => encode_u8(buf, len, on as u8),
                ProtoEvent::System(system) => encode_u8(buf, len, system),
                ProtoEvent::Onward(edges) => encode_u8(buf, len, edges),
                ProtoEvent::EdgeReached(pos) => encode_u8(buf, len, pos as u8),
                ProtoEvent::Enter(pos) => encode_u8(buf, len, pos as u8),
                ProtoEvent::Leave(serial) => encode_u32(buf, len, serial),
                ProtoEvent::Ack(serial) => encode_u32(buf, len, serial),
                ProtoEvent::Hello { commit } => {
                    for b in commit.iter() {
                        encode_u8(buf, len, *b);
                    }
                }
            }
        }
        (buf, len)
    }
}

macro_rules! decode_impl {
    ($t:ty) => {
        paste! {
            fn [<decode_ $t>](data: &mut &[u8]) -> Result<$t, ProtocolError> {
                let (int_bytes, rest) = data.split_at(size_of::<$t>());
                *data = rest;
                Ok($t::from_be_bytes(int_bytes.try_into().unwrap()))
            }
        }
    };
}

decode_impl!(u8);
decode_impl!(u32);
decode_impl!(i32);
decode_impl!(f64);

macro_rules! encode_impl {
    ($t:ty) => {
        paste! {
            fn [<encode_ $t>](buf: &mut &mut [u8], amt: &mut usize, n: $t) {
                let src = n.to_be_bytes();
                let data = std::mem::take(buf);
                let (int_bytes, rest) = data.split_at_mut(size_of::<$t>());
                int_bytes.copy_from_slice(&src);
                *amt += size_of::<$t>();
                *buf = rest
            }
        }
    };
}

encode_impl!(u8);
encode_impl!(u32);
encode_impl!(i32);
encode_impl!(f64);

#[cfg(test)]
mod tests {
    use super::*;

    /// Computers running different versions must understand each other, so the encoding of a
    /// message may never change. The first byte is its number.
    #[test]
    fn messages_keep_their_encoding() {
        let pointer = |event| ProtoEvent::Input(InputEvent::Pointer(event));
        let keyboard = |event| ProtoEvent::Input(InputEvent::Keyboard(event));
        let messages: [(ProtoEvent, &[u8]); 16] = [
            (
                pointer(PointerEvent::Motion {
                    time: 0x01020304,
                    dx: -1.5,
                    dy: 2.25,
                }),
                &[
                    0, 1, 2, 3, 4, // time
                    0xbf, 0xf8, 0, 0, 0, 0, 0, 0, // dx
                    0x40, 0x02, 0, 0, 0, 0, 0, 0, // dy
                ],
            ),
            (
                pointer(PointerEvent::Button {
                    time: 1,
                    button: 0x110,
                    state: 2,
                }),
                &[1, 0, 0, 0, 1, 0, 0, 1, 0x10, 0, 0, 0, 2],
            ),
            (
                pointer(PointerEvent::Axis {
                    time: 2,
                    axis: 1,
                    value: -3.5,
                }),
                &[2, 0, 0, 0, 2, 1, 0xc0, 0x0c, 0, 0, 0, 0, 0, 0],
            ),
            (
                pointer(PointerEvent::AxisDiscrete120 {
                    axis: 1,
                    value: -120,
                }),
                &[3, 1, 0xff, 0xff, 0xff, 0x88],
            ),
            (
                keyboard(KeyboardEvent::Key {
                    time: 1,
                    key: 30,
                    state: 2,
                }),
                &[4, 0, 0, 0, 1, 0, 0, 0, 30, 2],
            ),
            (
                keyboard(KeyboardEvent::Modifiers {
                    depressed: 1,
                    latched: 2,
                    locked: 3,
                    group: 4,
                }),
                &[5, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4],
            ),
            (ProtoEvent::Ping, &[6]),
            (ProtoEvent::Pong(true), &[7, 1]),
            (ProtoEvent::Enter(Position::Bottom), &[8, 3]),
            (ProtoEvent::Leave(5), &[9, 0, 0, 0, 5]),
            (ProtoEvent::Ack(6), &[10, 0, 0, 0, 6]),
            (
                ProtoEvent::Hello {
                    commit: *b"c3b5d20f",
                },
                b"\x0bc3b5d20f",
            ),
            (ProtoEvent::GameMode(true), &[12, 1]),
            (ProtoEvent::System(SYSTEM_MAC), &[13, 2]),
            (ProtoEvent::Onward(0b0101), &[14, 5]),
            (ProtoEvent::EdgeReached(Position::Top), &[15, 2]),
        ];
        for (message, bytes) in messages {
            let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = message.into();
            assert_eq!(&buf[..len], bytes, "{message:?}");
            let decoded = ProtoEvent::try_from(buf).unwrap();
            assert_eq!(format!("{decoded:?}"), format!("{message:?}"));
        }
        let positions = [
            Position::Left,
            Position::Right,
            Position::Top,
            Position::Bottom,
        ];
        assert_eq!(positions.map(u8::from), [0, 1, 2, 3]);
    }
}
