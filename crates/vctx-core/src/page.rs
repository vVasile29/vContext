//! Keyset pagination: the page envelope and its opaque cursors.
//!
//! Cursors encode the *sort position of the last returned row*, never an
//! offset — items hidden by ACLs are filtered in SQL, so pages are dense
//! and stable no matter who is reading. A cursor is a base64url-wrapped
//! JSON key tuple: clients treat it as opaque and follow `next_cursor`
//! until `has_more` is false.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{Error, Id, Result};

/// Where a tree page stopped: `(kind, lower(name), id)` in sort order.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeCursor {
    pub kind: String,
    pub name: String,
    pub id: Id,
}

/// Where a change page stopped: `(created_at, id)`, newest first.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangeCursor {
    pub ts: chrono::DateTime<chrono::Utc>,
    pub id: Id,
}

const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// base64url (no padding) — hand-rolled to avoid a dependency for two
/// tiny functions; the payload is a small JSON tuple either way.
fn b64encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHA[(n >> 18) as usize & 63] as char);
        out.push(ALPHA[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHA[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHA[n as usize & 63] as char);
        }
    }
    out
}

fn b64decode(s: &str) -> Option<Vec<u8>> {
    let inv = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a') as u32 + 26),
            b'0'..=b'9' => Some((c - b'0') as u32 + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    };
    let bits: Vec<u32> = s.bytes().map(inv).collect::<Option<Vec<_>>>()?;
    let mut out = Vec::with_capacity(bits.len() * 3 / 4);
    for chunk in bits.chunks(4) {
        let n = match chunk.len() {
            4 => (chunk[0] << 18) | (chunk[1] << 12) | (chunk[2] << 6) | chunk[3],
            3 => (chunk[0] << 18) | (chunk[1] << 12) | (chunk[2] << 6),
            2 => (chunk[0] << 18) | (chunk[1] << 12),
            _ => return None,
        };
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// Encode a cursor tuple into its opaque wire form.
pub fn encode_cursor<T: Serialize>(c: &T) -> String {
    let json = serde_json::to_vec(c).unwrap_or_else(|_| b"{}".to_vec());
    b64encode(&json)
}

/// Decode a client-supplied cursor. Anything malformed is `Invalid` —
/// callers surface it as a 400, never a 500.
pub fn decode_cursor<T: DeserializeOwned>(s: &str) -> Result<T> {
    let json = b64decode(s).ok_or_else(|| Error::Invalid("invalid cursor".into()))?;
    serde_json::from_slice(&json).map_err(|_| Error::Invalid("invalid cursor".into()))
}

/// One page of a keyset-paginated list. `next_cursor` is present exactly
/// when `has_more` — following it always makes progress.
#[derive(Debug, Clone, Serialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

/// Trim a `limit + 1` fetch into a page, deriving `has_more` from the
/// extra row and `next_cursor` from the last kept one.
pub fn page_from_probe<T>(
    mut rows: Vec<T>,
    limit: usize,
    cursor_of: impl Fn(&T) -> String,
) -> Page<T> {
    let has_more = rows.len() > limit;
    if has_more {
        rows.pop();
    }
    let next_cursor = if has_more {
        rows.last().map(cursor_of)
    } else {
        None
    };
    Page {
        items: rows,
        next_cursor,
        has_more,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_roundtrip() {
        let c = NodeCursor {
            kind: "file".into(),
            name: "Deploy Guide".into(),
            id: crate::new_id(),
        };
        let wire = encode_cursor(&c);
        let back: NodeCursor = decode_cursor(&wire).unwrap();
        assert_eq!(back.kind, c.kind);
        assert_eq!(back.name, c.name);
        assert_eq!(back.id, c.id);
    }

    #[test]
    fn garbage_cursors_are_invalid_not_panic() {
        for bad in ["", "!!!", "###", "eyJ9"] {
            assert!(
                matches!(decode_cursor::<NodeCursor>(bad), Err(Error::Invalid(_))),
                "must reject {bad:?}"
            );
        }
    }

    #[test]
    fn probe_trims_and_flags() {
        let rows: Vec<u32> = (1..=4).collect();
        let p = page_from_probe(rows, 3, |v| v.to_string());
        assert_eq!(p.items, vec![1, 2, 3]);
        assert!(p.has_more);
        assert_eq!(p.next_cursor.as_deref(), Some("3"));

        let rows: Vec<u32> = (1..=3).collect();
        let p = page_from_probe(rows, 3, |v| v.to_string());
        assert!(!p.has_more);
        assert!(p.next_cursor.is_none());
    }
}
