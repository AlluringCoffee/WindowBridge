use bytes::Bytes;
use rand::{Rng, SeedableRng, rngs::StdRng};
use wb_codec::*;
use wb_proto::{FrameMut, FrameRef, Tile, TileCodec, tile_grid};

fn make_frame(rng: &mut StdRng, w: u32, h: u32, noisy: bool) -> Vec<u8> {
    let mut d = vec![0u8; w as usize * h as usize * 4];
    if noisy {
        rng.fill(&mut d[..]);
    } else {
        // Compressible: horizontal gradient with sparse noise.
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

#[test]
fn round_trip_random_sizes() {
    let mut rng = StdRng::seed_from_u64(1);
    for &(w, h) in &[
        (1, 1),
        (63, 65),
        (64, 64),
        (130, 70),
        (1283, 719),
        (1280, 720),
    ] {
        for noisy in [false, true] {
            let src = make_frame(&mut rng, w, h, noisy);
            let fr = FrameRef::new(w, h, &src).unwrap();
            let tiles = encode_tiles(&fr, all_tiles(w, h).into_iter());
            assert_eq!(tiles.len(), all_tiles(w, h).len());
            let mut mirror = vec![0u8; src.len()];
            let mut m = FrameMut::new(w, h, &mut mirror).unwrap();
            for t in &tiles {
                decode_tile_into(&mut m, t).unwrap();
            }
            assert_eq!(mirror, src, "{w}x{h} noisy={noisy}");
        }
    }
}

#[test]
fn codec_choice() {
    let mut rng = StdRng::seed_from_u64(2);
    let flat = vec![7u8; 64 * 64 * 4];
    let t = encode_tile(&FrameRef::new(64, 64, &flat).unwrap(), 0, 0);
    assert_eq!(t.codec, TileCodec::Lz4);
    assert!(t.data.len() < 64 * 64 * 4);
    let noise = make_frame(&mut rng, 64, 64, true);
    let t = encode_tile(&FrameRef::new(64, 64, &noise).unwrap(), 0, 0);
    assert_eq!(t.codec, TileCodec::Raw);
    assert_eq!(t.data.len(), 64 * 64 * 4);
}

#[test]
fn serial_and_parallel_agree() {
    let mut rng = StdRng::seed_from_u64(3);
    let src = make_frame(&mut rng, 1283, 719, false);
    let fr = FrameRef::new(1283, 719, &src).unwrap();
    let list = all_tiles(1283, 719);
    let par = encode_tiles(&fr, list.iter().copied());
    let ser: Vec<Tile> = list.iter().map(|&(x, y)| encode_tile(&fr, x, y)).collect();
    assert_eq!(par, ser);
}

#[test]
fn edge_tile_has_clipped_size() {
    let src = vec![1u8; 130 * 70 * 4];
    let fr = FrameRef::new(130, 70, &src).unwrap();
    let t = encode_tile(&fr, 2, 1); // 2x6 pixels
    if t.codec == TileCodec::Raw {
        assert_eq!(t.data.len(), 2 * 6 * 4);
    }
}

#[test]
fn corrupt_lz4_is_error() {
    let mut buf = vec![0u8; 64 * 64 * 4];
    let mut m = FrameMut::new(64, 64, &mut buf).unwrap();
    let mut rng = StdRng::seed_from_u64(4);
    for _ in 0..1000 {
        let n = rng.random_range(0..200usize);
        let mut junk = vec![0u8; n];
        rng.fill(&mut junk[..]);
        let t = Tile {
            tx: 0,
            ty: 0,
            codec: TileCodec::Lz4,
            data: Bytes::from(junk),
        };
        // Must never panic; almost always an error. If it happens to decode, sizes were exact.
        let _ = decode_tile_into(&mut m, &t);
    }
    let t = Tile {
        tx: 0,
        ty: 0,
        codec: TileCodec::Lz4,
        data: Bytes::from_static(&[0xFF, 0xFF, 0xFF, 0x01]),
    };
    assert!(decode_tile_into(&mut m, &t).is_err());
    // Valid LZ4 of the wrong decompressed size.
    let short = lz4_flex::block::compress(&[0u8; 100]);
    let t = Tile {
        tx: 0,
        ty: 0,
        codec: TileCodec::Lz4,
        data: Bytes::from(short),
    };
    assert!(decode_tile_into(&mut m, &t).is_err());
}

#[test]
fn truncated_valid_lz4_is_error() {
    let flat = vec![9u8; 64 * 64 * 4];
    let t = encode_tile(&FrameRef::new(64, 64, &flat).unwrap(), 0, 0);
    assert_eq!(t.codec, TileCodec::Lz4);
    let bad = Tile {
        data: t.data.slice(..t.data.len() - 1),
        ..t
    };
    let mut buf = vec![0u8; 64 * 64 * 4];
    let mut m = FrameMut::new(64, 64, &mut buf).unwrap();
    assert!(decode_tile_into(&mut m, &bad).is_err());
    assert!(buf.iter().all(|&b| b == 0), "mirror untouched on error");
}

#[test]
fn out_of_range_and_bad_length() {
    let mut buf = vec![0u8; 130 * 70 * 4];
    let mut m = FrameMut::new(130, 70, &mut buf).unwrap();
    for (tx, ty) in [(3u16, 0u16), (0, 2), (u16::MAX, u16::MAX)] {
        let t = Tile {
            tx,
            ty,
            codec: TileCodec::Raw,
            data: Bytes::from(vec![0u8; 64 * 64 * 4]),
        };
        assert!(matches!(
            decode_tile_into(&mut m, &t),
            Err(CodecError::OutOfRange { .. })
        ));
    }
    let t = Tile {
        tx: 2,
        ty: 1,
        codec: TileCodec::Raw,
        data: Bytes::from(vec![0u8; 64 * 64 * 4]),
    };
    assert!(matches!(
        decode_tile_into(&mut m, &t),
        Err(CodecError::BadLength { .. })
    ));
    let t = Tile {
        tx: 0,
        ty: 0,
        codec: TileCodec::Raw,
        data: Bytes::new(),
    };
    assert!(decode_tile_into(&mut m, &t).is_err());
}
