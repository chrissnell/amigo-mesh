//! Builds the data to encrypt, within the limits that MeshCore sets for itself.
//!
//! More would sometimes fit, but no MeshCore node sends it. Call [`PlainBuf::pad`] before
//! encryption. Payloads that are not encrypted are built by the `to_payload` of their view.

use crate::request::KEEP_ALIVE;
use crate::{AnonQuery, BuildError, LoginResponse, PathRef, PayloadType, PlainBuf};

/// The most bytes in a request, response or text, with everything (`src/Mesh.cpp:490`).
pub const MAX_DATAGRAM: usize = 167;
/// The most bytes in an anonymous request, with everything (`src/Mesh.cpp:514`).
pub const MAX_ANON: usize = 136;
/// The most bytes to a channel, with everything (`src/Mesh.cpp:542`).
pub const MAX_GROUP: usize = 168;
/// The most bytes of text in a message or command (`src/helpers/BaseChatMesh.h:8`).
pub const MAX_TEXT: usize = 160;
/// The same from attempt 4 on, which needs two bytes (`src/helpers/BaseChatMesh.cpp:466`).
pub const MAX_TEXT_LATE: usize = 158;
/// The most bytes of text in the reply to a command: what a datagram holds.
pub const MAX_CLI_REPLY: usize = MAX_DATAGRAM - 5;
/// The most bytes of text from a room server: what a datagram holds.
pub const MAX_SIGNED_TEXT: usize = MAX_DATAGRAM - 9;
/// The most bytes of data to a channel (`src/MeshCore.h:21`).
pub const MAX_GROUP_DATA: usize = 165;
/// The most bytes of path and extra data together in a returned path (`src/Mesh.cpp:440,452`).
pub const MAX_PATH_AND_EXTRA: usize = 161;
/// The most bytes in a password (`src/helpers/BaseChatMesh.cpp:629`).
pub const MAX_PASSWORD: usize = 15;

/// A text from a person (`src/helpers/BaseChatMesh.cpp:463-483`).
///
/// `attempt` counts from 0, and goes up to 254. Zero bytes in the text are
/// [`BuildError::Invalid`]. Other text that receivers refuse is not looked for here:
/// see [`crate::text::is_valid_text`].
pub fn text(timestamp: u32, attempt: u8, text: &[u8]) -> Result<PlainBuf, BuildError> {
    let late = [0, attempt];
    let (limit, end) = match attempt {
        0..=3 => (MAX_TEXT, &[][..]),
        4..=254 => (MAX_TEXT_LATE, &late[..]),
        255 => return Err(BuildError::Invalid),
    };
    text_parts(timestamp, 0, attempt, &[], text, limit, end)
}

/// A command to a node of which we are an admin (`src/helpers/BaseChatMesh.cpp:504-514`).
///
/// Only the low two bits of `attempt` are sent.
pub fn cli_command(timestamp: u32, attempt: u8, command: &[u8]) -> Result<PlainBuf, BuildError> {
    text_parts(timestamp, 3, attempt, &[], command, MAX_TEXT, &[])
}

/// The reply to a command (`examples/simple_repeater/MyMesh.cpp:876-892`).
pub fn cli_reply(timestamp: u32, reply: &[u8]) -> Result<PlainBuf, BuildError> {
    text_parts(timestamp, 1, 0, &[], reply, MAX_CLI_REPLY, &[])
}

/// A post from a room server, with the first bytes of its author's key
/// (`examples/simple_room_server/MyMesh.cpp:71-93`). Only the low two bits of `attempt` are sent.
pub fn signed_text(
    timestamp: u32,
    attempt: u8,
    author: [u8; 4],
    text: &[u8],
) -> Result<PlainBuf, BuildError> {
    text_parts(timestamp, 2, attempt, &author, text, MAX_SIGNED_TEXT, &[])
}

fn text_parts(
    timestamp: u32,
    kind: u8,
    attempt: u8,
    author: &[u8],
    text: &[u8],
    limit: usize,
    end: &[u8],
) -> Result<PlainBuf, BuildError> {
    let text = c_string(text, limit)?;
    let flags = kind << 2 | attempt & 0x03;
    concat(
        MAX_DATAGRAM,
        &[&timestamp.to_le_bytes(), &[flags], author, text, end],
    )
}

/// A text to a channel, as `sender: text` (`src/helpers/BaseChatMesh.cpp:530-554`).
///
/// Both together, with the two characters between them, have at most 160 bytes. MeshCore cuts a
/// text that is too long. Here it is [`BuildError::TooLarge`], so that nothing is lost unnoticed.
pub fn group_text(timestamp: u32, sender: &[u8], text: &[u8]) -> Result<PlainBuf, BuildError> {
    let sender = c_string(sender, MAX_TEXT)?;
    let text = c_string(text, MAX_TEXT)?;
    concat(
        5 + MAX_TEXT,
        &[&timestamp.to_le_bytes(), &[0], sender, b": ", text],
    )
}

/// Data to a channel (`src/helpers/BaseChatMesh.cpp:556-572`). At most 165 bytes.
pub fn group_data(data_type: u16, data: &[u8]) -> Result<PlainBuf, BuildError> {
    let len = u8::try_from(data.len()).map_err(|_| BuildError::TooLarge)?;
    concat(MAX_GROUP, &[&data_type.to_le_bytes(), &[len], data])
}

/// A request to a node that knows us (`src/helpers/BaseChatMesh.cpp:680-691`).
///
/// The body has at most 162 bytes.
pub fn request(timestamp: u32, kind: u8, body: &[u8]) -> Result<PlainBuf, BuildError> {
    concat(MAX_DATAGRAM, &[&timestamp.to_le_bytes(), &[kind], body])
}

/// Keeps a connection to a room server open (`src/helpers/BaseChatMesh.cpp:831-835`).
pub fn keep_alive(timestamp: u32, since: u32) -> Result<PlainBuf, BuildError> {
    request(timestamp, KEEP_ALIVE, &since.to_le_bytes())
}

/// The answer to a request (`examples/simple_repeater/MyMesh.cpp:295`).
///
/// `tag` is the timestamp of the request. The body has at most 163 bytes. In a returned path,
/// there is less room: see [`path_return`].
pub fn response(tag: u32, body: &[u8]) -> Result<PlainBuf, BuildError> {
    concat(MAX_DATAGRAM, &[&tag.to_le_bytes(), body])
}

/// The answer to a login (`examples/simple_repeater/MyMesh.cpp:155-164`).
pub fn login_response(answer: &LoginResponse) -> Result<PlainBuf, BuildError> {
    let status = [0, 0, u8::from(answer.is_admin), answer.permissions];
    let time = answer.server_time.to_le_bytes();
    concat(
        MAX_DATAGRAM,
        &[&time, &status, &answer.random, &[answer.level]],
    )
}

/// Any anonymous request. The body has at most 132 bytes (`src/helpers/BaseChatMesh.cpp:655-663`).
pub fn anonymous(timestamp: u32, body: &[u8]) -> Result<PlainBuf, BuildError> {
    concat(MAX_ANON, &[&timestamp.to_le_bytes(), body])
}

/// A login to a repeater or sensor (`src/helpers/BaseChatMesh.cpp:633-636`).
///
/// An empty password asks to be let in as a client that is already known. More than 15 bytes are
/// [`BuildError::TooLarge`]. A password that starts with a control character is
/// [`BuildError::Invalid`], because the receiver would take it for the number of a query.
pub fn login(timestamp: u32, password: &[u8]) -> Result<PlainBuf, BuildError> {
    let password = c_string(password, MAX_PASSWORD)?;
    if password.first().is_some_and(|&first| first < b' ') {
        return Err(BuildError::Invalid);
    }
    anonymous(timestamp, password)
}

/// A login to a room server, which then sends the posts after `since`
/// (`src/helpers/BaseChatMesh.cpp:627-632`). At most 15 bytes of password.
pub fn room_login(timestamp: u32, since: u32, password: &[u8]) -> Result<PlainBuf, BuildError> {
    let password = c_string(password, MAX_PASSWORD)?;
    concat(
        MAX_ANON,
        &[&timestamp.to_le_bytes(), &since.to_le_bytes(), password],
    )
}

/// A question to a node that need not know us (`examples/simple_repeater/MyMesh.cpp:167-229`).
///
/// It must be sent direct, and the answer takes `reply_path`.
pub fn anonymous_query(
    timestamp: u32,
    query: AnonQuery,
    reply_path: PathRef<'_>,
) -> Result<PlainBuf, BuildError> {
    let start = [query as u8, reply_path.path_len().to_byte()];
    concat(
        MAX_ANON,
        &[&timestamp.to_le_bytes(), &start, reply_path.as_bytes()],
    )
}

/// What goes along with a returned path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathExtra<'a> {
    /// Nothing. The random bytes make each packet different.
    Nothing([u8; 4]),
    /// The payload of an acknowledgement, 4 or 6 bytes.
    Ack(&'a [u8]),
    /// What [`response`] or [`login_response`] built, before padding.
    Response(&'a [u8]),
}

/// Tells a node which path leads to us (`src/Mesh.cpp:448-486`).
///
/// `path` is the path that its flood took to us. Path and extra data together have at most 161
/// bytes. An empty acknowledgement or response is [`BuildError::Invalid`].
pub fn path_return(path: PathRef<'_>, extra: PathExtra<'_>) -> Result<PlainBuf, BuildError> {
    let (extra_type, extra) = match &extra {
        PathExtra::Nothing(random) => (0xFF, &random[..]),
        PathExtra::Ack([]) | PathExtra::Response([]) => return Err(BuildError::Invalid),
        PathExtra::Ack(ack) => (PayloadType::Ack.bits(), *ack),
        PathExtra::Response(response) => (PayloadType::Response.bits(), *response),
    };
    let len = [path.path_len().to_byte()];
    concat(
        2 + MAX_PATH_AND_EXTRA,
        &[&len, path.as_bytes(), &[extra_type], extra],
    )
}

/// Receivers read texts and passwords up to the first zero byte, so there can be none inside.
fn c_string(bytes: &[u8], limit: usize) -> Result<&[u8], BuildError> {
    if bytes.len() > limit {
        return Err(BuildError::TooLarge);
    }
    if bytes.contains(&0) {
        return Err(BuildError::Invalid);
    }
    Ok(bytes)
}

fn concat(limit: usize, parts: &[&[u8]]) -> Result<PlainBuf, BuildError> {
    let mut out = PlainBuf::new();
    for part in parts {
        out.extend(part)?;
    }
    if out.len() > limit {
        Err(BuildError::TooLarge)
    } else {
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    const BYTES: [u8; 200] = [b'a'; 200];

    /// Every length up to `most` is accepted, and the next one is refused.
    #[track_caller]
    fn limit(most: usize, build: impl Fn(&[u8]) -> Result<PlainBuf, BuildError>) {
        for len in 1..=most {
            let mut plain = build(&BYTES[..len]).unwrap();
            plain.pad().unwrap();
        }
        for len in [most + 1, 200] {
            assert_eq!(build(&BYTES[..len]), Err(BuildError::TooLarge));
        }
    }

    #[test]
    fn builder_limits() {
        // `src/helpers/BaseChatMesh.cpp:465-466`
        limit(160, |bytes| text(0, 3, bytes));
        limit(158, |bytes| text(0, 4, bytes));
        // `src/helpers/BaseChatMesh.cpp:506`
        limit(160, |bytes| cli_command(0, 0, bytes));
        // `src/Mesh.cpp:490`
        limit(162, |bytes| cli_reply(0, bytes));
        limit(158, |bytes| signed_text(0, 0, [0; 4], bytes));
        limit(162, |bytes| request(0, 0, bytes));
        limit(163, |bytes| response(0, bytes));
        // `src/Mesh.cpp:514`
        limit(132, |bytes| anonymous(0, bytes));
        // `src/helpers/BaseChatMesh.cpp:629,633`
        limit(15, |bytes| login(0, bytes));
        limit(15, |bytes| room_login(0, 0, bytes));
        // `src/helpers/BaseChatMesh.cpp:544`: the name and the two characters after it count.
        limit(160 - 5, |bytes| group_text(0, b"Ann", bytes));
        limit(160 - 2, |bytes| group_text(0, bytes, b""));
        // `src/Mesh.cpp:542`, `src/MeshCore.h:21`
        limit(165, |bytes| group_data(0, bytes));
        // `src/Mesh.cpp:440,452`
        let empty = PathRef::empty(PathHashSize::One);
        let full = PathRef::parse(0x60, &[1; 64]).unwrap();
        limit(161, |bytes| path_return(empty, PathExtra::Ack(bytes)));
        limit(97, |bytes| path_return(full, PathExtra::Response(bytes)));
        // The longest path always leaves room for these.
        assert!(path_return(full, PathExtra::Nothing([0; 4])).is_ok());
        assert!(anonymous_query(0, AnonQuery::Basic, full).is_ok());
    }

    /// The largest data of each kind, padded, fits a packet (`src/MeshCore.h:20`).
    #[test]
    fn largest_payloads_fit() {
        let padded = |len| {
            let mut plain = PlainBuf::from_slice(&BYTES[..len]).unwrap();
            plain.pad().unwrap();
            plain
        };
        let sealed = |plain: &PlainBuf| {
            let sealed = Sealed {
                mac: [1, 2],
                ciphertext: plain.as_slice(),
            };
            assert!(sealed.can_open());
            let (to, from) = (NodeHash([3]), NodeHash([4]));
            [
                Addressed { to, from, sealed }.to_payload(),
                Group {
                    channel: ChannelHash([5]),
                    sealed,
                }
                .to_payload(),
                Anon {
                    to,
                    from: PublicKey([6; 32]),
                    sealed,
                }
                .to_payload(),
            ]
            .map(|payload| payload.map(|payload| payload.len()))
        };
        assert_eq!(sealed(&padded(MAX_DATAGRAM))[0], Ok(180));
        assert_eq!(sealed(&padded(2 + MAX_PATH_AND_EXTRA))[0], Ok(180));
        assert_eq!(sealed(&padded(MAX_GROUP))[1], Ok(179));
        assert_eq!(sealed(&padded(MAX_ANON))[2], Ok(179));
        assert_eq!(sealed(&padded(MAX_ANON + 9))[2], Err(BuildError::TooLarge));
    }

    /// `src/helpers/BaseChatMesh.cpp:468-480,508-511`
    #[test]
    fn built_texts() {
        assert_eq!(text(1, 2, b"hi").unwrap().as_slice(), b"\x01\0\0\0\x02hi");
        assert_eq!(
            text(1, 6, b"hi").unwrap().as_slice(),
            b"\x01\0\0\0\x02hi\0\x06"
        );
        assert_eq!(
            cli_command(1, 5, b"ver").unwrap().as_slice(),
            b"\x01\0\0\0\x0Dver"
        );
        assert_eq!(cli_reply(1, b"OK").unwrap().as_slice(), b"\x01\0\0\0\x04OK");
        let signed = signed_text(1, 3, [9; 4], b"hi").unwrap();
        assert_eq!(signed.as_slice(), b"\x01\0\0\0\x0B\x09\x09\x09\x09hi");
        assert_eq!(text(1, 255, b"hi"), Err(BuildError::Invalid));
        assert_eq!(text(1, 0, b"h\0i"), Err(BuildError::Invalid));
    }

    #[test]
    fn built_texts_are_read_back() {
        for attempt in 0..=254 {
            let mut plain = text(7, attempt, "é".as_bytes()).unwrap();
            plain.pad().unwrap();
            let view = Text::parse(plain.as_slice()).unwrap();
            assert_eq!((view.timestamp, view.attempt), (7, attempt));
            assert_eq!((view.kind, view.as_str()), (TextKind::Plain, Some("é")));
        }
    }

    /// `src/helpers/BaseChatMesh.cpp:536-546,566-570`
    #[test]
    fn built_group_messages() {
        assert_eq!(
            group_text(1, b"Ann", b"hi").unwrap().as_slice(),
            b"\x01\0\0\0\0Ann: hi"
        );
        assert_eq!(group_text(1, b"A\0", b"hi"), Err(BuildError::Invalid));
        assert_eq!(
            group_data(0x1234, &[7, 8]).unwrap().as_slice(),
            [0x34, 0x12, 2, 7, 8]
        );
    }

    /// `src/helpers/BaseChatMesh.cpp:627-636,831-835`,
    /// `examples/simple_repeater/MyMesh.cpp:155-164,167-171`
    #[test]
    fn built_requests() {
        assert_eq!(request(1, 6, &[7]).unwrap().as_slice(), [1, 0, 0, 0, 6, 7]);
        assert_eq!(
            keep_alive(1, 2).unwrap().as_slice(),
            [1, 0, 0, 0, 2, 2, 0, 0, 0]
        );
        assert_eq!(response(1, &[7]).unwrap().as_slice(), [1, 0, 0, 0, 7]);
        assert_eq!(login(1, b"pw").unwrap().as_slice(), b"\x01\0\0\0pw");
        assert_eq!(login(1, b"").unwrap().as_slice(), b"\x01\0\0\0");
        assert_eq!(login(1, b"\x01pw"), Err(BuildError::Invalid));
        assert_eq!(
            room_login(1, 2, b"pw").unwrap().as_slice(),
            b"\x01\0\0\0\x02\0\0\0pw"
        );
        let path = PathRef::parse(0x41, &[8, 9]).unwrap();
        let query = anonymous_query(1, AnonQuery::Owner, path).unwrap();
        assert_eq!(query.as_slice(), [1, 0, 0, 0, 2, 0x41, 8, 9]);
        let body = AnonRequest::parse(query.as_slice()).unwrap().body;
        assert_eq!(
            body,
            AnonBody::Query {
                query: AnonQuery::Owner,
                reply_path: path
            }
        );

        let answer = LoginResponse {
            server_time: 1,
            is_admin: true,
            permissions: 3,
            random: [5, 6, 7, 8],
            level: 2,
        };
        let plain = login_response(&answer).unwrap();
        assert_eq!(plain.as_slice(), [1, 0, 0, 0, 0, 0, 1, 3, 5, 6, 7, 8, 2]);
        assert_eq!(LoginResponse::parse(plain.as_slice()), Ok(answer));
    }

    /// `src/Mesh.cpp:469-478`
    #[test]
    fn built_path_return() {
        let path = PathRef::parse(0x41, &[8, 9]).unwrap();
        let build = |extra| path_return(path, extra);
        let ack = build(PathExtra::Ack(&[1, 2, 3, 4])).unwrap();
        assert_eq!(ack.as_slice(), [0x41, 8, 9, 3, 1, 2, 3, 4]);
        let response = build(PathExtra::Response(&[1, 2])).unwrap();
        assert_eq!(response.as_slice(), [0x41, 8, 9, 1, 1, 2]);
        let nothing = build(PathExtra::Nothing([1, 2, 3, 4])).unwrap();
        assert_eq!(nothing.as_slice(), [0x41, 8, 9, 0xFF, 1, 2, 3, 4]);
        assert_eq!(build(PathExtra::Ack(&[])), Err(BuildError::Invalid));

        let view = PathReturn::parse(ack.as_slice()).unwrap();
        assert_eq!((view.path, view.ack()), (path, Some(AckCode([1, 2, 3, 4]))));
    }
}
