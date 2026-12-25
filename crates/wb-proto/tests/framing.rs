use rand::{Rng, SeedableRng, rngs::StdRng};
use wb_proto::*;

fn sample(i: u32) -> Control {
    Control::Heartbeat {
        seq: i,
        sent_us: u64::from(i) * 1000,
    }
}

#[test]
fn split_at_every_byte_boundary() {
    let msg = Control::WindowMeta {
        lease_id: 1,
        title: Some("t".repeat(300)),
        view_only_reason: None,
    };
    let bytes = encode(&msg).unwrap();
    for cut in 0..=bytes.len() {
        let mut d = Decoder::<Control>::new();
        d.push(&bytes[..cut]);
        if cut < bytes.len() {
            assert!(d.next().is_none(), "cut {cut}");
        }
        d.push(&bytes[cut..]);
        assert_eq!(d.next().unwrap().unwrap(), Decoded::Msg(msg.clone()));
        assert!(d.next().is_none());
    }
}

#[test]
fn byte_at_a_time() {
    let msgs: Vec<_> = (0..5).map(sample).collect();
    let mut d = Decoder::<Control>::new();
    let mut got = Vec::new();
    for m in &msgs {
        for b in encode(m).unwrap().iter() {
            d.push(&[*b]);
            while let Some(r) = d.next() {
                got.push(r.unwrap());
            }
        }
    }
    assert_eq!(got, msgs.into_iter().map(Decoded::Msg).collect::<Vec<_>>());
}

#[test]
fn two_messages_in_one_push() {
    let mut buf = encode(&sample(1)).unwrap().to_vec();
    buf.extend_from_slice(&encode(&sample(2)).unwrap());
    let mut d = Decoder::<Control>::new();
    d.push(&buf);
    assert_eq!(d.next().unwrap().unwrap(), Decoded::Msg(sample(1)));
    assert_eq!(d.next().unwrap().unwrap(), Decoded::Msg(sample(2)));
    assert!(d.next().is_none());
    assert_eq!(d.buffered(), 0);
}

#[test]
fn unknown_variant_is_skipped() {
    // varint(200) discriminant = [0xC8, 0x01], then arbitrary payload.
    let body = [0xC8u8, 0x01, 1, 2, 3];
    let mut buf = (body.len() as u32).to_le_bytes().to_vec();
    buf.extend_from_slice(&body);
    buf.extend_from_slice(&encode(&sample(9)).unwrap());
    let mut d = Decoder::<Control>::new();
    d.push(&buf);
    assert_eq!(
        d.next().unwrap().unwrap(),
        Decoded::Skipped { len: body.len() }
    );
    assert_eq!(d.next().unwrap().unwrap(), Decoded::Msg(sample(9)));
}

#[test]
fn oversize_length_is_fatal() {
    let mut d = Decoder::<Control>::new();
    d.push(&((MAX_MSG as u32) + 1).to_le_bytes());
    assert!(matches!(d.next(), Some(Err(FrameError::TooLarge { .. }))));
    assert!(matches!(d.next(), Some(Err(FrameError::TooLarge { .. }))));
    // exactly MAX_MSG is allowed (just incomplete)
    let mut d = Decoder::<Control>::new();
    d.push(&(MAX_MSG as u32).to_le_bytes());
    assert!(d.next().is_none());
}

#[test]
fn encode_rejects_oversize() {
    let big = Frame::Video {
        frame_seq: 0,
        capture_us: 0,
        codec: VideoCodec::H264,
        keyframe: false,
        data: bytes::Bytes::from(vec![0u8; MAX_MSG + 1]),
    };
    assert!(matches!(encode(&big), Err(FrameError::TooLarge { .. })));
}

#[test]
fn random_bytes_never_panic() {
    let mut rng = StdRng::seed_from_u64(0xB1D6E);
    for _ in 0..10_000 {
        let len = rng.random_range(0..512usize);
        let mut data = vec![0u8; len];
        rng.fill(&mut data[..]);
        // Half the inputs get a plausible length prefix so the body decoder is exercised.
        if len >= 4 && rng.random_bool(0.5) {
            let l = (len as u32 - 4).to_le_bytes();
            data[..4].copy_from_slice(&l);
        }
        let mut c = Decoder::<Control>::new();
        let mut f = Decoder::<Frame>::new();
        c.push(&data);
        f.push(&data);
        for _ in 0..8 {
            match c.next() {
                Some(Ok(_)) => {}
                _ => break,
            }
        }
        for _ in 0..8 {
            match f.next() {
                Some(Ok(_)) => {}
                _ => break,
            }
        }
    }
}
