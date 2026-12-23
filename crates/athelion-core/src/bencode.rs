//! Strict, zero-copy bencode decoder (BEP 3).
//!
//! The decoder borrows from the input and never allocates for strings. It
//! rejects non-canonical integers, duplicate dictionary keys, trailing data
//! and excessive nesting. Unsorted dictionary keys are accepted, because
//! torrents with that defect exist in the wild and the info-hash is computed
//! over the raw bytes anyway.

use std::collections::BTreeMap;
use std::fmt;

/// Maximum nesting of lists and dictionaries; bounds recursion on hostile input.
const MAX_DEPTH: usize = 64;

/// A decoded value. Byte strings borrow from the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value<'a> {
    /// An integer.
    Int(i64),
    /// A byte string; it need not be text. See [`Value::as_str`].
    Bytes(&'a [u8]),
    /// A list, in the order of the input.
    List(Vec<Value<'a>>),
    /// A dictionary.
    Dict(Dict<'a>),
}

impl<'a> Value<'a> {
    /// The integer, or `None` if the value is of another kind.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(n) => Some(*n),
            _ => None,
        }
    }

    /// The byte string, or `None` if the value is of another kind.
    pub fn as_bytes(&self) -> Option<&'a [u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    /// The byte string as text, or `None` if the value is of another kind or is not valid UTF-8.
    pub fn as_str(&self) -> Option<&'a str> {
        self.as_bytes().and_then(|b| std::str::from_utf8(b).ok())
    }

    /// The items of the list, or `None` if the value is of another kind.
    pub fn as_list(&self) -> Option<&[Value<'a>]> {
        match self {
            Value::List(items) => Some(items),
            _ => None,
        }
    }

    /// The dictionary, or `None` if the value is of another kind.
    pub fn as_dict(&self) -> Option<&Dict<'a>> {
        match self {
            Value::Dict(d) => Some(d),
            _ => None,
        }
    }
}

/// A decoded dictionary, with the span of the input it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dict<'a> {
    entries: BTreeMap<&'a [u8], Value<'a>>,
    raw: &'a [u8],
}

impl<'a> Dict<'a> {
    /// How many entries the dictionary has.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the dictionary has no entry.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The value of the entry with this key, if there is one.
    pub fn get(&self, key: &str) -> Option<&Value<'a>> {
        self.entries.get(key.as_bytes())
    }

    /// The entries in the order of their keys, which is the order a
    /// well-formed dictionary is written in.
    pub fn iter(&self) -> impl Iterator<Item = (&'a [u8], &Value<'a>)> {
        self.entries.iter().map(|(key, value)| (*key, value))
    }

    /// As `get`, for a key that is not text, such as an info-hash.
    pub fn get_bytes(&self, key: &[u8]) -> Option<&Value<'a>> {
        self.entries.get(key)
    }

    /// The exact encoded bytes of this dictionary, as they appeared in the
    /// input. The info-hash is the SHA-1 of this span for the `info` dict.
    pub fn raw(&self) -> &'a [u8] {
        self.raw
    }
}

/// What was wrong with the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The input ended inside a value.
    UnexpectedEof,
    /// A byte that cannot stand where it was found.
    UnexpectedByte(u8),
    /// An integer that is not canonical (leading zeros, `-0`, no digits) or does not fit in an `i64`.
    InvalidInteger,
    /// A string length that is not canonical or does not fit.
    InvalidLength,
    /// A dictionary has the same key twice.
    DuplicateKey,
    /// Lists and dictionaries are nested deeper than the decoder allows (64 levels).
    TooDeep,
    /// Bytes follow the value; reported by [`decode`] only.
    TrailingData,
}

/// A decoding error and where it was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error {
    /// What was wrong.
    pub kind: ErrorKind,
    /// Byte offset in the input at which the problem was detected.
    pub offset: usize,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            ErrorKind::UnexpectedEof => write!(f, "unexpected end of input"),
            ErrorKind::UnexpectedByte(b) => write!(f, "unexpected byte 0x{b:02x}"),
            ErrorKind::InvalidInteger => write!(f, "invalid integer"),
            ErrorKind::InvalidLength => write!(f, "invalid string length"),
            ErrorKind::DuplicateKey => write!(f, "duplicate dictionary key"),
            ErrorKind::TooDeep => write!(f, "nesting deeper than {MAX_DEPTH} levels"),
            ErrorKind::TrailingData => write!(f, "trailing data after value"),
        }?;
        write!(f, " at offset {}", self.offset)
    }
}

impl std::error::Error for Error {}

/// Decodes exactly one bencoded value spanning the whole input.
pub fn decode(input: &[u8]) -> Result<Value<'_>, Error> {
    let mut parser = Parser { input, pos: 0 };
    let value = parser.value(0)?;
    if parser.pos != input.len() {
        return Err(parser.err(ErrorKind::TrailingData));
    }
    Ok(value)
}

/// Decodes one bencoded value at the start of the input and returns it with
/// the bytes that follow it. Extension messages carry raw data after a
/// dictionary this way.
pub fn decode_prefix(input: &[u8]) -> Result<(Value<'_>, &[u8]), Error> {
    let mut parser = Parser { input, pos: 0 };
    let value = parser.value(0)?;
    Ok((value, &input[parser.pos..]))
}

/// A value to encode. Dictionary keys are written in sorted order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// An integer.
    Int(i64),
    /// A byte string.
    Bytes(Vec<u8>),
    /// A list.
    List(Vec<Item>),
    /// A dictionary; the map keeps the keys in the sorted order they are written in.
    Dict(BTreeMap<Vec<u8>, Item>),
}

impl Item {
    /// A byte string item holding a copy of `bytes`.
    pub fn bytes(bytes: impl AsRef<[u8]>) -> Self {
        Item::Bytes(bytes.as_ref().to_vec())
    }

    /// A dictionary item of the given entries. Of entries with the same key, the last one is kept.
    pub fn dict<K: AsRef<[u8]>>(entries: impl IntoIterator<Item = (K, Item)>) -> Self {
        Item::Dict(entries.into_iter().map(|(k, v)| (k.as_ref().to_vec(), v)).collect())
    }

    /// The encoded value.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    /// Appends the encoded value to `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        let string = |out: &mut Vec<u8>, bytes: &[u8]| {
            out.extend_from_slice(bytes.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(bytes);
        };
        match self {
            Item::Int(n) => out.extend_from_slice(format!("i{n}e").as_bytes()),
            Item::Bytes(bytes) => string(out, bytes),
            Item::List(items) => {
                out.push(b'l');
                items.iter().for_each(|item| item.encode_into(out));
                out.push(b'e');
            }
            Item::Dict(entries) => {
                out.push(b'd');
                for (key, value) in entries {
                    string(out, key);
                    value.encode_into(out);
                }
                out.push(b'e');
            }
        }
    }
}

struct Parser<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn err(&self, kind: ErrorKind) -> Error {
        Error { kind, offset: self.pos }
    }

    fn peek(&self) -> Result<u8, Error> {
        self.input.get(self.pos).copied().ok_or(self.err(ErrorKind::UnexpectedEof))
    }

    fn value(&mut self, depth: usize) -> Result<Value<'a>, Error> {
        if depth > MAX_DEPTH {
            return Err(self.err(ErrorKind::TooDeep));
        }
        match self.peek()? {
            b'i' => {
                self.pos += 1;
                Ok(Value::Int(self.integer(b'e')?))
            }
            b'0'..=b'9' => Ok(Value::Bytes(self.bytes()?)),
            b'l' => {
                self.pos += 1;
                let mut items = Vec::new();
                while self.peek()? != b'e' {
                    items.push(self.value(depth + 1)?);
                }
                self.pos += 1;
                Ok(Value::List(items))
            }
            b'd' => {
                let start = self.pos;
                self.pos += 1;
                let mut entries = BTreeMap::new();
                loop {
                    let key_at = self.pos;
                    match self.peek()? {
                        b'e' => break,
                        b'0'..=b'9' => {}
                        other => return Err(self.err(ErrorKind::UnexpectedByte(other))),
                    }
                    let key = self.bytes()?;
                    let value = self.value(depth + 1)?;
                    if entries.insert(key, value).is_some() {
                        return Err(Error { kind: ErrorKind::DuplicateKey, offset: key_at });
                    }
                }
                self.pos += 1;
                Ok(Value::Dict(Dict { entries, raw: &self.input[start..self.pos] }))
            }
            other => Err(self.err(ErrorKind::UnexpectedByte(other))),
        }
    }

    /// Parses a canonical decimal integer terminated by `end` and consumes
    /// the terminator. Leading zeros, `-0` and an empty body are rejected.
    fn integer(&mut self, end: u8) -> Result<i64, Error> {
        let rest = &self.input[self.pos..];
        let len = rest.iter().position(|&b| b == end).ok_or(Error { kind: ErrorKind::UnexpectedEof, offset: self.input.len() })?;
        let digits = &rest[..len];
        let body = digits.strip_prefix(b"-").unwrap_or(digits);
        let canonical = !body.is_empty() && body.iter().all(u8::is_ascii_digit) && (body.len() == 1 || body[0] != b'0') && digits != b"-0";
        let parsed = canonical.then(|| std::str::from_utf8(digits).ok()?.parse::<i64>().ok()).flatten().ok_or(self.err(ErrorKind::InvalidInteger))?;
        self.pos += len + 1;
        Ok(parsed)
    }

    fn bytes(&mut self) -> Result<&'a [u8], Error> {
        let at = self.pos;
        let invalid = Error { kind: ErrorKind::InvalidLength, offset: at };
        let len = self.integer(b':').map_err(|e| match e.kind {
            ErrorKind::InvalidInteger => invalid,
            _ => e,
        })?;
        let len = usize::try_from(len).map_err(|_| invalid)?;
        let end = self.pos.checked_add(len).ok_or(invalid)?;
        let slice = self.input.get(self.pos..end).ok_or(Error { kind: ErrorKind::UnexpectedEof, offset: self.input.len() })?;
        self.pos = end;
        Ok(slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(input: &[u8]) -> ErrorKind {
        decode(input).unwrap_err().kind
    }

    #[test]
    fn decodes_scalars() {
        assert_eq!(decode(b"i42e").unwrap(), Value::Int(42));
        assert_eq!(decode(b"i-7e").unwrap(), Value::Int(-7));
        assert_eq!(decode(b"i0e").unwrap(), Value::Int(0));
        assert_eq!(decode(b"4:spam").unwrap(), Value::Bytes(b"spam"));
        assert_eq!(decode(b"0:").unwrap(), Value::Bytes(b""));
    }

    #[test]
    fn decodes_nested_structures() {
        let value = decode(b"d4:listl1:ai1ee3:numi5ee").unwrap();
        let dict = value.as_dict().unwrap();
        assert_eq!(dict.get("num").unwrap().as_int(), Some(5));
        let list = dict.get("list").unwrap().as_list().unwrap();
        assert_eq!(list[0].as_str(), Some("a"));
        assert_eq!(list[1].as_int(), Some(1));
    }

    #[test]
    fn dict_exposes_its_raw_span() {
        let input = b"d1:ad1:xi1eee";
        let value = decode(input).unwrap();
        let inner = value.as_dict().unwrap().get("a").unwrap().as_dict().unwrap();
        assert_eq!(inner.raw(), b"d1:xi1ee");
    }

    #[test]
    fn rejects_non_canonical_integers() {
        for input in [&b"ie"[..], b"i-e", b"i-0e", b"i03e", b"i1x2e", b"i+1e"] {
            assert_eq!(kind(input), ErrorKind::InvalidInteger, "{input:?}");
        }
        assert_eq!(kind(b"i99999999999999999999e"), ErrorKind::InvalidInteger);
    }

    #[test]
    fn rejects_malformed_strings() {
        assert_eq!(kind(b"5:spam"), ErrorKind::UnexpectedEof);
        assert_eq!(kind(b"04:spam"), ErrorKind::InvalidLength);
        assert_eq!(kind(b"99999999999999999999:x"), ErrorKind::InvalidLength);
        assert_eq!(kind(b"4spam"), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn rejects_structural_errors() {
        assert_eq!(kind(b""), ErrorKind::UnexpectedEof);
        assert_eq!(kind(b"li1e"), ErrorKind::UnexpectedEof);
        assert_eq!(kind(b"i1ei2e"), ErrorKind::TrailingData);
        assert_eq!(kind(b"d1:ai1e1:ai2ee"), ErrorKind::DuplicateKey);
        assert_eq!(kind(b"di1ei2ee"), ErrorKind::UnexpectedByte(b'i'));
        assert_eq!(kind(b"x"), ErrorKind::UnexpectedByte(b'x'));
    }

    #[test]
    fn bounds_nesting_depth() {
        let mut deep = vec![b'l'; 1000];
        deep.extend(vec![b'e'; 1000]);
        assert_eq!(kind(&deep), ErrorKind::TooDeep);

        let mut ok = vec![b'l'; MAX_DEPTH];
        ok.extend(vec![b'e'; MAX_DEPTH]);
        assert!(decode(&ok).is_ok());
    }
}
