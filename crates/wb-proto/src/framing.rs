//! `u32 LE length || postcard body` framing with an incremental, panic-free decoder.

use bytes::Bytes;
use serde::{Serialize, de::DeserializeOwned};
use std::marker::PhantomData;

/// Largest accepted message body (16 MiB).
pub const MAX_MSG: usize = 16 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// Length prefix over [`MAX_MSG`]; fatal, the stream cannot be resynchronised.
    #[error("message length {len} exceeds maximum {MAX_MSG}")]
    TooLarge { len: u64 },
    #[error("encode failed: {0}")]
    Encode(postcard::Error),
}

pub type Result<T> = std::result::Result<T, FrameError>;

/// Encode `msg` as `u32 LE length || postcard body`.
pub fn encode<T: Serialize>(msg: &T) -> Result<Bytes> {
    let mut buf = postcard::to_extend(msg, vec![0u8; 4]).map_err(FrameError::Encode)?;
    let body = buf.len() - 4;
    if body > MAX_MSG {
        return Err(FrameError::TooLarge { len: body as u64 });
    }
    buf[..4].copy_from_slice(&(body as u32).to_le_bytes());
    Ok(Bytes::from(buf))
}

/// Result of decoding one frame.
#[derive(Debug, PartialEq)]
pub enum Decoded<T> {
    Msg(T),
    /// Well-framed body that did not decode as `T` (e.g. a newer minor's message); `len` = body bytes.
    Skipped {
        len: usize,
    },
}

/// Incremental decoder: `push` bytes as they arrive, call `next` until it returns `None`.
#[derive(Debug)]
pub struct Decoder<T> {
    buf: Vec<u8>,
    pos: usize,
    failed: Option<u64>,
    _t: PhantomData<fn() -> T>,
}

impl<T> Default for Decoder<T> {
    fn default() -> Self {
        Self {
            buf: Vec::new(),
            pos: 0,
            failed: None,
            _t: PhantomData,
        }
    }
}

impl<T: DeserializeOwned> Decoder<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, data: &[u8]) {
        if self.pos == self.buf.len() && self.pos > 0 {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos > 0 && self.pos >= self.buf.len() / 2 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.extend_from_slice(data);
    }

    /// Bytes buffered but not yet consumed.
    pub fn buffered(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// Next complete message, `None` if more bytes are needed. After a `TooLarge` error every
    /// further call returns the same error (the stream is unrecoverable).
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Result<Decoded<T>>> {
        if let Some(len) = self.failed {
            return Some(Err(FrameError::TooLarge { len }));
        }
        let avail = &self.buf[self.pos..];
        let hdr: [u8; 4] = avail.get(..4)?.try_into().ok()?;
        let len = u32::from_le_bytes(hdr) as usize;
        if len > MAX_MSG {
            self.failed = Some(len as u64);
            return Some(Err(FrameError::TooLarge { len: len as u64 }));
        }
        let body = avail.get(4..4 + len)?;
        let out = match postcard::from_bytes::<T>(body) {
            Ok(m) => Decoded::Msg(m),
            Err(_) => Decoded::Skipped { len },
        };
        self.pos += 4 + len;
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
            if self.buf.capacity() > 64 * 1024 {
                self.buf.shrink_to(16 * 1024);
            }
        }
        Some(Ok(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_shrinks_after_large_message_is_drained() {
        let big = vec![0xABu8; 256 * 1024];
        let framed = crate::encode(&big).unwrap();
        let mut dec = Decoder::<Vec<u8>>::new();
        dec.push(&framed);
        assert!(matches!(dec.next(), Some(Ok(Decoded::Msg(_)))));
        assert_eq!(dec.buffered(), 0);
        assert!(dec.buf.capacity() <= 64 * 1024);
    }
}
