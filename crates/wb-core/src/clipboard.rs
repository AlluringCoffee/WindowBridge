//! Shared clipboard (text only): the pure decisions. No OS calls, no I/O, nothing is logged.
//!
//! [`ClipSync`] keeps the last text applied from the peer and the last text sent (each with the
//! time), so a local clipboard change that is just our own write coming back (within
//! [`ECHO_WINDOW_MS`]) is not sent again, and a duplicate notification (within
//! [`REPEAT_WINDOW_MS`]) is sent once. Older identical texts are new copies.

/// Longest text (UTF-8 bytes) that is sent. Longer text is skipped, never truncated.
pub const MAX_BYTES: usize = 1024 * 1024;
/// Longest lossless PNG image (bytes) that is sent. Longer images are skipped, never truncated.
pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Standard 8-byte PNG file signature.
pub const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Returns `true` when `bytes` begins with the 8-byte PNG signature.
pub fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(&PNG_SIG)
}

fn digest(bytes: &[u8]) -> (u64, usize) {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h, bytes.len())
}

/// What to do with a local clipboard change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Local {
    /// Send it to the peer.
    Send,
    /// Do not send (empty, echo of the peer's text, or a repeat).
    Ignore,
    /// Too big: not sent (count it).
    TooBig,
}

/// A local change equal to the text applied from the peer within this long is its echo.
pub const ECHO_WINDOW_MS: u64 = 600;
/// A local change equal to the text sent within this long is a duplicate notification.
pub const REPEAT_WINDOW_MS: u64 = 150;

/// `now_ms` is any monotonic millisecond clock the caller owns.
#[derive(Debug, Default)]
pub struct ClipSync {
    last_applied: Option<(String, u64)>,
    last_sent: Option<(String, u64)>,
    last_applied_img: Option<((u64, usize), u64)>,
    last_sent_img: Option<((u64, usize), u64)>,
}

fn within(last: &Option<(String, u64)>, text: &str, now_ms: u64, window: u64) -> bool {
    last.as_ref()
        .is_some_and(|(t, at)| t == text && now_ms.saturating_sub(*at) <= window)
}

fn within_img(
    last: &Option<((u64, usize), u64)>,
    sig: (u64, usize),
    now_ms: u64,
    window: u64,
) -> bool {
    last.as_ref()
        .is_some_and(|(d, at)| *d == sig && now_ms.saturating_sub(*at) <= window)
}

impl ClipSync {
    /// The local clipboard now holds `text`.
    pub fn on_local(&mut self, now_ms: u64, text: &str) -> Local {
        if text.is_empty() {
            return Local::Ignore;
        }
        if text.len() > MAX_BYTES {
            return Local::TooBig;
        }
        if within(&self.last_applied, text, now_ms, ECHO_WINDOW_MS)
            || within(&self.last_sent, text, now_ms, REPEAT_WINDOW_MS)
        {
            return Local::Ignore;
        }
        self.last_sent = Some((text.to_owned(), now_ms));
        self.last_applied = None;
        self.last_applied_img = None;
        Local::Send
    }

    /// The peer sent `text`: `true` = write it to the local clipboard. Always applied (the
    /// local clipboard may have changed since an identical text was applied).
    pub fn on_peer(&mut self, now_ms: u64, text: &str) -> bool {
        if text.is_empty() || text.len() > MAX_BYTES {
            return false;
        }
        self.last_applied = Some((text.to_owned(), now_ms));
        // Copying the text we sent earlier again must go out again.
        self.last_sent = None;
        self.last_sent_img = None;
        true
    }

    /// The local clipboard now holds a PNG image.
    pub fn on_local_image(&mut self, now_ms: u64, png: &[u8]) -> Local {
        if !is_png(png) {
            return Local::Ignore;
        }
        if png.len() > MAX_IMAGE_BYTES {
            return Local::TooBig;
        }
        let sig = digest(png);
        if within_img(&self.last_applied_img, sig, now_ms, ECHO_WINDOW_MS)
            || within_img(&self.last_sent_img, sig, now_ms, REPEAT_WINDOW_MS)
        {
            return Local::Ignore;
        }
        self.last_sent_img = Some((sig, now_ms));
        self.last_applied_img = None;
        self.last_applied = None;
        Local::Send
    }

    /// The peer sent a PNG image: `true` = write it to the local clipboard.
    pub fn on_peer_image(&mut self, now_ms: u64, png: &[u8]) -> bool {
        if !is_png(png) || png.len() > MAX_IMAGE_BYTES {
            return false;
        }
        self.last_applied_img = Some((digest(png), now_ms));
        self.last_sent_img = None;
        self.last_sent = None;
        true
    }
}

/// Should a clipboard that carries these markers be left alone (password managers set them)?
/// `excluded`: the `ExcludeClipboardContentFromMonitorProcessing` format is present.
/// `history` / `cloud`: the DWORD of `CanIncludeInClipboardHistory` / `CanUploadToCloudClipboard`
/// when the format is present.
pub fn is_private(excluded: bool, history: Option<u32>, cloud: Option<u32>) -> bool {
    excluded || history == Some(0) || cloud == Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_text_is_sent_once_within_the_repeat_window() {
        let mut s = ClipSync::default();
        assert_eq!(s.on_local(0, "a"), Local::Send);
        assert_eq!(
            s.on_local(100, "a"),
            Local::Ignore,
            "duplicate notification"
        );
        assert_eq!(
            s.on_local(200, "a"),
            Local::Send,
            "human Ctrl+C retry after 200 ms goes out"
        );
        assert_eq!(s.on_local(600, "b"), Local::Send);
        assert_eq!(s.on_local(700, "a"), Local::Send, "a changed text goes out");
        // The peer's clipboard may have changed to an image since: a later copy is a new copy.
        assert_eq!(s.on_local(700 + REPEAT_WINDOW_MS, "a"), Local::Ignore);
        assert_eq!(s.on_local(701 + REPEAT_WINDOW_MS, "a"), Local::Send);
    }

    #[test]
    fn empty_and_oversize_are_not_sent() {
        let mut s = ClipSync::default();
        assert_eq!(s.on_local(0, ""), Local::Ignore);
        let big = "x".repeat(MAX_BYTES + 1);
        assert_eq!(s.on_local(0, &big), Local::TooBig);
        let edge = "x".repeat(MAX_BYTES);
        assert_eq!(s.on_local(0, &edge), Local::Send);
        // Counted in bytes, not characters.
        let multi = "\u{20ac}".repeat(MAX_BYTES / 3 + 1);
        assert_eq!(s.on_local(0, &multi), Local::TooBig);
    }

    #[test]
    fn the_peers_text_coming_back_is_not_echoed_but_a_later_copy_is_sent() {
        let mut s = ClipSync::default();
        assert!(s.on_peer(0, "from peer"));
        assert_eq!(s.on_local(100, "from peer"), Local::Ignore, "echo");
        assert_eq!(s.on_local(200, "mine"), Local::Send);
        assert_eq!(s.on_local(300, "from peer"), Local::Send);
        // Applied, then copied again by the user much later: a genuine copy.
        assert!(s.on_peer(10_000, "x"));
        assert_eq!(s.on_local(10_000 + ECHO_WINDOW_MS, "x"), Local::Ignore);
        assert!(s.on_peer(20_000, "x"));
        assert_eq!(s.on_local(20_000 + ECHO_WINDOW_MS + 1, "x"), Local::Send);
    }

    #[test]
    fn peer_text_is_applied_again_after_the_local_clipboard_changed() {
        let mut s = ClipSync::default();
        assert!(!s.on_peer(0, ""));
        assert!(!s.on_peer(0, &"x".repeat(MAX_BYTES + 1)));
        assert!(s.on_peer(0, "p"));
        assert!(s.on_peer(5_000, "p"), "same text again is applied");
        // After sending A, receiving B, copying A again still sends A.
        assert_eq!(s.on_local(6_000, "A"), Local::Send);
        assert!(s.on_peer(6_100, "B"));
        assert_eq!(s.on_local(6_200, "A"), Local::Send);
    }

    #[test]
    fn privacy_markers() {
        assert!(!is_private(false, None, None));
        assert!(is_private(true, None, None));
        assert!(is_private(false, Some(0), None));
        assert!(is_private(false, None, Some(0)));
        assert!(!is_private(false, Some(1), Some(1)));
    }

    #[test]
    fn image_echo_repeat_and_bounds() {
        let mut s = ClipSync::default();
        let mut png = PNG_SIG.to_vec();
        png.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(s.on_local_image(0, b"not-a-png"), Local::Ignore);
        assert_eq!(s.on_local_image(0, &png), Local::Send);
        assert_eq!(s.on_local_image(100, &png), Local::Ignore, "repeat");
        assert_eq!(
            s.on_local_image(200, &png),
            Local::Send,
            "after repeat window"
        );
        assert!(s.on_peer_image(2000, &png));
        assert_eq!(
            s.on_local_image(2100, &png),
            Local::Ignore,
            "echo suppressed"
        );
        assert_eq!(
            s.on_local_image(2000 + ECHO_WINDOW_MS + 1, &png),
            Local::Send
        );
        // Copying text then copying same image again sends the image.
        assert_eq!(s.on_local(5000, "hi"), Local::Send);
        assert_eq!(s.on_local_image(5010, &png), Local::Send);
        let mut huge = PNG_SIG.to_vec();
        huge.resize(MAX_IMAGE_BYTES + 1, 0);
        assert_eq!(s.on_local_image(6000, &huge), Local::TooBig);
        assert!(!s.on_peer_image(6000, &huge));
    }
}
