//! Requests from senders that the receiver may not know, such as logins.

use core::fmt;

use crate::advert::until_zero;
use crate::bytes::Reader;
use crate::{BuildError, NodeHash, ParseError, PathRef, PayloadBuf, PublicKey, Sealed};

/// An anonymous request before decryption (`src/Mesh.cpp:197-224`).
///
/// It has two minimum lengths, as explained in [`crate::outer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anon<'a> {
    /// The destination. Several nodes can have the same one.
    pub to: NodeHash,
    /// The sender's whole key, so that the receiver can calculate the shared secret.
    pub from: PublicKey,
    /// The encrypted part.
    pub sealed: Sealed<'a>,
}

impl<'a> Anon<'a> {
    /// Needs 36 bytes. Can be opened from 51.
    pub fn parse(payload: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(payload);
        let mut read = || {
            let to = NodeHash(from.array()?);
            let key = PublicKey(from.array()?);
            Some(Self {
                to,
                from: key,
                sealed: Sealed::read(from)?,
            })
        };
        read().ok_or(ParseError::Malformed)
    }

    /// The payload on air (`src/Mesh.cpp:526-535`).
    pub fn to_payload(&self) -> Result<PayloadBuf, BuildError> {
        let mut out = PayloadBuf::new();
        out.extend(&self.to.0)?;
        out.extend(&self.from.0)?;
        self.sealed.put(&mut out)?;
        Ok(out)
    }
}

/// An anonymous request to a repeater or sensor, once decrypted
/// (`examples/simple_repeater/MyMesh.cpp:699-720`).
///
/// A login to a room server has another layout: see [`crate::build::room_login`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnonRequest<'a> {
    /// The sender's clock, in Unix seconds.
    pub timestamp: u32,
    /// What is asked for.
    pub body: AnonBody<'a>,
}

/// What an anonymous request asks for. The first byte tells a password from a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnonBody<'a> {
    /// A login. The password is blank if the sender expects to be known already.
    Login(Password<'a>),
    /// A question. MeshCore answers it only if it came direct.
    Query {
        /// What the question is.
        query: AnonQuery,
        /// The path that the answer has to take.
        reply_path: PathRef<'a>,
    },
    /// A number without a known meaning.
    Unknown(u8),
}

/// What can be asked without a login (`examples/simple_repeater/MyMesh.cpp:68-70`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "record", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
pub enum AnonQuery {
    /// The names of the regions that are relayed.
    Regions = 1,
    /// The node's name and its owner.
    Owner = 2,
    /// The node's clock and a few flags.
    Basic = 3,
}

/// A password as received. `Debug` does not print it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Password<'a>(pub &'a [u8]);

impl fmt::Debug for Password<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(..)")
    }
}

impl<'a> AnonRequest<'a> {
    /// Reads decrypted data. Needs 5 bytes, and the whole reply path if it has one.
    pub fn parse(plain: &'a [u8]) -> Result<Self, ParseError> {
        let mut from = Reader(plain);
        let timestamp = from.u32().ok_or(ParseError::Malformed)?;
        let password = until_zero(from.0);
        let query = match from.u8().ok_or(ParseError::Malformed)? {
            0 | b' '.. => {
                return Ok(Self {
                    timestamp,
                    body: AnonBody::Login(Password(password)),
                });
            }
            1 => AnonQuery::Regions,
            2 => AnonQuery::Owner,
            3 => AnonQuery::Basic,
            other => {
                return Ok(Self {
                    timestamp,
                    body: AnonBody::Unknown(other),
                });
            }
        };
        let reply_path = PathRef::read(&mut from).map_err(|_| ParseError::Malformed)?;
        Ok(Self {
            timestamp,
            body: AnonBody::Query { query, reply_path },
        })
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::{format, vec::Vec};

    use super::*;

    /// `src/Mesh.cpp:198-202,526-535`
    #[test]
    fn anon_layout() {
        let payload: Vec<u8> = (0..51).collect();
        let view = Anon::parse(&payload).unwrap();
        assert_eq!(
            (view.to, &view.from.0[..]),
            (NodeHash([0]), &payload[1..33])
        );
        assert_eq!(
            (view.sealed.mac, view.sealed.ciphertext),
            ([33, 34], &payload[35..])
        );
        assert_eq!(view.to_payload().unwrap().as_slice(), payload);
    }

    /// `src/helpers/BaseChatMesh.cpp:633-636`, `examples/simple_repeater/MyMesh.cpp:710`
    #[test]
    fn login_layout() {
        let login = |plain| match AnonRequest::parse(plain).unwrap() {
            AnonRequest {
                timestamp: 1,
                body: AnonBody::Login(password),
            } => password.0,
            other => panic!("{other:?}"),
        };
        assert_eq!(login(b"\x01\0\0\0secret\0\0\0\0\0\0"), b"secret");
        assert_eq!(login(b"\x01\0\0\0 \0\0"), b" ");
        assert_eq!(login(b"\x01\0\0\0\xFF"), b"\xFF");
        assert_eq!(login(b"\x01\0\0\0\0abc"), b"");
        assert_eq!(AnonRequest::parse(&[0; 4]), Err(ParseError::Malformed));
    }

    #[test]
    fn password_is_not_printed() {
        let request = AnonRequest::parse(b"\0\0\0\0secret").unwrap();
        assert!(!format!("{request:?}").contains("secret"));
        assert_eq!(format!("{:?}", Password(b"secret")), "Password(..)");
    }

    /// `examples/simple_repeater/MyMesh.cpp:68-70,167-229,712-720`
    #[test]
    fn anonymous_query_layout() {
        for (number, query) in [
            (1, AnonQuery::Regions),
            (2, AnonQuery::Owner),
            (3, AnonQuery::Basic),
        ] {
            assert_eq!(query as u8, number);
            let plain = [1, 0, 0, 0, number, 0x41, 7, 8, 0, 0];
            let AnonBody::Query {
                query: found,
                reply_path,
            } = AnonRequest::parse(&plain).unwrap().body
            else {
                panic!("not a query");
            };
            assert_eq!((found, reply_path.as_bytes()), (query, &[7, 8][..]));
        }
        for number in 4..0x20 {
            let plain = [0, 0, 0, 0, number];
            let body = AnonRequest::parse(&plain).unwrap().body;
            assert_eq!(body, AnonBody::Unknown(number));
        }
    }

    #[test]
    fn cut_reply_path_refused() {
        let plain = [1, 0, 0, 0, 1, 0x41, 7, 8];
        assert!(AnonRequest::parse(&plain).is_ok());
        for len in 5..8 {
            assert_eq!(
                AnonRequest::parse(&plain[..len]),
                Err(ParseError::Malformed)
            );
        }
    }
}
