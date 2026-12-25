//! Delta (Lz4Xor) codec tests.

use bytes::Bytes;
use rand::{Rng, SeedableRng, rngs::StdRng};
use wb_codec::*;
use wb_proto::{FrameMut, FrameRef, Tile, TileCodec, tile_grid, tile_rect};

fn make_frame(rng: &mut StdRng, w: u32, h: u32, noisy: bool) -> Vec<u8> {
    let mut d = vec![0u8; w as usize * h as usize * 4];
    if noisy {
        rng.fill(&mut d[..]);
    } else {
        for (i, px) in d.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = (i as u32 % w) as u8;
            *px = [x / 8, 0x20, 0x40, 0xFF];
        }
    }
    d
}

fn all_tiles(w: u32, h: u32) -> Vec<(u16, u16)> {
    let (c, r) = tile_grid(w, h);
    (0..r)
        .flat_map(|y| (0..c).map(move |x| (x as u16, y as u16)))
        .collect()
}

/// The fixture's static pattern: red = x*255/1280, green = y*255/720, blue 128 (BGRA order).
fn gradient(w: u32, h: u32) -> Vec<u8> {
    let mut d = vec![0u8; w as usize * h as usize * 4];
    for (i, px) in d.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i as u32 % w, i as u32 / w);
        *px = [128, (y * 255 / 720) as u8, (x * 255 / 1280) as u8, 0xFF];
    }
    d
}

/// Toggle a 2x20 caret at (x, y): invert those pixels' colour channels.
fn toggle_caret(d: &mut [u8], w: u32, x: u32, y: u32) {
    for yy in y..y + 20 {
        for xx in x..x + 2 {
            let o = (yy as usize * w as usize + xx as usize) * 4;
            for b in &mut d[o..o + 3] {
                *b = !*b;
            }
        }
    }
}

fn decode_all(m: &mut FrameMut, tiles: &[Tile]) {
    for t in tiles {
        decode_tile_into(m, t).unwrap();
    }
}

#[test]
fn delta_single_round_trip_odd_sizes() {
    let mut rng = StdRng::seed_from_u64(10);
    for &(w, h) in &[(1, 1), (63, 65), (130, 70), (1283, 719), (1280, 720)] {
        let prev_src = make_frame(&mut rng, w, h, false);
        let mut new_src = prev_src.clone();
        for _ in 0..50 {
            let i = rng.random_range(0..new_src.len());
            new_src[i] = rng.random();
        }
        let n = new_src.len();
        new_src[n - 1] ^= 0x5A; // last pixel: edge tile
        let prev = FrameRef::new(w, h, &prev_src).unwrap();
        let new = FrameRef::new(w, h, &new_src).unwrap();
        let mut mirror = vec![0u8; prev_src.len()];
        let mut m = FrameMut::new(w, h, &mut mirror).unwrap();
        decode_all(&mut m, &encode_tiles(&prev, all_tiles(w, h).into_iter()));
        decode_all(
            &mut m,
            &encode_tiles_delta(&new, &prev, all_tiles(w, h).into_iter()),
        );
        assert_eq!(mirror, new_src, "{w}x{h}");
    }
}

#[test]
fn delta_chain_of_random_edits() {
    let mut rng = StdRng::seed_from_u64(11);
    let (w, h) = (1283u32, 719u32);
    let mut source = gradient(w, h);
    let mut sent = vec![0u8; source.len()];
    let mut viewer = vec![0u8; source.len()];
    for step in 0..40 {
        match step % 3 {
            0 => {
                let x = rng.random_range(0..w - 2);
                let y = rng.random_range(0..h - 20);
                toggle_caret(&mut source, w, x, y);
            }
            1 => {
                let (tx, ty) = (rng.random_range(0..21u32), rng.random_range(0..12u32));
                let r = tile_rect(w, h, tx, ty);
                for yy in r.y..r.y + r.h {
                    let o = (yy as usize * w as usize + r.x as usize) * 4;
                    rng.fill(&mut source[o..o + r.w as usize * 4]);
                }
            }
            _ => {
                for _ in 0..30 {
                    let i = rng.random_range(0..source.len());
                    source[i] = rng.random();
                }
            }
        }
        let tiles = {
            let new = FrameRef::new(w, h, &source).unwrap();
            let prev = FrameRef::new(w, h, &sent).unwrap();
            encode_tiles_delta(&new, &prev, all_tiles(w, h).into_iter())
        };
        // Origin updates its `sent` mirror; the viewer decodes the same tiles.
        decode_all(&mut FrameMut::new(w, h, &mut sent).unwrap(), &tiles);
        decode_all(&mut FrameMut::new(w, h, &mut viewer).unwrap(), &tiles);
        assert_eq!(sent, source, "origin mirror, step {step}");
        assert_eq!(viewer, source, "viewer mirror, step {step}");
    }
}

#[test]
fn delta_codec_choice() {
    let (w, h) = (1280u32, 720u32);
    let prev_src = gradient(w, h);
    let mut new_src = prev_src.clone();
    toggle_caret(&mut new_src, w, 100, 100); // inside tile (1, 1)
    let prev = FrameRef::new(w, h, &prev_src).unwrap();
    let new = FrameRef::new(w, h, &new_src).unwrap();
    let t = encode_tile_delta(&new, &prev, 1, 1);
    let mut raw = Vec::new();
    for y in 64..128 {
        raw.extend_from_slice(new.row_slice(64, y, 64));
    }
    let lz4_len = lz4_flex::block::compress(&raw).len();
    eprintln!(
        "caret tile bytes: Raw={} Lz4={} Lz4Xor={}",
        raw.len(),
        lz4_len,
        t.data.len()
    );
    assert_eq!(t.codec, TileCodec::Lz4Xor);
    assert!(t.data.len() < 200, "caret delta is {} bytes", t.data.len());

    // Identical tile: Lz4Xor, tiny.
    let same = encode_tile_delta(&prev, &prev, 3, 3);
    assert_eq!(same.codec, TileCodec::Lz4Xor);
    assert!(
        same.data.len() < 100,
        "identical tile is {} bytes",
        same.data.len()
    );

    // Full noise: Raw.
    let mut rng = StdRng::seed_from_u64(12);
    let a = make_frame(&mut rng, 64, 64, true);
    let b = make_frame(&mut rng, 64, 64, true);
    let t = encode_tile_delta(
        &FrameRef::new(64, 64, &a).unwrap(),
        &FrameRef::new(64, 64, &b).unwrap(),
        0,
        0,
    );
    assert_eq!(t.codec, TileCodec::Raw);
    assert_eq!(t.data.len(), 64 * 64 * 4);
}

#[test]
fn delta_corrupt_is_error_and_mirror_unchanged() {
    let mut rng = StdRng::seed_from_u64(13);
    let mut buf = make_frame(&mut rng, 64, 64, true);
    let orig = buf.clone();
    let mut m = FrameMut::new(64, 64, &mut buf).unwrap();
    let xor = |data: Vec<u8>| Tile {
        tx: 0,
        ty: 0,
        codec: TileCodec::Lz4Xor,
        data: Bytes::from(data),
    };
    // Valid LZ4 of the wrong decompressed size.
    assert!(decode_tile_into(&mut m, &xor(lz4_flex::block::compress(&[0u8; 100]))).is_err());
    // Truncated valid data.
    let good = lz4_flex::block::compress(&vec![0u8; 64 * 64 * 4]);
    assert!(decode_tile_into(&mut m, &xor(good[..good.len() - 1].to_vec())).is_err());
    assert!(decode_tile_into(&mut m, &xor(vec![0xFF, 0xFF, 0xFF, 0x01])).is_err());
    let t = Tile {
        tx: 5,
        ty: 0,
        codec: TileCodec::Lz4Xor,
        data: Bytes::new(),
    };
    assert!(matches!(
        decode_tile_into(&mut m, &t),
        Err(CodecError::OutOfRange { .. })
    ));
    assert_eq!(m.data, &orig[..], "mirror untouched on error");
    // Junk never panics; the mirror is unchanged whenever decoding fails.
    for _ in 0..1000 {
        let n = rng.random_range(0..200usize);
        let mut junk = vec![0u8; n];
        rng.fill(&mut junk[..]);
        let before = m.data.to_vec();
        if decode_tile_into(&mut m, &xor(junk)).is_err() {
            assert_eq!(m.data, &before[..]);
        }
    }
}

#[test]
fn delta_serial_and_parallel_agree() {
    let (w, h) = (1283u32, 719u32);
    let prev_src = gradient(w, h);
    let mut new_src = prev_src.clone();
    toggle_caret(&mut new_src, w, 300, 300);
    toggle_caret(&mut new_src, w, 900, 500);
    let prev = FrameRef::new(w, h, &prev_src).unwrap();
    let new = FrameRef::new(w, h, &new_src).unwrap();
    let list = all_tiles(w, h);
    assert!(list.len() > PARALLEL_THRESHOLD);
    let par = encode_tiles_delta(&new, &prev, list.iter().copied());
    let ser: Vec<Tile> = list
        .iter()
        .map(|&(x, y)| encode_tile_delta(&new, &prev, x, y))
        .collect();
    assert_eq!(par, ser);
}

#[test]
fn delta_mismatched_prev_falls_back() {
    let mut rng = StdRng::seed_from_u64(14);
    let new_src = make_frame(&mut rng, 130, 70, false);
    let prev_src = make_frame(&mut rng, 64, 64, false);
    let new = FrameRef::new(130, 70, &new_src).unwrap();
    let prev = FrameRef::new(64, 64, &prev_src).unwrap();
    for (tx, ty) in all_tiles(130, 70) {
        let t = encode_tile_delta(&new, &prev, tx, ty);
        assert_ne!(t.codec, TileCodec::Lz4Xor);
        assert_eq!(t, encode_tile(&new, tx, ty));
    }
    let mut mirror = vec![0u8; new_src.len()];
    let mut m = FrameMut::new(130, 70, &mut mirror).unwrap();
    decode_all(
        &mut m,
        &encode_tiles_delta(&new, &prev, all_tiles(130, 70).into_iter()),
    );
    assert_eq!(mirror, new_src);
}
