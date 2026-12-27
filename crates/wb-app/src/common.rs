//! Shared helpers: wall clock, Hello, framed message I/O on QUIC streams, testbed pins, identity.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use wb_net::{Identity, PinSet};
use wb_proto::{Capabilities, Control, Decoded, Decoder, Hello, Os, PROTO_MAJOR, PROTO_MINOR};

/// Wall-clock microseconds since the UNIX epoch (same clock as the fixture's barcode).
pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// At most one event per `min` (M7: `KeyframeRequest` on both sides).
#[derive(Debug, Clone, Copy)]
pub struct RateLimit {
    min: std::time::Duration,
    last: Option<std::time::Instant>,
}

impl RateLimit {
    pub const fn new(min: std::time::Duration) -> Self {
        Self { min, last: None }
    }

    /// True (and counts it) when the previous allowed event is at least `min` ago.
    pub fn allow(&mut self, now: std::time::Instant) -> bool {
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) < self.min)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

pub fn allow_chroma_444() -> bool {
    !std::env::var("WB_VIDEO_CHROMA")
        .ok()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("420"))
}

/// The video codec of a lease: both sides advertise it in `Hello`; `prefer` wins when both have
/// both (M7: HEVC by default, `--video-codec` on the origin). `None` = tiles only.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn negotiate_video(
    ours: Capabilities,
    theirs: Capabilities,
    prefer: wb_proto::VideoCodec,
) -> Option<wb_proto::VideoCodec> {
    use wb_proto::VideoCodec::{H264, Hevc};
    let flag = |c| match c {
        Hevc => Capabilities::VIDEO_HEVC,
        H264 => Capabilities::VIDEO_H264,
    };
    let other = match prefer {
        Hevc => H264,
        H264 => Hevc,
    };
    [prefer, other]
        .into_iter()
        .find(|&c| ours.contains(flag(c)) && theirs.contains(flag(c)))
}

pub fn this_os() -> Os {
    if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::MacOs
    } else {
        Os::Linux
    }
}

static NAME_OVERRIDE: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// Desk mode: the user-chosen computer name (`desk.toml [me] name`) replaces the host name.
pub fn set_device_name_override(name: Option<String>) {
    *NAME_OVERRIDE.write().unwrap_or_else(|e| e.into_inner()) = name;
}

pub fn device_name() -> String {
    // Test override (harness: simulate a peer name such as `linux-ai` on a loopback viewer).
    if let Ok(n) = std::env::var("WB_DEVICE_NAME")
        && !n.trim().is_empty()
    {
        return n.trim().to_string();
    }
    if let Some(n) = NAME_OVERRIDE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return n;
    }
    #[cfg(windows)]
    if let Some(n) = wb_win32::computer_dns_name() {
        return n;
    }
    // systemd user units have no $HOSTNAME: ask the kernel.
    #[cfg(target_os = "linux")]
    if let Ok(n) = std::fs::read_to_string("/proc/sys/kernel/hostname")
        && !n.trim().is_empty()
    {
        return n.trim().to_string();
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown".into())
}

pub fn hello(id: &Identity, role: Capabilities) -> Control {
    Control::Hello(Hello {
        proto_major: PROTO_MAJOR,
        proto_minor: PROTO_MINOR,
        app_version: env!("CARGO_PKG_VERSION").into(),
        device_id: id.fingerprint()[..16].to_string(),
        device_name: device_name(),
        os: this_os(),
        capabilities: Capabilities::LZ4_TILES | role,
    })
}

/// Variant name for logs (never log payloads: input text, hashes, pixels).
pub fn control_kind(c: &Control) -> &'static str {
    match c {
        Control::Hello(_) => "Hello",
        Control::Heartbeat { .. } => "Heartbeat",
        Control::HeartbeatAck { .. } => "HeartbeatAck",
        Control::WindowSpawn { .. } => "WindowSpawn",
        Control::WindowMeta { .. } => "WindowMeta",
        Control::LeaseEnd { .. } => "LeaseEnd",
        Control::Input { .. } => "Input",
        Control::InputFeedback { .. } => "InputFeedback",
        Control::VerifyHashes { .. } => "VerifyHashes",
        Control::Stats(_) => "Stats",
        Control::FrameAck { .. } => "FrameAck",
        Control::WindowGeometry { .. } => "WindowGeometry",
        Control::ResizeRequest { .. } => "ResizeRequest",
        Control::TeleportRequest => "TeleportRequest",
        Control::ViewSize { .. } => "ViewSize",
        Control::KeyframeRequest { .. } => "KeyframeRequest",
        Control::KvmReady { .. } => "KvmReady",
        Control::Kvm(_) => "Kvm",
        Control::Clipboard { .. } => "Clipboard",
        Control::DeskPlacement { .. } => "DeskPlacement",
        Control::DeskMap { .. } => "DeskMap",
        Control::Identify { .. } => "Identify",
        Control::Panic => "Panic",
        Control::VideoCap { .. } => "VideoCap",
        Control::ClipboardImage { .. } => "ClipboardImage",
        Control::AudioDemand { .. } => "AudioDemand",
    }
}

/// Check a peer's Hello; a different major version is fatal (`05 §2`).
pub fn check_hello(h: &Hello) -> Result<()> {
    if h.proto_major != PROTO_MAJOR {
        bail!(
            "incompatible peer protocol {}.{} (ours {PROTO_MAJOR}.{PROTO_MINOR})",
            h.proto_major,
            h.proto_minor
        );
    }
    Ok(())
}

/// Incremental reader of framed messages from a QUIC receive stream.
pub struct MsgReader<'a, T> {
    recv: &'a mut quinn::RecvStream,
    dec: Decoder<T>,
    /// Total framed bytes consumed from the stream.
    pub bytes: u64,
}

impl<'a, T: DeserializeOwned> MsgReader<'a, T> {
    pub fn new(recv: &'a mut quinn::RecvStream) -> Self {
        Self {
            recv,
            dec: Decoder::new(),
            bytes: 0,
        }
    }

    /// Next message; `Ok(None)` when the peer finished the stream.
    pub async fn next(&mut self) -> Result<Option<T>> {
        loop {
            if let Some(r) = self.dec.next() {
                match r.context("frame decode")? {
                    Decoded::Msg(m) => return Ok(Some(m)),
                    Decoded::Skipped { len } => {
                        tracing::debug!(len, "skipped unknown message");
                        continue;
                    }
                }
            }
            match self
                .recv
                .read_chunk(usize::MAX, true)
                .await
                .context("stream read")?
            {
                Some(chunk) => {
                    self.bytes += chunk.bytes.len() as u64;
                    self.dec.push(&chunk.bytes);
                }
                None => return Ok(None),
            }
        }
    }
}

/// Encode and write one framed message; returns the bytes written.
pub async fn write_msg<T: Serialize>(send: &mut quinn::SendStream, msg: &T) -> Result<usize> {
    let bytes = wb_proto::encode(msg).context("encode")?;
    send.write_all(&bytes).await.context("stream write")?;
    Ok(bytes.len())
}

/// True for high-rate, latest-position-wins pointer motion that can travel over unreliable QUIC
/// datagrams without head-of-line blocking (button-held drags, clicks, wheel, and keys stay on the
/// reliable ordered control stream).
pub fn is_datagram_motion(msg: &Control) -> bool {
    use wb_proto::KvmEvent;
    use wb_proto::msg::InputEvent;
    matches!(
        msg,
        Control::Kvm(KvmEvent::Motion { .. })
            | Control::Input {
                ev: InputEvent::PointerMove { buttons: 0, .. }
                    | InputEvent::PointerRelative { buttons: 0, .. },
                ..
            }
    )
}

/// Decode one framed `Control` message from a QUIC datagram payload.
pub fn decode_control_datagram(buf: &[u8]) -> Option<Control> {
    let mut dec = Decoder::<Control>::new();
    dec.push(buf);
    match dec.next()? {
        Ok(Decoded::Msg(m)) => Some(m),
        _ => None,
    }
}

/// Send a `Control` message over an unreliable QUIC datagram when eligible and supported, else
/// fall back transparently to the reliable `send` stream.
pub async fn write_control_or_datagram(
    conn: Option<&quinn::Connection>,
    send: &mut quinn::SendStream,
    msg: &Control,
) -> Result<usize> {
    let bytes = wb_proto::encode(msg).context("encode")?;
    if is_datagram_motion(msg)
        && let Some(c) = conn
        && c.max_datagram_size().is_some_and(|max| bytes.len() <= max)
        && c.send_datagram(bytes.clone()).is_ok()
    {
        return Ok(bytes.len());
    }
    send.write_all(&bytes).await.context("stream write")?;
    Ok(bytes.len())
}

/// `testbed.toml`: `explicit`, else walk up from the executable's directory and the cwd.
pub fn find_testbed(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let mut starts = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(d) = exe.parent()
    {
        starts.push(d.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        starts.push(cwd);
    }
    for s in starts {
        for dir in s.ancestors() {
            let cand = dir.join("testbed.toml");
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }
    bail!("testbed.toml not found (pass --testbed PATH)")
}

/// Every `cert_fingerprint` under `[machines.*]` (dev-mode pinning, `05 §4`).
pub fn load_pins(path: &Path) -> Result<PinSet> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let table: toml::Table = text
        .parse()
        .with_context(|| format!("parse {}", path.display()))?;
    let mut fps = Vec::new();
    if let Some(machines) = table.get("machines").and_then(|m| m.as_table()) {
        for (name, m) in machines {
            if let Some(fp) = m.get("cert_fingerprint").and_then(|v| v.as_str()) {
                let fp = fp.trim().to_ascii_lowercase();
                if fp.len() != 64 || !fp.bytes().all(|b| b.is_ascii_hexdigit()) {
                    bail!("machines.{name}.cert_fingerprint is not 64 hex digits");
                }
                fps.push(fp);
            }
        }
    }
    if fps.is_empty() {
        bail!(
            "no cert_fingerprint in {} (run `windowbridge identity` and add it)",
            path.display()
        );
    }
    Ok(PinSet::new(fps))
}

pub fn load_identity(dir: Option<&Path>) -> Result<Identity> {
    let dir = match dir {
        Some(d) => d.to_path_buf(),
        None => Identity::default_dir().context("identity dir")?,
    };
    Identity::load_or_create(&dir).with_context(|| format!("identity in {}", dir.display()))
}

/// Pins + identity for `origin`/`viewer`; warns if our own certificate is not pinned.
pub fn load_trust(testbed: Option<&Path>) -> Result<(Identity, PinSet)> {
    let tb = find_testbed(testbed)?;
    let pins = load_pins(&tb)?;
    let id = load_identity(None)?;
    if !pins.contains(&id.fingerprint()) {
        tracing::warn!(testbed = %tb.display(), "this machine's fingerprint is not in the pin set");
    }
    tracing::info!(testbed = %tb.display(), pins = pins.len(), "trust loaded");
    Ok((id, pins))
}

/// Which side of this machine a peer sits on (`[layout]` in `testbed.toml`).
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerSide {
    Left,
    Right,
}

/// Physical arrangement as seen from this machine: the peer names on its left and right.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub left: Option<String>,
    pub right: Option<String>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Layout {
    /// The peer on `side`, if the testbed names one.
    pub fn peer_on(&self, side: PeerSide) -> Option<&str> {
        match side {
            PeerSide::Left => self.left.as_deref(),
            PeerSide::Right => self.right.as_deref(),
        }
    }

    /// Which side `peer` (a machine name, case-insensitive) is on.
    pub fn side_of(&self, peer: &str) -> Option<PeerSide> {
        let eq = |o: &Option<String>| o.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(peer));
        if eq(&self.left) {
            Some(PeerSide::Left)
        } else if eq(&self.right) {
            Some(PeerSide::Right)
        } else {
            None
        }
    }
}

/// Parse `[layout]` of a testbed: `left_of = { "a" = "b" }` means *a is left of b*,
/// `right_of = { "a" = "b" }` means *a is right of b*; the result is relative to `me`
/// (machine name, case-insensitive).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_layout(table: &toml::Table, me: &str) -> Layout {
    let mut l = Layout::default();
    let Some(lay) = table.get("layout").and_then(|v| v.as_table()) else {
        return l;
    };
    let mut visit = |key: &str, a_is_left_of_b: bool| {
        let Some(t) = lay.get(key).and_then(|v| v.as_table()) else {
            return;
        };
        for (a, b) in t {
            let Some(b) = b.as_str() else { continue };
            if b.eq_ignore_ascii_case(me) {
                // a is on our left (left_of) / right (right_of)
                if a_is_left_of_b {
                    l.left = Some(a.clone());
                } else {
                    l.right = Some(a.clone());
                }
            } else if a.eq_ignore_ascii_case(me) {
                // we are left of b -> b is on our right; we are right of b -> b is on our left
                if a_is_left_of_b {
                    l.right = Some(b.to_string());
                } else {
                    l.left = Some(b.to_string());
                }
            }
        }
    };
    visit("left_of", true);
    visit("right_of", false);
    l
}

/// Peers to dial from a testbed: every `[machines.<name>]` with an `ip` except `me`, as
/// `(name, "ip:port")` (`quic_port`, default 49200).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_testbed_peers(table: &toml::Table, me: &str) -> Vec<(String, String)> {
    let port = table
        .get("quic_port")
        .and_then(|v| v.as_integer())
        .unwrap_or(49200);
    let mut v = Vec::new();
    if let Some(machines) = table.get("machines").and_then(|m| m.as_table()) {
        for (name, m) in machines {
            if name.eq_ignore_ascii_case(me) {
                continue;
            }
            if let Some(ip) = m.get("ip").and_then(|v| v.as_str()) {
                v.push((name.clone(), format!("{ip}:{port}")));
            }
        }
    }
    v
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn read_testbed_table(path: &Path) -> Result<toml::Table> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    text.parse()
        .with_context(|| format!("parse {}", path.display()))
}

/// Print one JSON event line on stdout (harness hook; stdout is line-buffered).
pub fn emit(ev: serde_json::Value) {
    println!("{ev}");
}

/// `0 KB/s`, `12 KB/s`, `85.3 MB/s`.
pub fn fmt_rate(bytes_per_s: u64) -> String {
    if bytes_per_s < 1024 * 1024 {
        format!("{} KB/s", (bytes_per_s + 512) / 1024)
    } else {
        format!("{:.1} MB/s", bytes_per_s as f64 / (1024.0 * 1024.0))
    }
}

/// `--raw-keys`: when a lease gets `SpawnFlags::RAW_KEYS` (real key down/up instead of text).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum RawKeysMode {
    /// Leases whose input profile is `SingleCanvas` (games, GPU-drawn full-canvas apps).
    #[default]
    Auto,
    /// Every lease.
    On,
    /// No lease.
    Off,
}

/// Flags of the `WindowSpawn` of a lease. A view-only lease never gets `RAW_KEYS` (no input).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn spawn_flags(
    mode: RawKeysMode,
    profile: wb_proto::Profile,
    view_only: bool,
) -> wb_proto::SpawnFlags {
    use wb_proto::{Profile, SpawnFlags};
    if view_only {
        return SpawnFlags::VIEW_ONLY;
    }
    let raw = match mode {
        RawKeysMode::Auto => profile == Profile::SingleCanvas,
        RawKeysMode::On => true,
        RawKeysMode::Off => false,
    };
    if raw {
        SpawnFlags::RAW_KEYS
    } else {
        SpawnFlags::empty()
    }
}

/// Resolve the real top-level X11 client window from a `root` child `root_child` (which under
/// reparenting window managers such as xfwm4, KWin X11, Mutter, Marco, or Openbox is the WM
/// decoration frame rather than the application's client window).
///
/// Walks the subtree breadth-first (bounded to protect against pathological/cyclic trees):
/// 1. Prefers any window present in `net_client_list` (`_NET_CLIENT_LIST`, authoritative EWMH list)
///    or `extra_clients` (our own live PiP XIDs, in case a WM omits them from `_NET_CLIENT_LIST`).
/// 2. Falls back to the shallowest window for which `has_client_props(xid)` is true (e.g. ICCCM
///    `WM_STATE` or `_NET_WM_PID`) ONLY when `net_client_list` itself is empty (non-EWMH WMs), so
///    having a live PiP never disables non-EWMH fallback and EWMH WMs never match unmanaged docks.
#[allow(dead_code)]
pub fn resolve_x11_client_window<F, G>(
    root_child: u32,
    net_client_list: &[u32],
    extra_clients: &[u32],
    mut children_of: F,
    mut has_client_props: G,
) -> Option<u32>
where
    F: FnMut(u32) -> Vec<u32>,
    G: FnMut(u32) -> bool,
{
    use std::collections::{HashSet, VecDeque};

    const MAX_DEPTH: usize = 6;
    const MAX_VISITED: usize = 128;

    if root_child == 0 {
        return None;
    }
    let allow_prop_fallback = net_client_list.is_empty();
    let clients: HashSet<u32> = net_client_list
        .iter()
        .chain(extra_clients.iter())
        .copied()
        .collect();
    let mut visited: HashSet<u32> = HashSet::new();
    let mut queue: VecDeque<(u32, usize)> = VecDeque::new();
    visited.insert(root_child);
    queue.push_back((root_child, 0));

    let mut prop_fallback: Option<u32> = None;
    while let Some((win, depth)) = queue.pop_front() {
        if clients.contains(&win) {
            return Some(win);
        }
        if allow_prop_fallback && prop_fallback.is_none() && has_client_props(win) {
            prop_fallback = Some(win);
        }
        if depth >= MAX_DEPTH || visited.len() >= MAX_VISITED {
            continue;
        }
        for child in children_of(win) {
            if visited.len() >= MAX_VISITED {
                break;
            }
            if child != 0 && visited.insert(child) {
                queue.push_back((child, depth + 1));
            }
        }
    }
    prop_fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_keys_flag_selection() {
        use wb_proto::{Profile, SpawnFlags};
        let f = |m, p, v| spawn_flags(m, p, v);
        assert_eq!(
            f(RawKeysMode::Auto, Profile::SingleCanvas, false),
            SpawnFlags::RAW_KEYS
        );
        assert_eq!(
            f(RawKeysMode::Auto, Profile::NestedWin32, false),
            SpawnFlags::empty()
        );
        assert_eq!(
            f(RawKeysMode::Auto, Profile::XamlHosted, false),
            SpawnFlags::empty()
        );
        assert_eq!(
            f(RawKeysMode::On, Profile::NestedWin32, false),
            SpawnFlags::RAW_KEYS
        );
        assert_eq!(
            f(RawKeysMode::Off, Profile::SingleCanvas, false),
            SpawnFlags::empty()
        );
        assert_eq!(
            f(RawKeysMode::On, Profile::SingleCanvas, true),
            SpawnFlags::VIEW_ONLY
        );
        assert_eq!(RawKeysMode::default(), RawKeysMode::Auto);
    }

    #[test]
    fn rate_limit_allows_one_per_interval() {
        let ms = std::time::Duration::from_millis;
        let t0 = std::time::Instant::now();
        let mut r = RateLimit::new(ms(1000));
        assert!(r.allow(t0));
        assert!(!r.allow(t0 + ms(10)));
        assert!(!r.allow(t0 + ms(999)));
        assert!(r.allow(t0 + ms(1000)));
        assert!(!r.allow(t0 + ms(1500)), "counted from the last allowed one");
        assert!(r.allow(t0 + ms(2000)));
    }

    #[test]
    fn video_codec_negotiation() {
        use wb_proto::VideoCodec::{H264, Hevc};
        let both = Capabilities::VIDEO_HEVC | Capabilities::VIDEO_H264;
        let none = Capabilities::VIEWER;
        assert_eq!(negotiate_video(both, both, Hevc), Some(Hevc));
        assert_eq!(negotiate_video(both, both, H264), Some(H264));
        assert_eq!(
            negotiate_video(both, Capabilities::VIDEO_H264, Hevc),
            Some(H264)
        );
        assert_eq!(
            negotiate_video(Capabilities::VIDEO_HEVC, Capabilities::VIDEO_H264, Hevc),
            None
        );
        // A viewer without a decoder (Windows viewer, --no-video) never gets video.
        assert_eq!(negotiate_video(both, none, Hevc), None);
        assert_eq!(negotiate_video(Capabilities::ORIGIN, both, Hevc), None);
    }

    #[test]
    fn pins_from_testbed() {
        let d = std::env::temp_dir().join(format!("wb-app-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("testbed.toml");
        let fp = "ab".repeat(32);
        std::fs::write(&p, format!("quic_port = 1\n[machines.a]\nos = \"windows\"\ncert_fingerprint = \"{fp}\"\n[machines.b]\nos = \"linux\"\n")).unwrap();
        let pins = load_pins(&p).unwrap();
        assert!(pins.contains(&fp));
        assert_eq!(pins.len(), 1);
        std::fs::write(&p, "[machines.a]\ncert_fingerprint = \"xyz\"\n").unwrap();
        assert!(load_pins(&p).is_err());
        std::fs::write(&p, "[machines.a]\nos = \"x\"\n").unwrap();
        assert!(load_pins(&p).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    fn tb() -> toml::Table {
        r#"
quic_port = 49200
[machines.PC-Tim]
ip = "192.168.50.238"
[machines.linux-ai]
ip = "192.168.50.45"
[machines.nas]
os = "linux"
[layout]
left_of = { "linux-ai" = "PC-Tim" }
"#
        .parse()
        .unwrap()
    }

    #[test]
    fn layout_is_relative_to_this_machine() {
        let l = parse_layout(&tb(), "PC-Tim");
        assert_eq!(l.peer_on(PeerSide::Left), Some("linux-ai"));
        assert_eq!(l.peer_on(PeerSide::Right), None);
        assert_eq!(l.side_of("LINUX-AI"), Some(PeerSide::Left));
        let l = parse_layout(&tb(), "pc-tim");
        assert_eq!(l.peer_on(PeerSide::Left), Some("linux-ai"));
        // From linux-ai's point of view PC-Tim is on the right.
        let l = parse_layout(&tb(), "linux-ai");
        assert_eq!(l.peer_on(PeerSide::Right), Some("PC-Tim"));
        assert_eq!(l.peer_on(PeerSide::Left), None);
        // Unknown machine / no layout: nothing.
        assert_eq!(parse_layout(&tb(), "other"), Layout::default());
        assert_eq!(
            parse_layout(&toml::Table::new(), "PC-Tim"),
            Layout::default()
        );
    }

    #[test]
    fn right_of_is_supported() {
        let t: toml::Table = "[layout]\nright_of = { \"a\" = \"me\" }\n".parse().unwrap();
        assert_eq!(parse_layout(&t, "me").peer_on(PeerSide::Right), Some("a"));
        assert_eq!(parse_layout(&t, "a").peer_on(PeerSide::Left), Some("me"));
    }

    #[test]
    fn testbed_peers_skip_self_and_machines_without_ip() {
        assert_eq!(
            parse_testbed_peers(&tb(), "pc-tim"),
            vec![("linux-ai".to_string(), "192.168.50.45:49200".to_string())]
        );
        assert_eq!(parse_testbed_peers(&tb(), "linux-ai").len(), 1);
        assert_eq!(parse_testbed_peers(&tb(), "x").len(), 2);
    }

    #[test]
    fn rate_text() {
        assert_eq!(fmt_rate(0), "0 KB/s");
        assert_eq!(fmt_rate(100), "0 KB/s");
        assert_eq!(fmt_rate(2048), "2 KB/s");
        assert_eq!(fmt_rate(3 * 1024 * 1024 / 2), "1.5 MB/s");
    }

    #[test]
    fn datagram_motion_eligibility_and_decode_round_trip() {
        use wb_proto::KvmEvent;
        use wb_proto::msg::{Button, InputEvent};
        let kvm_move = Control::Kvm(KvmEvent::Motion {
            dx: 4,
            dy: -2,
            x: 100,
            y: 200,
        });
        assert!(is_datagram_motion(&kvm_move));
        let hover = Control::Input {
            lease_id: 1,
            seq: 2,
            ev: InputEvent::PointerMove {
                x: 10,
                y: 20,
                buttons: 0,
            },
        };
        assert!(is_datagram_motion(&hover));
        let drag = Control::Input {
            lease_id: 1,
            seq: 3,
            ev: InputEvent::PointerMove {
                x: 10,
                y: 20,
                buttons: 1,
            },
        };
        assert!(!is_datagram_motion(&drag));
        let click = Control::Input {
            lease_id: 1,
            seq: 4,
            ev: InputEvent::PointerButton {
                x: 10,
                y: 20,
                button: Button::Left,
                pressed: true,
                click_count: 1,
            },
        };
        assert!(!is_datagram_motion(&click));

        let encoded = wb_proto::encode(&hover).unwrap();
        assert_eq!(decode_control_datagram(&encoded), Some(hover));
        assert_eq!(decode_control_datagram(&[1, 2, 3]), None);
    }

    #[test]
    fn resolve_x11_client_window_handles_reparenting_non_reparenting_and_fallback() {
        use std::collections::HashMap;

        // 1. Non-reparenting WM: root child is directly in _NET_CLIENT_LIST.
        let mut queried = false;
        let res = resolve_x11_client_window(
            0x200,
            &[0x100, 0x200, 0x300],
            &[],
            |_| {
                queried = true;
                vec![]
            },
            |_| false,
        );
        assert_eq!(res, Some(0x200));
        assert!(!queried, "direct match should not need query_tree");

        // 2. Reparenting WM (frame -> [titlebar, close_btn, container -> [client_win]]).
        let tree: HashMap<u32, Vec<u32>> = HashMap::from([
            (0x10, vec![0x11, 0x12, 0x13]),
            (0x13, vec![0x42]),
            (0x42, vec![0x43]),
        ]);
        let res = resolve_x11_client_window(
            0x10,
            &[0x99, 0x42],
            &[],
            |w| tree.get(&w).cloned().unwrap_or_default(),
            |w| w == 0x11 || w == 0x42,
        );
        assert_eq!(
            res,
            Some(0x42),
            "EWMH _NET_CLIENT_LIST match must win over frame child"
        );

        // 3. Fallback when _NET_CLIENT_LIST is unavailable: match WM_STATE / _NET_WM_PID,
        //    even when live PiP extra_clients is non-empty!
        let res = resolve_x11_client_window(
            0x10,
            &[],
            &[0x777],
            |w| tree.get(&w).cloned().unwrap_or_default(),
            |w| w == 0x42,
        );
        assert_eq!(
            res,
            Some(0x42),
            "live PiP extra_clients must not disable non-EWMH property fallback"
        );

        // 3b. EWMH WM where our own live PiP (0x42) is omitted from _NET_CLIENT_LIST but present
        //     in extra_clients: resolves 0x42 without enabling unmanaged property fallback.
        let res = resolve_x11_client_window(
            0x10,
            &[0x99],
            &[0x42],
            |w| tree.get(&w).cloned().unwrap_or_default(),
            |_| false,
        );
        assert_eq!(res, Some(0x42));

        // 4. Unmanaged window / dock / panel on an EWMH WM (non-empty _NET_CLIENT_LIST):
        //    must return None even when the dock/panel itself carries _NET_WM_PID / WM_STATE.
        let mut probed_props = false;
        let res = resolve_x11_client_window(
            0x10,
            &[0x99],
            &[0x777],
            |w| tree.get(&w).cloned().unwrap_or_default(),
            |_| {
                probed_props = true;
                true
            },
        );
        assert_eq!(res, None);
        assert!(
            !probed_props,
            "EWMH _NET_CLIENT_LIST non-empty must not fall back to unmanaged/dock windows"
        );

        // 5. Cycle protection: never loops infinitely.
        let cyclic: HashMap<u32, Vec<u32>> = HashMap::from([(1, vec![2]), (2, vec![1])]);
        assert_eq!(
            resolve_x11_client_window(
                1,
                &[],
                &[],
                |w| cyclic.get(&w).cloned().unwrap_or_default(),
                |_| false,
            ),
            None
        );
    }
}
