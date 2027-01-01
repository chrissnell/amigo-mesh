//! Requests and responses, once decrypted.
//!
//! What the body means depends on the kind of request, and is not decided here.

use crate::ParseError;
use crate::bytes::Reader;

/// The kind of a request that only keeps a connection to a room server open
/// (`examples/simple_repeater/MyMesh.cpp:57`).
pub const KEEP_ALIVE: u8 = 0x02;

/// A request from a node that is logged in (`examples/simple_repeater/MyMesh.cpp:292-295`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request<'a> {
    /// The sender's clock, in Unix seconds. The response repeats it.
    pub timestamp: u32,
    /// What is asked for.
    pub kind: u8,
    /// Depends on the kind. It ends with any padding.
    pub body: &'a [u8],
}

impl<'a> Request<'a> {
    /// Reads decrypted data. Needs 5 bytes.
    pub fn parse(plain: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(plain);
        let mut fixed = || Some((from.u32()?, from.u8()?));
        let (timestamp, kind) = fixed().ok_or(ParseError::Malformed)?;
        Ok(Self {
            timestamp,
            kind,
            body: from.0,
        })
    }

    /// For a keep-alive request, the time of the last post that the sender has
    /// (`src/helpers/BaseChatMesh.cpp:831-835`).
    pub fn keep_alive_since(&self) -> Option<u32> {
        if self.kind != KEEP_ALIVE {
            return None;
        }
        Reader(self.body).u32()
    }
}

/// The answer to a request (`examples/simple_repeater/MyMesh.cpp:295`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Response<'a> {
    /// The timestamp of the request. In the answer to a login, the time of the server instead:
    /// see [`LoginResponse`].
    pub tag: u32,
    /// Depends on the request. It ends with any padding.
    pub body: &'a [u8],
}

impl<'a> Response<'a> {
    /// Reads decrypted data. Needs 4 bytes.
    pub fn parse(plain: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(plain);
        let tag = from.u32().ok_or(ParseError::Malformed)?;
        Ok(Self { tag, body: from.0 })
    }
}

/// The answer to a successful login (`examples/simple_repeater/MyMesh.cpp:155-164`).
/// A refused login gets no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoginResponse {
    /// The server's clock, in Unix seconds.
    pub server_time: u32,
    /// Whether the client is an admin.
    pub is_admin: bool,
    /// What the client may do.
    pub permissions: u8,
    /// Makes each answer a different packet.
    pub random: [u8; 4],
    /// Which requests the server knows. 2 for the MeshCore version named in this crate.
    pub level: u8,
}

impl LoginResponse {
    /// Reads decrypted data. Needs 13 bytes, and 0 for "OK" after the time.
    pub fn parse(plain: &[u8]) -> Result<Self, ParseError> {
        let mut from = Reader(plain);
        let mut read = || {
            let server_time = from.u32()?;
            // The second byte was once an interval for keep-alive requests.
            let [0, _, admin, permissions] = from.array()? else {
                return None;
            };
            let (random, level) = (from.array()?, from.u8()?);
            Some(Self {
                server_time,
                is_admin: admin == 1,
                permissions,
                random,
                level,
            })
        };
        read().ok_or(ParseError::Malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `examples/simple_repeater/MyMesh.cpp:292-297`, `src/helpers/BaseChatMesh.cpp:707-717`
    #[test]
    fn request_layout() {
        let request = Request::parse(&[1, 0, 0, 0, 6, 7, 8, 0]).unwrap();
        assert_eq!(
            (request.timestamp, request.kind, request.body),
            (1, 6, &[7, 8, 0][..])
        );
        assert_eq!(request.keep_alive_since(), None);
        assert!(Request::parse(&[0; 5]).unwrap().body.is_empty());
        assert_eq!(Request::parse(&[0; 4]), Err(ParseError::Malformed));
    }

    /// `src/helpers/BaseChatMesh.cpp:831-835`
    #[test]
    fn keep_alive_layout() {
        let request = Request::parse(&[1, 0, 0, 0, 2, 9, 0, 0, 0, 0]).unwrap();
        assert_eq!(request.keep_alive_since(), Some(9));
        assert_eq!(
            Request::parse(&[1, 0, 0, 0, 2, 9])
                .unwrap()
                .keep_alive_since(),
            None
        );
    }

    /// `examples/simple_repeater/MyMesh.cpp:295`
    #[test]
    fn response_layout() {
        let response = Response::parse(&[1, 0, 0, 0, 7]).unwrap();
        assert_eq!((response.tag, response.body), (1, &[7][..]));
        assert_eq!(Response::parse(&[0; 3]), Err(ParseError::Malformed));
    }

    /// `examples/simple_repeater/MyMesh.cpp:155-164`
    #[test]
    fn login_response_layout() {
        let mut plain = [5, 0, 0, 0, 0, 0, 1, 3, 1, 2, 3, 4, 2, 0, 0, 0];
        let expected = LoginResponse {
            server_time: 5,
            is_admin: true,
            permissions: 3,
            random: [1, 2, 3, 4],
            level: 2,
        };
        assert_eq!(LoginResponse::parse(&plain), Ok(expected));
        assert_eq!(LoginResponse::parse(&plain[..13]), Ok(expected));
        assert_eq!(
            LoginResponse::parse(&plain[..12]),
            Err(ParseError::Malformed)
        );
        plain[4] = 1;
        assert_eq!(LoginResponse::parse(&plain), Err(ParseError::Malformed));
    }
}
