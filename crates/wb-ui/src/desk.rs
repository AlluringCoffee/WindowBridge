//! Desk mode data: the engine's `discover` / `members` / `pair-*` JSON (P1.md section 6), the plain
//! sentence for every error code, an offline read of `desk.toml`, and the one-time migration of
//! the old hand-made `config.toml` setup into `desk.toml`.
//!
//! Pure: nothing here runs a process (see `engine.rs` for the calls).

use crate::config::{self, Config, Platform, Side};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const DESK_FILE: &str = "desk.toml";

pub fn desk_path(dir: &Path) -> PathBuf {
    dir.join(DESK_FILE)
}

// ---------------------------------------------------------------- placement

/// Where another computer sits relative to this one (the engine's `left | right | none`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Placement {
    Left,
    Right,
    #[default]
    None,
}

impl Placement {
    pub fn arg(self) -> &'static str {
        match self {
            Placement::Left => "left",
            Placement::Right => "right",
            Placement::None => "none",
        }
    }

    pub fn parse(s: &str) -> Placement {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" => Placement::Left,
            "right" => Placement::Right,
            _ => Placement::None,
        }
    }
}

// ---------------------------------------------------------------- engine JSON

fn s(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn n(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

/// A paired computer (`members` / `pair-join` / `set-side` JSON).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Member {
    pub device_id: String,
    pub name: String,
    pub os: String,
    pub fingerprint: String,
    pub last_addr: String,
    pub side: Placement,
    pub connected: bool,
}

impl Member {
    pub fn from_json(v: &Value) -> Option<Member> {
        let device_id = s(v, "device_id");
        if device_id.is_empty() {
            return None;
        }
        Some(Member {
            device_id,
            name: s(v, "name"),
            os: s(v, "os"),
            fingerprint: s(v, "fingerprint"),
            last_addr: s(v, "last_addr"),
            side: Placement::parse(&s(v, "side")),
            connected: v.get("connected").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    pub fn os_word(&self) -> &'static str {
        os_word(&self.os)
    }
}

pub fn os_word(os: &str) -> &'static str {
    match os {
        "windows" => "Windows",
        "linux" => "Linux",
        _ => "Computer",
    }
}

/// A computer seen on the network (`discover`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub device_id: String,
    pub name: String,
    pub os: String,
    pub addrs: Vec<String>,
    pub paired: bool,
    pub age_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Discovery {
    /// `mdns` was `"ok"`.
    pub mdns_ok: bool,
    pub mismatches: u64,
    pub devices: Vec<Found>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PairState {
    #[default]
    Idle,
    Waiting,
    Paired,
    Locked,
    Expired,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PairStatus {
    pub state: PairState,
    pub paired_with: Option<Member>,
    pub attempts_left: u32,
    pub seconds_left: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinShown {
    pub pin: String,
    pub expires_in_s: u32,
}

/// This computer as the engine reports it (`status.desk.me`, `rename`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Me {
    pub device_id: String,
    pub name: String,
    pub os: String,
    pub fingerprint: String,
    pub quic_port: u16,
}

impl Me {
    pub fn from_json(v: &Value) -> Option<Me> {
        let device_id = s(v, "device_id");
        if device_id.is_empty() {
            return None;
        }
        Some(Me {
            device_id,
            name: s(v, "name"),
            os: s(v, "os"),
            fingerprint: s(v, "fingerprint"),
            quic_port: u16::try_from(n(v, "quic_port")).unwrap_or(config::DEFAULT_PORT),
        })
    }
}

/// `status.desk`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeskStatus {
    /// `"desk"` (otherwise the engine runs a testbed file).
    pub desk_mode: bool,
    pub me: Option<Me>,
    pub members: u64,
    /// `Some(true)` = `"ok"`, `Some(false)` = `"unavailable"`.
    pub mdns_ok: Option<bool>,
    pub pairing: String,
    pub mismatches: u64,
}

impl DeskStatus {
    pub fn from_json(v: &Value) -> DeskStatus {
        DeskStatus {
            desk_mode: v.get("mode").and_then(Value::as_str) == Some("desk"),
            me: v.get("me").and_then(Me::from_json),
            members: n(v, "members"),
            mdns_ok: v.get("mdns").and_then(Value::as_str).map(|m| m == "ok"),
            pairing: s(v, "pairing"),
            mismatches: n(v, "fingerprint_mismatches"),
        }
    }
}

/// A refused command: the engine's stable `code` plus its own sentence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fail {
    pub code: String,
    pub error: String,
}

impl Fail {
    pub fn new(code: &str, error: &str) -> Fail {
        Fail {
            code: code.into(),
            error: error.into(),
        }
    }
}

/// `Ok(v)` when the reply says `"ok": true`, otherwise the failure it describes.
pub fn check_ok(v: &Value) -> Result<&Value, Fail> {
    if v.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(v)
    } else {
        Err(Fail {
            code: s(v, "code"),
            error: s(v, "error"),
        })
    }
}

pub fn parse_discover(v: &Value) -> Result<Discovery, Fail> {
    let v = check_ok(v)?;
    let devices = v
        .get("devices")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|d| !s(d, "device_id").is_empty())
                .map(|d| Found {
                    device_id: s(d, "device_id"),
                    name: s(d, "name"),
                    os: s(d, "os"),
                    addrs: d
                        .get("addrs")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default(),
                    paired: d.get("paired").and_then(Value::as_bool).unwrap_or(false),
                    age_ms: n(d, "age_ms"),
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Discovery {
        mdns_ok: v.get("mdns").and_then(Value::as_str) == Some("ok"),
        mismatches: n(v, "fingerprint_mismatches"),
        devices,
    })
}

pub fn parse_members(v: &Value) -> Result<Vec<Member>, Fail> {
    let v = check_ok(v)?;
    Ok(v.get("members")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Member::from_json).collect())
        .unwrap_or_default())
}

pub fn parse_pin_shown(v: &Value) -> Result<PinShown, Fail> {
    let v = check_ok(v)?;
    let pin = s(v, "pin");
    if pin.is_empty() {
        return Err(Fail::new("internal", "The engine did not return a PIN."));
    }
    Ok(PinShown {
        pin,
        expires_in_s: n(v, "expires_in_s") as u32,
    })
}

pub fn parse_pair_status(v: &Value) -> Result<PairStatus, Fail> {
    let v = check_ok(v)?;
    let state = match v.get("state").and_then(Value::as_str).unwrap_or("idle") {
        "waiting" => PairState::Waiting,
        "paired" => PairState::Paired,
        "locked" => PairState::Locked,
        "expired" => PairState::Expired,
        _ => PairState::Idle,
    };
    Ok(PairStatus {
        state,
        paired_with: v
            .get("paired_with")
            .filter(|p| p.is_object())
            .and_then(Member::from_json),
        attempts_left: n(v, "attempts_left") as u32,
        seconds_left: n(v, "seconds_left") as u32,
    })
}

/// `pair-join` success: `{"ok":true,"member":{..}}`.
pub fn parse_member_reply(v: &Value) -> Result<Member, Fail> {
    let v = check_ok(v)?;
    v.get("member")
        .and_then(Member::from_json)
        .ok_or_else(|| Fail::new("internal", "The engine did not describe the computer."))
}

// ---------------------------------------------------------------- plain sentences

#[cfg(test)]
/// Every code the engine documents (P1.md section 6) plus the two the control panel makes up
/// itself when it cannot reach the engine at all.
pub const CODES: [&str; 16] = [
    "no_agent",
    "bad_request",
    "not_desk_mode",
    "io",
    "internal",
    "wrong_pin",
    "not_accepting",
    "locked",
    "unreachable",
    "already_paired",
    "timeout",
    "unknown_device",
    "pairing_failed",
    "busy",
    "no_engine_exe",
    "no_reply",
];

/// What the screen should offer next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Try the same thing again.
    Retry,
    /// Switch to "Show a PIN on this computer".
    ShowPin,
    /// Open "Check my setup".
    Checker,
    /// Type the other computer's address.
    Address,
    /// Wait the given number of seconds, then try again.
    Wait,
    /// Start WindowBridge, then try again.
    Start,
    /// Nothing more to do (informational).
    Done,
}

#[derive(Clone, Debug, Default)]
pub struct ErrCtx {
    /// Wrong tries left before the other computer locks (when this computer counted them).
    pub tries_left: Option<u32>,
    pub wait_s: Option<u32>,
    pub other: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Explained {
    pub text: String,
    pub next: Next,
}

/// One plain sentence and a sensible next step for an engine error code.
pub fn explain(code: &str, c: &ErrCtx) -> Explained {
    let other = c.other.as_deref().unwrap_or("the other computer");
    let (text, next) = match code {
        "wrong_pin" => (
            match c.tries_left {
                Some(0) => format!("That PIN is not right. {other} is now locked for a minute."),
                Some(1) => format!(
                    "That PIN is not right. You have 1 try left, then {other} locks for a minute. Look at the number on {other} and type it again."
                ),
                Some(t) => format!(
                    "That PIN is not right. You have {t} tries left. Look at the number on {other} and type it again."
                ),
                None => format!(
                    "That PIN is not right. Look at the number on {other} and type it again."
                ),
            },
            Next::Retry,
        ),
        "locked" => (
            match c.wait_s {
                Some(w) if w > 0 => format!(
                    "Pairing is locked after too many wrong tries. Wait {w} seconds, then press Show a PIN again on the computer that shows it."
                ),
                _ => "Pairing is locked for a minute after too many wrong tries. Wait a moment, then try again.".to_string(),
            },
            Next::Wait,
        ),
        "not_accepting" => (
            format!("{other} is not showing a PIN right now. On {other}, press \"Show a PIN on this computer\" first, then type the number here."),
            Next::Retry,
        ),
        "unreachable" => (
            format!("This computer could not reach {other}. Check that it is switched on, that WindowBridge is open there, and that both computers are on the same network. A firewall on {other} is the most common cause."),
            Next::Checker,
        ),
        "already_paired" => (
            format!("This computer is already paired with {other}. Nothing more to do."),
            Next::Done,
        ),
        "timeout" => (
            format!("{other} did not answer in time. Check that it is still on and that WindowBridge is open there, then try again."),
            Next::Retry,
        ),
        "unknown_device" => (
            format!("{other} is no longer visible on the network. Go back and look again, or type its address."),
            Next::Address,
        ),
        "pairing_failed" => (
            "The two computers could not agree. Make sure you are pairing with the right computer, then start again with a new PIN.".to_string(),
            Next::ShowPin,
        ),
        "busy" => (
            "Another pairing is in progress. Wait a few seconds and try again.".to_string(),
            Next::Retry,
        ),
        "bad_request" => (
            "That did not look right. The PIN is exactly 6 digits, and an address cannot be this computer's own.".to_string(),
            Next::Retry,
        ),
        "no_agent" => (
            "WindowBridge is not running on this computer yet. Press Start, then try again.".to_string(),
            Next::Start,
        ),
        "no_reply" => (
            "WindowBridge did not answer. Press Start on the Home page, wait a few seconds, then try again.".to_string(),
            Next::Start,
        ),
        "no_engine_exe" => (
            "The WindowBridge program files were not found next to this window. Reinstall WindowBridge.".to_string(),
            Next::Checker,
        ),
        "not_desk_mode" => (
            "WindowBridge is running with an old-style setup file. Stop it on the Home page and start it again.".to_string(),
            Next::Start,
        ),
        "io" => (
            "WindowBridge could not save its settings. Check that the disk is not full or read-only.".to_string(),
            Next::Retry,
        ),
        "internal" => (
            "WindowBridge ran into a problem it did not expect. Try again; if it keeps happening, open Help and copy the diagnostics.".to_string(),
            Next::Retry,
        ),
        _ => (
            "Something unexpected went wrong. Try again; if it keeps happening, open Help and copy the diagnostics.".to_string(),
            Next::Retry,
        ),
    };
    Explained { text, next }
}

// ---------------------------------------------------------------- desk.toml, offline

/// What `desk.toml` says, read without the engine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OfflineDesk {
    pub me_name: Option<String>,
    pub me_id: Option<String>,
    pub quic_port: Option<u16>,
    pub members: Vec<Member>,
}

pub fn parse_desk_text(text: &str) -> Result<OfflineDesk, String> {
    let t: toml::Table = text.parse().map_err(|e| format!("desk.toml: {e}"))?;
    let me = t.get("me").and_then(|m| m.as_table());
    let mut d = OfflineDesk {
        me_name: me
            .and_then(|m| m.get("name"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        me_id: me
            .and_then(|m| m.get("device_id"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        quic_port: t
            .get("quic_port")
            .and_then(|v| v.as_integer())
            .and_then(|v| u16::try_from(v).ok()),
        members: Vec::new(),
    };
    if let Some(a) = t.get("members").and_then(|m| m.as_array()) {
        for m in a.iter().filter_map(|m| m.as_table()) {
            let g = |k: &str| {
                m.get(k)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string()
            };
            if g("device_id").is_empty() {
                continue;
            }
            d.members.push(Member {
                device_id: g("device_id"),
                name: g("name"),
                os: g("os"),
                fingerprint: g("cert_fingerprint"),
                last_addr: g("last_addr"),
                side: Placement::parse(&g("side")),
                connected: false,
            });
        }
    }
    Ok(d)
}

/// `desk.toml` of `dir`; `None` when it does not exist or cannot be read.
pub fn read_offline(dir: &Path) -> Option<OfflineDesk> {
    let text = std::fs::read_to_string(desk_path(dir)).ok()?;
    parse_desk_text(&text).ok()
}

// ---------------------------------------------------------------- migration

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Migrated {
    /// Nothing to do (already has members, no old setup, or the old setup is incomplete).
    NotNeeded(&'static str),
    /// The old setup's other computer was written into `desk.toml`.
    Done { name: String },
}

/// `device_id` of a fingerprint: its first 16 hex digits.
pub fn device_id_of(fp: &str) -> String {
    fp.get(..16).unwrap_or(fp).to_ascii_lowercase()
}

/// One-time migration of the hand-made setup: when `config.toml` names another computer with a
/// fingerprint and `desk.toml` has no members, write that computer into `desk.toml` as a member.
/// Call only while the engine is not running (it owns the file then). Never overwrites an
/// existing member list and never replaces a `desk.toml` it cannot parse.
pub fn migrate_legacy(
    dir: &Path,
    this_platform: Platform,
    this_name: &str,
    cfg: &Config,
) -> Result<Migrated, String> {
    let other_fp = config::normalize_fp(&cfg.other_fp);
    if cfg.other_name.trim().is_empty() || !config::is_fingerprint(&other_fp) {
        return Ok(Migrated::NotNeeded("no old setup"));
    }
    let path = desk_path(dir);
    let mut root: toml::Table = match std::fs::read_to_string(&path) {
        Ok(text) => text.parse().map_err(|e| format!("desk.toml: {e}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let have = root
        .get("members")
        .and_then(|m| m.as_array())
        .is_some_and(|a| !a.is_empty());
    if have {
        return Ok(Migrated::NotNeeded("desk.toml already has computers"));
    }
    if root.is_empty() {
        // A fresh desk.toml needs this computer's identity: its device id is the first 16 digits
        // of its own fingerprint (the engine corrects it if the identity ever changes).
        if !config::is_fingerprint(&cfg.this_fp) {
            return Ok(Migrated::NotNeeded("this computer's identity is unknown"));
        }
        root.insert("version".into(), toml::Value::Integer(1));
        root.insert("quic_port".into(), toml::Value::Integer(cfg.port as i64));
        let mut me = toml::Table::new();
        me.insert(
            "device_id".into(),
            toml::Value::String(device_id_of(&cfg.this_fp)),
        );
        me.insert("name".into(), toml::Value::String(this_name.to_string()));
        root.insert("me".into(), toml::Value::Table(me));
    }
    let mut m = toml::Table::new();
    m.insert(
        "device_id".into(),
        toml::Value::String(device_id_of(&other_fp)),
    );
    m.insert(
        "name".into(),
        toml::Value::String(cfg.other_name.trim().to_string()),
    );
    m.insert(
        "os".into(),
        toml::Value::String(this_platform.other().os_name().into()),
    );
    m.insert("cert_fingerprint".into(), toml::Value::String(other_fp));
    if !cfg.other_ip.trim().is_empty() {
        m.insert(
            "last_addr".into(),
            toml::Value::String(format!("{}:{}", cfg.other_ip.trim(), cfg.port)),
        );
    }
    m.insert(
        "side".into(),
        toml::Value::String(
            match cfg.other_side {
                Side::Left => "left",
                Side::Right => "right",
            }
            .into(),
        ),
    );
    root.insert(
        "members".into(),
        toml::Value::Array(vec![toml::Value::Table(m)]),
    );
    let body = toml::to_string(&root).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    write_atomic(&path, &body).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(Migrated::Done {
        name: cfg.other_name.trim().to_string(),
    })
}

/// Same scheme as the engine: `.desk.toml.tmp-<pid>` next to the file, fsync, rename; 0600 on Unix.
fn write_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(".desk.toml.tmp-{}", std::process::id()));
    let r = (|| {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FP_A: &str = "8b57b09835e69178395c6156972e5b0118e91bd25f7c045b0ce5f9cb6c1e42c6";
    const FP_B: &str = "929980a51c0ea779218ce60205cf1e8affd5080e6c9044dc6fef3f3405d3ccc5";

    // The exact examples of docs/plans/P1.md section 6.
    fn discover_sample() -> Value {
        json!({"ok":true,"mdns":"ok","fingerprint_mismatches":0,
         "devices":[{"device_id":"8c41e07a9b2d3f10","name":"linux-ai","os":"linux",
                     "addrs":["192.168.50.45:49200"],"paired":false,"age_ms":1830}]})
    }

    #[test]
    fn parses_discover() {
        let d = parse_discover(&discover_sample()).unwrap();
        assert!(d.mdns_ok);
        assert_eq!(d.devices.len(), 1);
        let f = &d.devices[0];
        assert_eq!(f.device_id, "8c41e07a9b2d3f10");
        assert_eq!(f.name, "linux-ai");
        assert_eq!(f.addrs, vec!["192.168.50.45:49200"]);
        assert!(!f.paired);
        assert_eq!(f.age_ms, 1830);
        let off = parse_discover(&json!({"ok":true,"mdns":"unavailable","devices":[]})).unwrap();
        assert!(!off.mdns_ok && off.devices.is_empty());
    }

    #[test]
    fn parses_pairing_replies() {
        let p = parse_pin_shown(&json!({"ok":true,"pin":"482913","expires_in_s":120})).unwrap();
        assert_eq!((p.pin.as_str(), p.expires_in_s), ("482913", 120));
        let e = parse_pin_shown(&json!({"ok":false,"code":"locked","error":"locked"})).unwrap_err();
        assert_eq!(e.code, "locked");
        let w = parse_pair_status(
            &json!({"ok":true,"state":"waiting","paired_with":null,"attempts_left":3,"seconds_left":97}),
        )
        .unwrap();
        assert_eq!(
            (w.state, w.attempts_left, w.seconds_left),
            (PairState::Waiting, 3, 97)
        );
        assert!(w.paired_with.is_none());
        let d = parse_pair_status(&json!({"ok":true,"state":"paired",
            "paired_with":{"device_id":"8c41e07a9b2d3f10","name":"linux-ai","os":"linux"},
            "attempts_left":0,"seconds_left":0}))
        .unwrap();
        assert_eq!(d.state, PairState::Paired);
        assert_eq!(d.paired_with.unwrap().name, "linux-ai");
        for (word, st) in [
            ("idle", PairState::Idle),
            ("locked", PairState::Locked),
            ("expired", PairState::Expired),
        ] {
            assert_eq!(
                parse_pair_status(&json!({"ok":true,"state":word}))
                    .unwrap()
                    .state,
                st
            );
        }
    }

    #[test]
    fn parses_members_and_join() {
        let m = parse_members(
            &json!({"ok":true,"members":[{"device_id":"aa","name":"linux-ai","os":"linux",
            "fingerprint":FP_B,"last_addr":"192.168.50.45:49200","side":"left","connected":true}]}),
        )
        .unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].side, Placement::Left);
        assert!(m[0].connected);
        let j = parse_member_reply(&json!({"ok":true,"member":{"device_id":"3f9a0c1d2e4b5a69",
            "name":"PC-Tim","os":"windows","fingerprint":"x","last_addr":"192.168.50.238:49200",
            "side":"left","connected":false}}))
        .unwrap();
        assert_eq!((j.name.as_str(), j.os_word()), ("PC-Tim", "Windows"));
        assert!(parse_member_reply(&json!({"ok":false,"code":"wrong_pin","error":"x"})).is_err());
    }

    #[test]
    fn parses_status_desk() {
        let d = DeskStatus::from_json(
            &json!({"mode":"desk","config_dir":"x","me":{"device_id":"3f9a0c1d2e4b5a69",
            "name":"PC-Tim","os":"windows","fingerprint":"ff","quic_port":49200},
            "members":1,"mdns":"ok","pairing":"idle","fingerprint_mismatches":0}),
        );
        assert!(d.desk_mode && d.mdns_ok == Some(true));
        assert_eq!(d.me.unwrap().name, "PC-Tim");
        assert_eq!(d.members, 1);
        let t = DeskStatus::from_json(&json!({"mode":"testbed"}));
        assert!(!t.desk_mode && t.me.is_none() && t.mdns_ok.is_none());
    }

    #[test]
    fn every_documented_code_has_its_own_sentence() {
        // Codes of docs/plans/P1.md section 6 (common codes, pair-show, pair-join, others).
        let documented = [
            "no_agent",
            "bad_request",
            "not_desk_mode",
            "io",
            "internal",
            "wrong_pin",
            "not_accepting",
            "locked",
            "unreachable",
            "already_paired",
            "timeout",
            "unknown_device",
            "pairing_failed",
            "busy",
        ];
        for c in documented {
            assert!(CODES.contains(&c), "{c} missing from CODES");
        }
        let fallback = explain("zzz_unknown", &ErrCtx::default());
        let mut seen = std::collections::HashSet::new();
        for c in CODES {
            let e = explain(c, &ErrCtx::default());
            assert!(e.text.len() > 20, "{c}");
            assert!(e.text.ends_with('.'), "{c}: {}", e.text);
            assert_ne!(
                e.text, fallback.text,
                "{c} falls through to the generic text"
            );
            assert!(seen.insert(e.text.clone()), "{c} repeats a sentence");
            for bad in ["fingerprint", "QUIC", "mDNS", "certificate"] {
                assert!(!e.text.contains(bad), "{c}: {bad}");
            }
        }
        // The P1.md text itself lists every one of them.
        let doc = include_str!("../../../docs/plans/P1.md");
        for c in documented {
            assert!(doc.contains(&format!("`{c}`")), "{c} not in P1.md");
        }
    }

    #[test]
    fn sentences_carry_numbers_and_actions() {
        let c = |t, w| ErrCtx {
            tries_left: t,
            wait_s: w,
            other: Some("linux-ai".into()),
        };
        let e = explain("wrong_pin", &c(Some(2), None));
        assert!(e.text.contains("2 tries left") && e.text.contains("linux-ai"));
        assert_eq!(e.next, Next::Retry);
        assert!(
            explain("wrong_pin", &c(Some(1), None))
                .text
                .contains("1 try left")
        );
        let l = explain("locked", &c(None, Some(41)));
        assert!(l.text.contains("41 seconds"));
        assert_eq!(l.next, Next::Wait);
        let u = explain("unreachable", &c(None, None));
        assert_eq!(u.next, Next::Checker);
        assert!(u.text.to_lowercase().contains("firewall"));
        let n = explain("not_accepting", &c(None, None));
        assert!(n.text.contains("Show a PIN"));
        assert_eq!(
            explain("unknown_device", &c(None, None)).next,
            Next::Address
        );
    }

    fn legacy_cfg() -> Config {
        let mut c = Config::blank("PC-Tim", FP_A);
        c.other_name = "linux-ai".into();
        c.other_ip = "192.168.50.45".into();
        c.other_fp = FP_B.into();
        c.other_side = Side::Right;
        c
    }

    #[test]
    fn migration_writes_the_member_in_the_p1_format() {
        let d = tempfile::tempdir().unwrap();
        let r = migrate_legacy(d.path(), Platform::Windows, "PC-Tim", &legacy_cfg()).unwrap();
        assert_eq!(
            r,
            Migrated::Done {
                name: "linux-ai".into()
            }
        );
        let text = std::fs::read_to_string(desk_path(d.path())).unwrap();
        let t: toml::Table = text.parse().unwrap();
        assert_eq!(t["version"].as_integer(), Some(1));
        assert_eq!(t["quic_port"].as_integer(), Some(49200));
        assert_eq!(t["me"]["device_id"].as_str(), Some("8b57b09835e69178"));
        assert_eq!(t["me"]["name"].as_str(), Some("PC-Tim"));
        let m = &t["members"].as_array().unwrap()[0];
        assert_eq!(m["device_id"].as_str(), Some("929980a51c0ea779"));
        assert_eq!(m["name"].as_str(), Some("linux-ai"));
        assert_eq!(m["os"].as_str(), Some("linux"));
        assert_eq!(m["cert_fingerprint"].as_str(), Some(FP_B));
        assert_eq!(m["last_addr"].as_str(), Some("192.168.50.45:49200"));
        assert_eq!(m["side"].as_str(), Some("right"));
        assert!(text.contains("[[members]]"));
        // The offline reader sees the same thing.
        let o = read_offline(d.path()).unwrap();
        assert_eq!(o.me_name.as_deref(), Some("PC-Tim"));
        assert_eq!(o.members[0].side, Placement::Right);
        assert_eq!(
            device_id_of(&o.members[0].fingerprint),
            o.members[0].device_id
        );
        // Running it again changes nothing.
        let again = migrate_legacy(d.path(), Platform::Windows, "PC-Tim", &legacy_cfg()).unwrap();
        assert!(matches!(again, Migrated::NotNeeded(_)));
        assert_eq!(std::fs::read_to_string(desk_path(d.path())).unwrap(), text);
        // No temp file is left behind.
        let left: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec!["desk.toml"]);
    }

    #[test]
    fn migration_on_linux_without_an_ip_and_with_the_other_os() {
        let d = tempfile::tempdir().unwrap();
        let mut c = legacy_cfg();
        c.other_ip = String::new();
        c.other_side = Side::Left;
        migrate_legacy(d.path(), Platform::Linux, "linux-ai", &c).unwrap();
        let o = read_offline(d.path()).unwrap();
        assert_eq!(o.members[0].os, "windows");
        assert_eq!(o.members[0].last_addr, "");
        assert_eq!(o.members[0].side, Placement::Left);
    }

    #[test]
    fn migration_keeps_an_existing_desk_and_its_unknown_fields() {
        let d = tempfile::tempdir().unwrap();
        // Existing desk.toml without members: keep [me] and unknown fields, add the member.
        std::fs::write(
            desk_path(d.path()),
            "version = 1\nquic_port = 50000\nfuture = \"x\"\n[me]\ndevice_id = \"8b57b09835e69178\"\nname = \"Renamed\"\n",
        )
        .unwrap();
        migrate_legacy(d.path(), Platform::Windows, "PC-Tim", &legacy_cfg()).unwrap();
        let t: toml::Table = std::fs::read_to_string(desk_path(d.path()))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(t["future"].as_str(), Some("x"));
        assert_eq!(t["me"]["name"].as_str(), Some("Renamed"));
        assert_eq!(t["quic_port"].as_integer(), Some(50000));
        assert_eq!(t["members"].as_array().unwrap().len(), 1);
        // A desk that already has a member is never touched.
        let before = std::fs::read_to_string(desk_path(d.path())).unwrap();
        let mut other = legacy_cfg();
        other.other_name = "second".into();
        assert!(matches!(
            migrate_legacy(d.path(), Platform::Windows, "PC-Tim", &other).unwrap(),
            Migrated::NotNeeded(_)
        ));
        assert_eq!(
            std::fs::read_to_string(desk_path(d.path())).unwrap(),
            before
        );
    }

    #[test]
    fn migration_skips_incomplete_old_setups_and_broken_files() {
        let d = tempfile::tempdir().unwrap();
        // No other computer / bad fingerprint / unknown own identity.
        let blank = Config::blank("PC-Tim", FP_A);
        assert!(matches!(
            migrate_legacy(d.path(), Platform::Windows, "PC-Tim", &blank).unwrap(),
            Migrated::NotNeeded(_)
        ));
        let mut bad = legacy_cfg();
        bad.other_fp = "abc".into();
        assert!(matches!(
            migrate_legacy(d.path(), Platform::Windows, "PC-Tim", &bad).unwrap(),
            Migrated::NotNeeded(_)
        ));
        let mut noid = legacy_cfg();
        noid.this_fp = String::new();
        assert!(matches!(
            migrate_legacy(d.path(), Platform::Windows, "PC-Tim", &noid).unwrap(),
            Migrated::NotNeeded(_)
        ));
        assert!(!desk_path(d.path()).exists());
        // A desk.toml that cannot be parsed is reported, not replaced.
        std::fs::write(desk_path(d.path()), "this is [ not toml").unwrap();
        assert!(migrate_legacy(d.path(), Platform::Windows, "PC-Tim", &legacy_cfg()).is_err());
        assert_eq!(
            std::fs::read_to_string(desk_path(d.path())).unwrap(),
            "this is [ not toml"
        );
    }

    #[test]
    fn migration_from_a_real_old_config_file() {
        let d = tempfile::tempdir().unwrap();
        let text = format!(
            "quic_port = 49200\n[machines.PC-Tim]\nos=\"windows\"\ncert_fingerprint=\"{FP_A}\"\n\
             [machines.linux-ai]\nos=\"linux\"\nip=\"192.168.50.45\"\ncert_fingerprint=\"{FP_B}\"\n\
             [layout]\nleft_of = {{ \"linux-ai\" = \"PC-Tim\" }}\n"
        );
        std::fs::write(config::config_path(d.path()), &text).unwrap();
        let cfg = config::load(d.path(), "PC-Tim").unwrap().unwrap();
        migrate_legacy(d.path(), Platform::Windows, "PC-Tim", &cfg).unwrap();
        let o = read_offline(d.path()).unwrap();
        assert_eq!(o.members.len(), 1);
        assert_eq!(o.members[0].side, Placement::Left);
        assert_eq!(o.members[0].last_addr, "192.168.50.45:49200");
    }
}
