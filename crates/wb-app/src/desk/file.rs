//! `desk.toml`: this computer's name and its paired computers (desk mode, P1).
//!
//! The file is the trust store of desk mode: a member's `cert_fingerprint` is pinned for the QUIC
//! link. Members are identified by `device_id` + fingerprint, never by name. Unknown fields are
//! kept (a newer build may add some). Writes are atomic (temp file + rename), 0600 on Unix.

use crate::common::{Layout, PeerSide};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "desk.toml";
pub const DEFAULT_PORT: u16 = 49200;
pub const VERSION: u32 = 1;
/// Longest accepted computer name (bytes); longer names are cut.
pub const MAX_NAME: usize = 63;

/// Where a member sits relative to this computer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
    #[default]
    None,
}

impl Side {
    /// The other computer's view: if B is on my left, I am on B's right.
    pub fn mirror(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
            Side::None => Side::None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Side::Left => "left",
            Side::Right => "right",
            Side::None => "none",
        }
    }

    #[cfg(test)]
    pub fn parse(s: &str) -> Option<Side> {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Side::Left),
            "right" => Some(Side::Right),
            "none" | "" => Some(Side::None),
            _ => None,
        }
    }

    pub fn to_wire(self) -> wb_proto::Placement {
        match self {
            Side::Left => wb_proto::Placement::Left,
            Side::Right => wb_proto::Placement::Right,
            Side::None => wb_proto::Placement::None,
        }
    }

    pub fn from_wire(p: wb_proto::Placement) -> Side {
        match p {
            wb_proto::Placement::Left => Side::Left,
            wb_proto::Placement::Right => Side::Right,
            wb_proto::Placement::None => Side::None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Me {
    pub device_id: String,
    pub name: String,
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    #[serde(default = "default_w")]
    pub width: u32,
    #[serde(default = "default_h")]
    pub height: u32,
    #[serde(default = "default_true")]
    pub accept_input: bool,
    #[serde(default = "default_true")]
    pub accept_windows: bool,
    #[serde(default = "default_true")]
    pub share_clipboard: bool,
    #[serde(default)]
    pub dead_corners_px: u32,
    #[serde(default)]
    pub crossing_delay_ms: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hotkeys: Vec<wb_core::hotkeys::HotkeyBinding>,
    #[serde(flatten)]
    pub extra: toml::Table,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub device_id: String,
    pub name: String,
    /// `windows` | `linux` (kept as text: a newer peer may report another OS).
    pub os: String,
    pub cert_fingerprint: String,
    /// `ip:port` hint; refreshed from discovery.
    #[serde(default)]
    pub last_addr: String,
    #[serde(default)]
    pub side: Side,
    #[serde(default)]
    pub slot: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(default = "default_w")]
    pub width: u32,
    #[serde(default = "default_h")]
    pub height: u32,
    #[serde(default = "default_true")]
    pub accept_input: bool,
    #[serde(default = "default_true")]
    pub accept_windows: bool,
    #[serde(default = "default_true")]
    pub share_clipboard: bool,
    #[serde(flatten)]
    pub extra: toml::Table,
}

fn default_w() -> u32 {
    1920
}

fn default_h() -> u32 {
    1080
}

fn default_true() -> bool {
    true
}

impl Member {
    pub fn basic(
        device_id: String,
        name: String,
        os: String,
        cert_fingerprint: String,
        last_addr: String,
        side: Side,
    ) -> Self {
        Self {
            device_id,
            name,
            os,
            cert_fingerprint,
            last_addr,
            side,
            slot: 0,
            x: None,
            y: None,
            width: default_w(),
            height: default_h(),
            accept_input: true,
            accept_windows: true,
            share_clipboard: true,
            extra: toml::Table::new(),
        }
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "device_id": self.device_id,
            "name": self.name,
            "os": self.os,
            "fingerprint": self.cert_fingerprint,
            "last_addr": self.last_addr,
            "side": self.side.as_str(),
            "slot": self.slot,
            "x": self.x,
            "y": self.y,
            "width": self.width,
            "height": self.height,
            "accept_input": self.accept_input,
            "accept_windows": self.accept_windows,
            "share_clipboard": self.share_clipboard,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeskFile {
    pub version: u32,
    #[serde(default = "default_port")]
    pub quic_port: u16,
    #[serde(default)]
    pub map_rev: u64,
    pub me: Me,
    #[serde(default)]
    pub members: Vec<Member>,
    #[serde(flatten)]
    pub extra: toml::Table,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

/// `device_id` of a certificate fingerprint (the same 16 hex digits `Hello.device_id` carries).
pub fn device_id_of(fp: &str) -> String {
    fp.get(..16).unwrap_or(fp).to_ascii_lowercase()
}

pub fn valid_fingerprint(fp: &str) -> bool {
    fp.len() == 64 && fp.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Trim, drop control characters, cut to [`MAX_NAME`] bytes (on a char boundary).
pub fn clean_name(name: &str) -> String {
    let mut s: String = name.trim().chars().filter(|c| !c.is_control()).collect();
    while s.len() > MAX_NAME {
        s.pop();
    }
    s
}

impl DeskFile {
    pub fn new(device_id: String, name: String) -> DeskFile {
        DeskFile {
            version: VERSION,
            quic_port: DEFAULT_PORT,
            map_rev: 0,
            me: Me {
                device_id,
                name,
                x: 0,
                y: 0,
                width: default_w(),
                height: default_h(),
                accept_input: true,
                accept_windows: true,
                share_clipboard: true,
                dead_corners_px: 0,
                crossing_delay_ms: 0,
                hotkeys: Vec::new(),
                extra: toml::Table::new(),
            },
            members: Vec::new(),
            extra: toml::Table::new(),
        }
    }

    pub fn parse(text: &str) -> Result<DeskFile> {
        let mut f: DeskFile = toml::from_str(text).context("parse desk.toml")?;
        if f.version == 0 || f.version > VERSION {
            bail!(
                "desk.toml version {} is not supported by this build (max {VERSION})",
                f.version
            );
        }
        // A broken member is dropped (with a warning), never trusted.
        f.members.retain(|m| {
            let ok = valid_fingerprint(&m.cert_fingerprint)
                && m.device_id == device_id_of(&m.cert_fingerprint);
            if !ok {
                tracing::warn!(device_id = %m.device_id, "desk.toml: member with an invalid fingerprint or device id ignored");
            }
            ok
        });
        for m in &mut f.members {
            m.cert_fingerprint = m.cert_fingerprint.to_ascii_lowercase();
        }
        Ok(f)
    }

    pub fn to_toml(&self) -> Result<String> {
        toml::to_string(self).context("serialize desk.toml")
    }

    pub fn member(&self, device_id: &str) -> Option<&Member> {
        self.members
            .iter()
            .find(|m| m.device_id.eq_ignore_ascii_case(device_id))
    }

    pub fn member_mut(&mut self, device_id: &str) -> Option<&mut Member> {
        self.members
            .iter_mut()
            .find(|m| m.device_id.eq_ignore_ascii_case(device_id))
    }

    pub fn member_by_fp(&self, fp: &str) -> Option<&Member> {
        self.members
            .iter()
            .find(|m| m.cert_fingerprint.eq_ignore_ascii_case(fp))
    }

    /// Add or replace (same `device_id`) a member.
    pub fn upsert(&mut self, m: Member) {
        match self.member_mut(&m.device_id) {
            Some(old) => {
                let extra = std::mem::take(&mut old.extra);
                *old = Member { extra, ..m };
            }
            None => self.members.push(m),
        }
    }

    pub fn remove(&mut self, device_id: &str) -> Option<Member> {
        let i = self
            .members
            .iter()
            .position(|m| m.device_id.eq_ignore_ascii_case(device_id))?;
        Some(self.members.remove(i))
    }

    /// Set `device_id`'s side. Only one member per side: another member on that side moves to
    /// `none` (the 1D layout has one neighbour per side).
    pub fn set_side(&mut self, device_id: &str, side: Side) -> bool {
        if self.member(device_id).is_none() {
            return false;
        }
        for m in &mut self.members {
            if m.device_id.eq_ignore_ascii_case(device_id) {
                m.side = side;
            } else if side != Side::None && m.side == side {
                m.side = Side::None;
            }
        }
        true
    }

    /// The left/right layout of the agents (member names, as their `Hello` carries them).
    pub fn layout(&self) -> Layout {
        let on = |s: Side| {
            self.members
                .iter()
                .find(|m| m.side == s)
                .map(|m| m.name.clone())
        };
        Layout {
            left: on(Side::Left),
            right: on(Side::Right),
        }
    }

    pub fn pinned(&self) -> Vec<String> {
        self.members
            .iter()
            .map(|m| m.cert_fingerprint.clone())
            .collect()
    }

    /// Build the complete 2D [`wb_core::map::MapNode`] list (`me` as slot 1, members as `2..=8`).
    pub fn map_nodes(&self) -> Vec<wb_core::map::MapNode> {
        use wb_core::map::MapNode;
        let me_w = i32::try_from(self.me.width.max(1)).unwrap_or(1920);
        let me_h = i32::try_from(self.me.height.max(1)).unwrap_or(1080);
        let mut nodes = Vec::with_capacity(1 + self.members.len());
        nodes.push(MapNode {
            device_id: self.me.device_id.clone(),
            slot: 1,
            x: self.me.x,
            y: self.me.y,
            width: self.me.width.max(1),
            height: self.me.height.max(1),
            accept_input: self.me.accept_input,
            accept_windows: self.me.accept_windows,
            share_clipboard: self.me.share_clipboard,
        });
        let mut next_unplaced_x = self.me.x;
        let unplaced_y = self.me.y.saturating_add(me_h + 120);
        for (idx, m) in self.members.iter().enumerate() {
            let slot = if (2..=8).contains(&m.slot) {
                m.slot
            } else {
                u8::try_from((idx + 2).min(8)).unwrap_or(8)
            };
            let mw = i32::try_from(m.width.max(1)).unwrap_or(1920);
            let (x, y) = match (m.x, m.y) {
                (Some(x), Some(y)) => (x, y),
                _ => match m.side {
                    Side::Left => (self.me.x.saturating_sub(mw), self.me.y),
                    Side::Right => (self.me.x.saturating_add(me_w), self.me.y),
                    Side::None => {
                        let px = next_unplaced_x;
                        next_unplaced_x = next_unplaced_x.saturating_add(mw + 80);
                        (px, unplaced_y)
                    }
                },
            };
            nodes.push(MapNode {
                device_id: m.device_id.clone(),
                slot,
                x,
                y,
                width: m.width.max(1),
                height: m.height.max(1),
                accept_input: m.accept_input,
                accept_windows: m.accept_windows,
                share_clipboard: m.share_clipboard,
            });
        }
        nodes
    }

    pub fn to_wire_map(&self) -> Vec<wb_proto::DeskNodeWire> {
        self.map_nodes()
            .into_iter()
            .map(|n| wb_proto::DeskNodeWire {
                device_id: n.device_id,
                x: n.x,
                y: n.y,
                width: n.width,
                height: n.height,
                accept_input: n.accept_input,
                accept_windows: n.accept_windows,
                share_clipboard: n.share_clipboard,
            })
            .collect()
    }

    /// Apply wire-format 2D map nodes (locally edited or replicated from a peer). Returns `true`
    /// when applied (`rev > self.map_rev`). Updates legacy 1D `side` for left/right neighbours.
    pub fn apply_wire_map(&mut self, rev: u64, nodes: &[wb_proto::DeskNodeWire]) -> bool {
        if rev <= self.map_rev {
            return false;
        }
        self.map_rev = rev;
        for n in nodes {
            if n.device_id.eq_ignore_ascii_case(&self.me.device_id) {
                self.me.x = n.x;
                self.me.y = n.y;
                self.me.width = n.width.max(320);
                self.me.height = n.height.max(200);
                self.me.accept_input = n.accept_input;
                self.me.accept_windows = n.accept_windows;
                self.me.share_clipboard = n.share_clipboard;
            } else if let Some(m) = self.member_mut(&n.device_id) {
                m.x = Some(n.x);
                m.y = Some(n.y);
                m.width = n.width.max(320);
                m.height = n.height.max(200);
                m.accept_input = n.accept_input;
                m.accept_windows = n.accept_windows;
                m.share_clipboard = n.share_clipboard;
            }
        }
        // Refresh 1D `side` from immediate Left/Right segments so legacy code/status stays aligned.
        let all = self.map_nodes();
        if let Some(me_node) = all.first().cloned() {
            let segs =
                wb_core::map::compute_segments(&me_node, &all[1..], wb_core::map::DEFAULT_GAP_TOL);
            for m in &mut self.members {
                m.side = if segs.iter().any(|s| {
                    s.edge == wb_proto::Edge::Left && s.device_id.eq_ignore_ascii_case(&m.device_id)
                }) {
                    Side::Left
                } else if segs.iter().any(|s| {
                    s.edge == wb_proto::Edge::Right
                        && s.device_id.eq_ignore_ascii_case(&m.device_id)
                }) {
                    Side::Right
                } else {
                    Side::None
                };
            }
        }
        true
    }

    /// Update `me`'s display dimensions (e.g. `3840x2160`), preserving snapped right/bottom
    /// seams for members with explicit coordinates. Returns `true` if dimensions changed.
    pub fn set_me_size(&mut self, width: u32, height: u32) -> bool {
        let w = width.max(320);
        let h = height.max(200);
        if self.me.width == w && self.me.height == h {
            return false;
        }
        let old_right = self.me.x.saturating_add(self.me.width as i32);
        let old_bottom = self.me.y.saturating_add(self.me.height as i32);
        let new_right = self.me.x.saturating_add(w as i32);
        let new_bottom = self.me.y.saturating_add(h as i32);
        for m in &mut self.members {
            if let Some(mx) = m.x
                && (mx - old_right).abs() <= wb_core::map::DEFAULT_GAP_TOL
            {
                m.x = Some(new_right.saturating_add(mx - old_right));
            }
            if let Some(my) = m.y
                && (my - old_bottom).abs() <= wb_core::map::DEFAULT_GAP_TOL
            {
                m.y = Some(new_bottom.saturating_add(my - old_bottom));
            }
        }
        self.me.width = w;
        self.me.height = h;
        true
    }

    /// Update a member's display dimensions, preserving snapped left/top seams relative to `me`.
    /// Returns `true` if dimensions changed.
    pub fn set_member_size(&mut self, device_id: &str, width: u32, height: u32) -> bool {
        let w = width.max(320);
        let h = height.max(200);
        let me_x = self.me.x;
        let me_y = self.me.y;
        let Some(m) = self.member_mut(device_id) else {
            return false;
        };
        if m.width == w && m.height == h {
            return false;
        }
        let old_w = m.width as i32;
        let old_h = m.height as i32;
        if let Some(mx) = m.x
            && ((mx.saturating_add(old_w)) - me_x).abs() <= wb_core::map::DEFAULT_GAP_TOL
        {
            let gap = mx.saturating_add(old_w) - me_x;
            m.x = Some(me_x.saturating_sub(w as i32).saturating_add(gap));
        }
        if let Some(my) = m.y
            && ((my.saturating_add(old_h)) - me_y).abs() <= wb_core::map::DEFAULT_GAP_TOL
        {
            let gap = my.saturating_add(old_h) - me_y;
            m.y = Some(me_y.saturating_sub(h as i32).saturating_add(gap));
        }
        m.width = w;
        m.height = h;
        true
    }
}

/// Which side a layout name is on (for logs/tests).
#[allow(dead_code)]
pub fn side_of_layout(l: &Layout, name: &str) -> Side {
    match l.side_of(name) {
        Some(PeerSide::Left) => Side::Left,
        Some(PeerSide::Right) => Side::Right,
        None => Side::None,
    }
}

pub fn path_in(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

/// Read `dir/desk.toml`; `None` when it does not exist.
pub fn load(dir: &Path) -> Result<Option<DeskFile>> {
    let p = path_in(dir);
    match std::fs::read_to_string(&p) {
        Ok(t) => DeskFile::parse(&t)
            .with_context(|| format!("{}", p.display()))
            .map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

/// Atomic write: a temp file in the same directory, flushed to disk, then renamed over the old
/// file (a crash leaves either the old or the new file, never half of one).
pub fn save(dir: &Path, f: &DeskFile) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let text = f.to_toml()?;
    let p = path_in(dir);
    let tmp = dir.join(format!(".{FILE_NAME}.tmp-{}", std::process::id()));
    write_private(&tmp, text.as_bytes()).with_context(|| format!("write {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, &p) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replace {}", p.display()));
    }
    Ok(())
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // An existing temp file keeps its mode: force 0600.
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(data)?;
    f.sync_all()
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    // The per-user config directory's ACL restricts access to the user (as the identity).
    let mut f = std::fs::File::create(path)?;
    f.write_all(data)?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn member(c: char, name: &str, side: Side) -> Member {
        Member::basic(
            device_id_of(&fp(c)),
            name.into(),
            "linux".into(),
            fp(c),
            "192.168.1.5:49200".into(),
            side,
        )
    }

    #[test]
    fn round_trip_and_atomic_write() {
        let d = tempfile::tempdir().unwrap();
        let mut f = DeskFile::new("0123456789abcdef".into(), "pc".into());
        f.upsert(member('a', "linux-ai", Side::Left));
        save(d.path(), &f).unwrap();
        let g = load(d.path()).unwrap().unwrap();
        assert_eq!(f, g);
        // No temp file is left behind.
        let names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec![FILE_NAME.to_string()]);
        // Overwrite works (rename replaces the old file).
        f.me.name = "renamed".into();
        save(d.path(), &f).unwrap();
        assert_eq!(load(d.path()).unwrap().unwrap().me.name, "renamed");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(path_in(d.path()))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o600);
        }
        assert!(load(&d.path().join("missing")).unwrap().is_none());
    }

    #[test]
    fn unknown_fields_are_kept_and_bad_members_dropped() {
        let text = format!(
            r#"
version = 1
quic_port = 49210
future_top = "x"
[me]
device_id = "0123456789abcdef"
name = "pc"
colour = "blue"
[[members]]
device_id = "{id}"
name = "linux-ai"
os = "linux"
cert_fingerprint = "{fp}"
side = "right"
screens = 2
[[members]]
device_id = "bad"
name = "broken"
os = "linux"
cert_fingerprint = "xyz"
[future_table]
k = 1
"#,
            id = device_id_of(&fp('b')),
            fp = fp('b').to_ascii_uppercase()
        );
        let f = DeskFile::parse(&text).unwrap();
        assert_eq!(f.quic_port, 49210);
        assert_eq!(f.members.len(), 1);
        assert_eq!(f.members[0].cert_fingerprint, fp('b'));
        assert_eq!(f.members[0].side, Side::Right);
        assert_eq!(f.members[0].last_addr, "");
        assert!(f.extra.contains_key("future_top") && f.extra.contains_key("future_table"));
        assert!(f.me.extra.contains_key("colour"));
        assert!(f.members[0].extra.contains_key("screens"));
        // Unknown fields survive a write.
        let again = DeskFile::parse(&f.to_toml().unwrap()).unwrap();
        assert_eq!(again, f);
        // A newer major format is refused rather than misread.
        assert!(DeskFile::parse(&text.replace("version = 1", "version = 2")).is_err());
    }

    #[test]
    fn mirror_and_one_member_per_side() {
        assert_eq!(Side::Left.mirror(), Side::Right);
        assert_eq!(Side::Right.mirror(), Side::Left);
        assert_eq!(Side::None.mirror(), Side::None);
        for s in [Side::Left, Side::Right, Side::None] {
            assert_eq!(Side::from_wire(s.to_wire()), s);
            assert_eq!(Side::parse(s.as_str()), Some(s));
        }
        assert_eq!(Side::parse("up"), None);
        let mut f = DeskFile::new("0123456789abcdef".into(), "pc".into());
        f.upsert(member('a', "a", Side::Left));
        f.upsert(member('b', "b", Side::None));
        assert_eq!(f.layout().left.as_deref(), Some("a"));
        assert!(f.set_side(&device_id_of(&fp('b')), Side::Left));
        assert_eq!(f.layout().left.as_deref(), Some("b"));
        assert_eq!(f.member(&device_id_of(&fp('a'))).unwrap().side, Side::None);
        assert!(!f.set_side("nope", Side::Left));
        assert_eq!(
            side_of_layout(&f.layout(), "B"),
            Side::Left,
            "layout lookups are case-insensitive"
        );
        // Upsert replaces by device id.
        f.upsert(member('a', "a2", Side::Right));
        assert_eq!(f.members.len(), 2);
        assert_eq!(f.layout().right.as_deref(), Some("a2"));
        assert!(f.remove(&device_id_of(&fp('a'))).is_some());
        assert_eq!(f.members.len(), 1);
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("  my\tpc\n "), "mypc");
        assert_eq!(clean_name(&"é".repeat(40)).len(), 62);
    }
}
