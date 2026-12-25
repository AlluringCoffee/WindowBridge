//! LZ4 tile codec over BGRA8 tight frames. Decoding is bounds-checked: corrupt input is an
//! error, never a panic.

#[cfg(all(target_os = "linux", feature = "ffmpeg"))]
pub mod ffmpeg;
#[cfg(all(target_os = "linux", feature = "ffmpeg"))]
pub mod ffmpeg_ffi;
pub mod video;

use bytes::Bytes;
use rayon::prelude::*;
use wb_proto::{BPP, FrameMut, FrameRef, Tile, TileCodec, tile_grid, tile_rect};

/// An Lz4Xor tile at most `raw / XOR_GOOD_ENOUGH` bytes is accepted without trying plain LZ4.
pub const XOR_GOOD_ENOUGH: usize = 16;

/// Above this many tiles `encode_tiles` fans out over rayon.
pub const PARALLEL_THRESHOLD: usize = 16;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CodecError {
    #[error("tile ({tx},{ty}) outside the {width}x{height} frame")]
    OutOfRange {
        tx: u16,
        ty: u16,
        width: u32,
        height: u32,
    },
    #[error("tile data is {got} bytes, expected {expected}")]
    BadLength { got: usize, expected: usize },
    #[error("corrupt LZ4 tile data")]
    Corrupt,
    #[error("mirror buffer does not match its dimensions")]
    BadMirror,
}

pub type Result<T> = std::result::Result<T, CodecError>;

/// Encode tile (`tx`, `ty`): LZ4 if it shrinks, else Raw. A tile outside the frame yields an
/// empty Raw tile (the decoder rejects it).
pub fn encode_tile(frame: &FrameRef, tx: u16, ty: u16) -> Tile {
    let r = tile_rect(frame.width, frame.height, u32::from(tx), u32::from(ty));
    let mut raw = Vec::with_capacity(r.w as usize * r.h as usize * BPP);
    for y in r.y..r.y + r.h {
        raw.extend_from_slice(frame.row_slice(r.x, y, r.w));
    }
    if !raw.is_empty() {
        let packed = lz4_flex::block::compress(&raw);
        if packed.len() < raw.len() {
            return Tile {
                tx,
                ty,
                codec: TileCodec::Lz4,
                data: Bytes::from(packed),
            };
        }
    }
    Tile {
        tx,
        ty,
        codec: TileCodec::Raw,
        data: Bytes::from(raw),
    }
}

/// Encode many tiles, in iteration order; parallel when there are more than 16.
pub fn encode_tiles(frame: &FrameRef, tiles: impl Iterator<Item = (u16, u16)>) -> Vec<Tile> {
    let list: Vec<(u16, u16)> = tiles.collect();
    if list.len() > PARALLEL_THRESHOLD {
        list.par_iter()
            .map(|&(tx, ty)| encode_tile(frame, tx, ty))
            .collect()
    } else {
        list.iter()
            .map(|&(tx, ty)| encode_tile(frame, tx, ty))
            .collect()
    }
}

/// Encode tile (`tx`, `ty`) relative to `prev`, the receiver's mirror (pixels as last sent).
/// Picks the strictly smallest of Lz4Xor, Lz4 and Raw (ties: Raw, then Lz4), except that an
/// Lz4Xor result of at most 1/[`XOR_GOOD_ENOUGH`] of the raw size is taken without also trying
/// plain LZ4 (halves the encode cost of animated content; the possible saving is that small). If
/// `prev` differs in size from `frame` this is [`encode_tile`].
pub fn encode_tile_delta(frame: &FrameRef, prev: &FrameRef, tx: u16, ty: u16) -> Tile {
    if prev.width != frame.width
        || prev.height != frame.height
        || prev.data.len() != frame.data.len()
    {
        return encode_tile(frame, tx, ty);
    }
    let r = tile_rect(frame.width, frame.height, u32::from(tx), u32::from(ty));
    let size = r.w as usize * r.h as usize * BPP;
    if size == 0 {
        return Tile {
            tx,
            ty,
            codec: TileCodec::Raw,
            data: Bytes::new(),
        };
    }
    let mut raw = Vec::with_capacity(size);
    let mut xor = Vec::with_capacity(size);
    for y in r.y..r.y + r.h {
        let new_row = frame.row_slice(r.x, y, r.w);
        raw.extend_from_slice(new_row);
        xor.extend(
            new_row
                .iter()
                .zip(prev.row_slice(r.x, y, r.w))
                .map(|(a, b)| a ^ b),
        );
    }
    let packed_xor = lz4_flex::block::compress(&xor);
    if xor.iter().all(|&b| b == 0) {
        // Lz4Xor of zeros is certainly the smallest form.
        return Tile {
            tx,
            ty,
            codec: TileCodec::Lz4Xor,
            data: Bytes::from(packed_xor),
        };
    }
    if packed_xor.len() <= raw.len() / XOR_GOOD_ENOUGH {
        return Tile {
            tx,
            ty,
            codec: TileCodec::Lz4Xor,
            data: Bytes::from(packed_xor),
        };
    }
    let packed = lz4_flex::block::compress(&raw);
    let best_plain = packed.len().min(raw.len());
    if packed_xor.len() < best_plain {
        Tile {
            tx,
            ty,
            codec: TileCodec::Lz4Xor,
            data: Bytes::from(packed_xor),
        }
    } else if packed.len() < raw.len() {
        Tile {
            tx,
            ty,
            codec: TileCodec::Lz4,
            data: Bytes::from(packed),
        }
    } else {
        Tile {
            tx,
            ty,
            codec: TileCodec::Raw,
            data: Bytes::from(raw),
        }
    }
}

/// Delta-encode many tiles against `prev`, in iteration order; parallel when there are more than 16.
pub fn encode_tiles_delta(
    frame: &FrameRef,
    prev: &FrameRef,
    tiles: impl Iterator<Item = (u16, u16)>,
) -> Vec<Tile> {
    let list: Vec<(u16, u16)> = tiles.collect();
    if list.len() > PARALLEL_THRESHOLD {
        list.par_iter()
            .with_min_len(4)
            .map(|&(tx, ty)| encode_tile_delta(frame, prev, tx, ty))
            .collect()
    } else {
        list.iter()
            .map(|&(tx, ty)| encode_tile_delta(frame, prev, tx, ty))
            .collect()
    }
}

/// Decode `tile` into `mirror`. Errors on out-of-range coordinates, wrong sizes or corrupt data;
/// the mirror is only modified on success.
pub fn decode_tile_into(mirror: &mut FrameMut, tile: &Tile) -> Result<()> {
    let (w, h) = (mirror.width, mirror.height);
    if mirror.data.len() != w as usize * h as usize * BPP {
        return Err(CodecError::BadMirror);
    }
    let (cols, rows) = tile_grid(w, h);
    let (tx, ty) = (u32::from(tile.tx), u32::from(tile.ty));
    if tx >= cols || ty >= rows {
        return Err(CodecError::OutOfRange {
            tx: tile.tx,
            ty: tile.ty,
            width: w,
            height: h,
        });
    }
    let r = tile_rect(w, h, tx, ty);
    let expected = r.w as usize * r.h as usize * BPP;
    let scratch;
    let pixels: &[u8] = match tile.codec {
        TileCodec::Raw => {
            if tile.data.len() != expected {
                return Err(CodecError::BadLength {
                    got: tile.data.len(),
                    expected,
                });
            }
            &tile.data
        }
        TileCodec::Lz4 => {
            let mut out = vec![0u8; expected];
            let n = lz4_flex::block::decompress_into(&tile.data, &mut out)
                .map_err(|_| CodecError::Corrupt)?;
            if n != expected {
                return Err(CodecError::BadLength { got: n, expected });
            }
            scratch = out;
            &scratch
        }
        TileCodec::Lz4Xor => {
            let mut out = vec![0u8; expected];
            let n = lz4_flex::block::decompress_into(&tile.data, &mut out)
                .map_err(|_| CodecError::Corrupt)?;
            if n != expected {
                return Err(CodecError::BadLength { got: n, expected });
            }
            // XOR against the current mirror tile in the scratch buffer; the mirror is untouched.
            let row_bytes = r.w as usize * BPP;
            let stride = w as usize * BPP;
            for (i, dst) in out.chunks_exact_mut(row_bytes).enumerate() {
                let start = (r.y as usize + i) * stride + r.x as usize * BPP;
                let cur = mirror
                    .data
                    .get(start..start + row_bytes)
                    .ok_or(CodecError::BadMirror)?;
                dst.iter_mut().zip(cur).for_each(|(d, m)| *d ^= m);
            }
            scratch = out;
            &scratch
        }
    };
    let row_bytes = r.w as usize * BPP;
    for (i, src) in pixels.chunks_exact(row_bytes).enumerate() {
        mirror
            .row_slice_mut(r.x, r.y + i as u32, r.w)
            .copy_from_slice(src);
    }
    Ok(())
}
