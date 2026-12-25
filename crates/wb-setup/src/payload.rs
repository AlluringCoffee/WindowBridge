//! The embedded payload: a flat list of files, zlib-compressed, with a SHA-256 over the raw bytes.
//!
//! Blob layout (little endian), produced by `tools/package_release.py` (`make_setup_payload`):
//!   "WBSP" | u32 version=1 | 32 bytes SHA-256(raw) | zlib(raw)
//!   raw = u32 count | count x ( u16 name_len | name (UTF-8) | u64 size | data )
//! An empty blob means a development build with no payload.

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

const MAGIC: &[u8; 4] = b"WBSP";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub data: Vec<u8>,
}

/// File names must be flat and plain: no path separators, no `..`, no drive letters.
pub fn safe_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.contains(['/', '\\', ':', '\0'])
        && !name.starts_with('.')
        && !name.ends_with(['.', ' '])
}

// Only the tests and tools/package_release.py (in Python) build payloads.
#[cfg_attr(not(test), allow(dead_code))]
pub fn encode(entries: &[Entry]) -> Vec<u8> {
    let mut raw = Vec::new();
    raw.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for e in entries {
        raw.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        raw.extend_from_slice(e.name.as_bytes());
        raw.extend_from_slice(&(e.data.len() as u64).to_le_bytes());
        raw.extend_from_slice(&e.data);
    }
    let sum = Sha256::digest(&raw);
    let mut z = ZlibEncoder::new(Vec::new(), Compression::best());
    z.write_all(&raw).expect("in-memory write");
    let packed = z.finish().expect("in-memory finish");
    let mut out = Vec::with_capacity(packed.len() + 40);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&sum);
    out.extend_from_slice(&packed);
    out
}

/// `Ok(None)` for an empty blob (development build).
pub fn decode(blob: &[u8]) -> Result<Option<Vec<Entry>>, String> {
    if blob.is_empty() {
        return Ok(None);
    }
    if blob.len() < 40 || &blob[..4] != MAGIC {
        return Err("The installer is damaged (bad payload header).".into());
    }
    if u32::from_le_bytes(blob[4..8].try_into().unwrap()) != 1 {
        return Err("The installer is damaged (unknown payload version).".into());
    }
    let want: [u8; 32] = blob[8..40].try_into().unwrap();
    let mut raw = Vec::new();
    ZlibDecoder::new(&blob[40..])
        .read_to_end(&mut raw)
        .map_err(|_| "The installer is damaged (the files cannot be unpacked).".to_string())?;
    if Sha256::digest(&raw).as_slice() != want {
        return Err("The installer is damaged (checksum mismatch). Download it again.".into());
    }
    let bad = || "The installer is damaged (bad file table).".to_string();
    let mut p = 0usize;
    let take = |p: &mut usize, n: usize| -> Result<&[u8], String> {
        let end = p
            .checked_add(n)
            .filter(|&e| e <= raw.len())
            .ok_or_else(bad)?;
        let s = &raw[*p..end];
        *p = end;
        Ok(s)
    };
    let count = u32::from_le_bytes(take(&mut p, 4)?.try_into().unwrap()) as usize;
    let mut out = Vec::new();
    for _ in 0..count {
        let nl = u16::from_le_bytes(take(&mut p, 2)?.try_into().unwrap()) as usize;
        let name = String::from_utf8(take(&mut p, nl)?.to_vec()).map_err(|_| bad())?;
        if !safe_entry_name(&name) {
            return Err(format!(
                "The installer is damaged (unsafe file name {name:?})."
            ));
        }
        let size = u64::from_le_bytes(take(&mut p, 8)?.try_into().unwrap());
        let size = usize::try_from(size).map_err(|_| bad())?;
        out.push(Entry {
            name,
            data: take(&mut p, size)?.to_vec(),
        });
    }
    if p != raw.len() {
        return Err(bad());
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Entry> {
        vec![
            Entry {
                name: "windowbridge.exe".into(),
                data: vec![7; 5000],
            },
            Entry {
                name: "LICENSE.txt".into(),
                data: b"licence".to_vec(),
            },
            Entry {
                name: "empty.txt".into(),
                data: vec![],
            },
        ]
    }

    #[test]
    fn roundtrip() {
        let blob = encode(&sample());
        assert_eq!(decode(&blob).unwrap().unwrap(), sample());
    }

    #[test]
    fn empty_blob_is_dev_build() {
        assert_eq!(decode(b"").unwrap(), None);
    }

    #[test]
    fn corruption_is_refused() {
        let mut blob = encode(&sample());
        let n = blob.len();
        blob[n - 9] ^= 0xff;
        assert!(decode(&blob).is_err());
        assert!(decode(&blob[..30]).is_err());
        let mut bad_sum = encode(&sample());
        bad_sum[10] ^= 1;
        assert!(decode(&bad_sum).is_err());
    }

    #[test]
    fn unsafe_names_refused() {
        for n in ["..", "a/b", "a\\b", "C:x", "", ".hidden", "x."] {
            assert!(!safe_entry_name(n), "{n}");
        }
        assert!(safe_entry_name("windowbridge-ui.exe"));
        let blob = encode(&[Entry {
            name: "../evil".into(),
            data: vec![1],
        }]);
        assert!(decode(&blob).is_err());
    }
}
