//! Encrypted QUIC audio datagram framing (v1.5.0).
//!
//! Audio datagrams share the authenticated mTLS 1.3 QUIC connection with control datagrams.
//! Control datagrams begin with a 4-byte little-endian `u32` length `<= MAX_MSG` (16 MiB), so
//! byte 3 is always `<= 0x01`. Audio datagrams begin with [`MAGIC`] (`[0x57, 0x42, 0x41, 0xFF]`),
//! whose byte 3 is `0xFF`, guaranteeing zero ambiguity with [`crate::Decoder`].

/// 4-byte magic prefix `"WBA\xFF"` distinguishing audio datagrams from framed `Control` datagrams.
pub const MAGIC: [u8; 4] = [0x57, 0x42, 0x41, 0xFF];
/// Fixed audio datagram header size in bytes: `magic(4) + channel(1) + flags(1) + seq(2) + frames(2)`.
pub const HEADER_LEN: usize = 10;
/// Fixed audio stream sample rate (48 kHz).
pub const SAMPLE_RATE: u32 = 48_000;
/// Fixed audio channel count (stereo).
pub const CHANNELS: u16 = 2;
/// Bytes per stereo `s16le` frame (`2 channels * 2 bytes`).
pub const BYTES_PER_FRAME: usize = 4;
/// Channel 0: Linux desktop audio -> Windows speaker/GoXLR.
pub const CH_DESKTOP: u8 = 0;
/// Channel 1: Windows GoXLR microphone -> Linux virtual mic.
pub const CH_MIC: u8 = 1;
/// Flag bit 0: silence / keepalive frame.
pub const FLAG_SILENCE: u8 = 1 << 0;

/// Decoded zero-copy view of one encrypted QUIC audio datagram.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioPacket<'a> {
    pub channel: u8,
    pub flags: u8,
    pub seq: u16,
    pub frames: u16,
    pub pcm: &'a [u8],
}

/// Encode an `s16le` 48 kHz stereo PCM chunk into `out` (reusing its allocation).
/// Returns `false` if `pcm.len()` is not a positive multiple of [`BYTES_PER_FRAME`] or exceeds `u16::MAX` frames.
pub fn encode_datagram_into(
    out: &mut Vec<u8>,
    channel: u8,
    flags: u8,
    seq: u16,
    pcm: &[u8],
) -> bool {
    if channel > CH_MIC || pcm.is_empty() || !pcm.len().is_multiple_of(BYTES_PER_FRAME) {
        return false;
    }
    let frames = pcm.len() / BYTES_PER_FRAME;
    let Ok(frames_u16) = u16::try_from(frames) else {
        return false;
    };
    out.clear();
    out.reserve(HEADER_LEN + pcm.len());
    out.extend_from_slice(&MAGIC);
    out.push(channel);
    out.push(flags);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&frames_u16.to_le_bytes());
    out.extend_from_slice(pcm);
    true
}

/// Decode one audio datagram without allocating. Returns `None` if the buffer is not an audio datagram
/// or fails length/channel validation.
pub fn decode_datagram(buf: &[u8]) -> Option<AudioPacket<'_>> {
    if buf.len() < HEADER_LEN || buf[..4] != MAGIC {
        return None;
    }
    let channel = buf[4];
    if channel > CH_MIC {
        return None;
    }
    let flags = buf[5];
    let seq = u16::from_le_bytes([buf[6], buf[7]]);
    let frames = u16::from_le_bytes([buf[8], buf[9]]);
    let pcm = &buf[HEADER_LEN..];
    if frames == 0 || pcm.len() != usize::from(frames) * BYTES_PER_FRAME {
        return None;
    }
    Some(AudioPacket {
        channel,
        flags,
        seq,
        frames,
        pcm,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Control, Decoder};

    #[test]
    fn roundtrip_and_no_control_collision() {
        let pcm = vec![0x12u8; 240 * BYTES_PER_FRAME];
        let mut buf = Vec::new();
        assert!(encode_datagram_into(&mut buf, CH_DESKTOP, 0, 42, &pcm));
        assert_eq!(buf.len(), HEADER_LEN + 960);

        let pkt = decode_datagram(&buf).expect("valid audio packet");
        assert_eq!(pkt.channel, CH_DESKTOP);
        assert_eq!(pkt.flags, 0);
        assert_eq!(pkt.seq, 42);
        assert_eq!(pkt.frames, 240);
        assert_eq!(pkt.pcm, pcm.as_slice());

        // Must never decode as a Control message.
        let mut dec = Decoder::<Control>::new();
        dec.push(&buf);
        assert!(matches!(dec.next(), Some(Err(_))));
    }

    #[test]
    fn rejects_invalid_packets() {
        assert_eq!(decode_datagram(&[]), None);
        assert_eq!(
            decode_datagram(&[0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 2, 3, 4]),
            None
        );
        let mut buf = Vec::new();
        assert!(encode_datagram_into(
            &mut buf,
            CH_MIC,
            FLAG_SILENCE,
            7,
            &[0u8; 8]
        ));
        // Truncated payload
        assert_eq!(decode_datagram(&buf[..buf.len() - 1]), None);
        // Invalid channel
        buf[4] = 9;
        assert_eq!(decode_datagram(&buf), None);
        // Reject unaligned PCM on encode
        assert!(!encode_datagram_into(&mut buf, CH_DESKTOP, 0, 1, &[0u8; 3]));
    }
}
