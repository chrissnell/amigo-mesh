//! Hex strings for saved values, so that recordings can be read by people.

use core::fmt;

use serde::de::{Deserializer, Error, Visitor};

struct HexVisitor<const N: usize>;

impl<const N: usize> Visitor<'_> for HexVisitor<N> {
    type Value = ([u8; N], usize);

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "at most {N} bytes in hex")
    }

    fn visit_str<E: Error>(self, text: &str) -> Result<Self::Value, E> {
        let (pairs, odd) = text.as_bytes().as_chunks::<2>();
        if !odd.is_empty() || pairs.len() > N {
            return Err(E::invalid_length(text.len(), &self));
        }
        let digit = |c: u8| {
            char::from(c)
                .to_digit(16)
                .and_then(|d| u8::try_from(d).ok())
        };
        let mut bytes = [0; N];
        for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
            let (Some(high), Some(low)) = (digit(*high), digit(*low)) else {
                return Err(E::custom("not a hex digit"));
            };
            *byte = high << 4 | low;
        }
        Ok((bytes, pairs.len()))
    }
}

/// At most `N` bytes, and how many there were.
pub(crate) fn up_to_from_hex<'de, const N: usize, D: Deserializer<'de>>(
    from: D,
) -> Result<([u8; N], usize), D::Error> {
    from.deserialize_str(HexVisitor)
}

/// Exactly `N` bytes.
pub(crate) fn bytes_from_hex<'de, const N: usize, D: Deserializer<'de>>(
    from: D,
) -> Result<[u8; N], D::Error> {
    match up_to_from_hex(from)? {
        (bytes, len) if len == N => Ok(bytes),
        (_, len) => Err(D::Error::invalid_length(len, &"the full length")),
    }
}

#[cfg(test)]
mod tests {
    use core::fmt::Debug;

    use serde::{Serialize, de::DeserializeOwned};

    use crate::*;

    fn round_trip<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: T, json: &str) {
        assert_eq!(serde_json::to_string(&value).unwrap(), json);
        assert_eq!(serde_json::from_str::<T>(json).unwrap(), value);
    }

    #[test]
    fn values_round_trip() {
        round_trip(AckCode([0, 1, 0xAB, 0xFF]), r#""0001abff""#);
        round_trip(
            RegionKey([0x11; 16]),
            r#""11111111111111111111111111111111""#,
        );
        round_trip(PathHash::new(&[1, 2]).unwrap(), r#""0102""#);
        round_trip(PayloadType::TxtMsg, r#""TxtMsg""#);
        round_trip(PathLen::parse(0x42).unwrap(), "66");
        let path = PathBuf::from(PathRef::parse(0x42, &[1, 2, 3, 4]).unwrap());
        round_trip(path, r#"{"len":66,"hashes":"01020304"}"#);
    }

    #[test]
    fn wrong_values_are_refused() {
        for json in [
            r#""0001ab""#,
            r#""0001abff00""#,
            r#""0001abf""#,
            r#""0001abfg""#,
        ] {
            assert!(serde_json::from_str::<AckCode>(json).is_err(), "{json}");
        }
        assert!(serde_json::from_str::<PathHash>(r#""""#).is_err());
        assert!(serde_json::from_str::<PathLen>("192").is_err());
        assert!(serde_json::from_str::<PathBuf>(r#"{"len":66,"hashes":"010203"}"#).is_err());
    }
}
