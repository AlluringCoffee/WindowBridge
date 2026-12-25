//! `config.toml`: the control panel's own settings (`[ui]`) and `quic_port`.
//!
//! Older versions also wrote the engine's testbed format here (`[machines.*]`, `[layout]`). The
//! panel still READS those tables once, to migrate that setup into `desk.toml` (`desk.rs`), and
//! carries them along untouched when it saves, but it never writes them itself. Computers now
//! live in `desk.toml`, owned by the engine.

use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 49200;
pub const DEFAULT_MAX_MBPS: u32 = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Linux,
}

impl Platform {
    pub const fn current() -> Self {
        if cfg!(windows) {
            Platform::Windows
        } else {
            Platform::Linux
        }
    }
    pub const fn other(self) -> Self {
        match self {
            Platform::Windows => Platform::Linux,
            Platform::Linux => Platform::Windows,
        }
    }
    /// The `os` value used in `[machines.*]`.
    pub const fn os_name(self) -> &'static str {
        match self {
            Platform::Windows => "windows",
            Platform::Linux => "linux",
        }
    }
}

/// Which side of this computer the other one sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mods {
    pub win: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Default for Mods {
    fn default() -> Self {
        Mods {
            win: true,
            ctrl: false,
            alt: true,
            shift: true,
        }
    }
}

impl Mods {
    /// Engine syntax: `win+shift+alt` (default). At least one modifier is required.
    pub fn engine_string(&self) -> String {
        let mut v = Vec::new();
        if self.win {
            v.push("win");
        }
        if self.ctrl {
            v.push("ctrl");
        }
        if self.shift {
            v.push("shift");
        }
        if self.alt {
            v.push("alt");
        }
        v.join("+")
    }

    /// Plain words for the user: `Windows + Shift + Alt`.
    pub fn words(&self, p: Platform) -> String {
        let mut v = Vec::new();
        if self.win {
            v.push(if p == Platform::Windows {
                "Windows"
            } else {
                "Meta"
            });
        }
        if self.ctrl {
            v.push("Ctrl");
        }
        if self.shift {
            v.push("Shift");
        }
        if self.alt {
            v.push("Alt");
        }
        v.join(" + ")
    }

    pub fn parse(s: &str) -> Option<Mods> {
        let mut m = Mods {
            win: false,
            ctrl: false,
            alt: false,
            shift: false,
        };
        for part in s.split('+') {
            match part.trim().to_ascii_lowercase().as_str() {
                "win" | "super" | "meta" => m.win = true,
                "ctrl" | "control" => m.ctrl = true,
                "alt" => m.alt = true,
                "shift" => m.shift = true,
                _ => return None,
            }
        }
        m.any().then_some(m)
    }

    pub fn any(&self) -> bool {
        self.win || self.ctrl || self.alt || self.shift
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Hevc,
    H264,
}

impl Codec {
    pub fn arg(self) -> &'static str {
        match self {
            Codec::Hevc => "hevc",
            Codec::H264 => "h264",
        }
    }
}

/// "Game keys": when a teleported window gets real key presses instead of typed text
/// (`--raw-keys`). Windows side only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RawKeys {
    #[default]
    Auto,
    On,
    Off,
}

impl RawKeys {
    pub fn arg(self) -> &'static str {
        match self {
            RawKeys::Auto => "auto",
            RawKeys::On => "on",
            RawKeys::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<RawKeys> {
        match s {
            "auto" => Some(RawKeys::Auto),
            "on" => Some(RawKeys::On),
            "off" => Some(RawKeys::Off),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiSettings {
    pub hotkey: Mods,
    pub video: bool,
    pub codec: Codec,
    pub max_mbps: u32,
    pub autostart: bool,
    /// Software KVM: share this computer's mouse and keyboard with the other one (`--kvm`).
    /// Off by default: Barrier/Deskflow may still be running and two programs grabbing the same
    /// screen edge fight each other.
    pub share_input: bool,
    /// Share copied text between the computers (`--no-clipboard` when off). Only effective
    /// while `share_input` is on.
    pub share_clipboard: bool,
    /// v1.5: encrypted bidirectional audio bridge over QUIC datagrams (`--no-audio` when off).
    pub share_audio: bool,
    /// Optional preferred audio output device name (blank = Auto / System Default).
    pub audio_out: String,
    /// Optional preferred audio microphone device name (blank = Auto / System Default).
    pub audio_in: String,
    /// Game keys (`--raw-keys`, Windows agent only).
    pub raw_keys: RawKeys,
    /// The first-run wizard was finished (false until its last screen is reached).
    pub setup_done: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        UiSettings {
            hotkey: Mods::default(),
            video: true,
            codec: Codec::Hevc,
            max_mbps: DEFAULT_MAX_MBPS,
            autostart: false,
            share_input: false,
            share_clipboard: true,
            share_audio: true,
            audio_out: String::new(),
            audio_in: String::new(),
            raw_keys: RawKeys::Auto,
            setup_done: false,
        }
    }
}

/// Settings plus the legacy `[machines]`/`[layout]` values (`other_*`, `this_fp`), which are only
/// read for the migration to `desk.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub port: u16,
    pub this_name: String,
    pub this_fp: String,
    pub other_name: String,
    pub other_ip: String,
    pub other_fp: String,
    pub other_side: Side,
    pub ui: UiSettings,
}

impl Config {
    pub fn blank(this_name: &str, this_fp: &str) -> Config {
        Config {
            port: DEFAULT_PORT,
            this_name: this_name.to_string(),
            this_fp: this_fp.to_string(),
            other_name: String::new(),
            other_ip: String::new(),
            other_fp: String::new(),
            other_side: Side::Left,
            ui: UiSettings::default(),
        }
    }
}

// ---------------------------------------------------------------- paths

pub fn default_config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("WindowBridge")
}

pub fn config_path(dir: &Path) -> PathBuf {
    dir.join("config.toml")
}

pub fn logs_dir(dir: &Path) -> PathBuf {
    dir.join("logs")
}

// ---------------------------------------------------------------- validation

/// Lower-case a pasted fingerprint, dropping spaces and colons.
pub fn normalize_fp(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .collect::<String>()
        .to_ascii_lowercase()
}

pub fn is_fingerprint(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Inline validation messages for the Setup form; empty = valid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Problems {
    pub port: Option<String>,
    pub hotkey: Option<String>,
    pub mbps: Option<String>,
}

impl Problems {
    pub fn is_empty(&self) -> bool {
        self.port.is_none() && self.hotkey.is_none() && self.mbps.is_none()
    }
}

/// Validate the settings form. `port_text` is the raw port field.
pub fn validate(c: &Config, port_text: &str) -> Problems {
    let mut p = Problems::default();
    match port_text.trim().parse::<u16>() {
        Ok(v) if v >= 1024 => {}
        _ => p.port = Some("The port must be a number from 1024 to 65535.".into()),
    }
    if !c.ui.hotkey.any() {
        p.hotkey = Some("Choose at least one key for the shortcut.".into());
    }
    if !(8..=1000).contains(&c.ui.max_mbps) {
        p.mbps = Some("Choose a value from 8 to 1000.".into());
    }
    p
}

// ---------------------------------------------------------------- toml

/// Render the settings (`quic_port` and `[ui]`). The old `[machines]`/`[layout]` tables are not
/// written; [`save`] carries over any that are already in the file.
pub fn to_toml(c: &Config) -> String {
    use toml::Value;
    use toml::map::Map;
    let mut root = Map::new();
    root.insert("quic_port".into(), Value::Integer(c.port as i64));

    let mut ui = Map::new();
    ui.insert("hotkey".into(), Value::String(c.ui.hotkey.engine_string()));
    ui.insert("video".into(), Value::Boolean(c.ui.video));
    ui.insert("video_codec".into(), Value::String(c.ui.codec.arg().into()));
    ui.insert(
        "video_max_mbps".into(),
        Value::Integer(c.ui.max_mbps as i64),
    );
    ui.insert("autostart".into(), Value::Boolean(c.ui.autostart));
    ui.insert("share_input".into(), Value::Boolean(c.ui.share_input));
    ui.insert(
        "share_clipboard".into(),
        Value::Boolean(c.ui.share_clipboard),
    );
    ui.insert("share_audio".into(), Value::Boolean(c.ui.share_audio));
    if !c.ui.audio_out.trim().is_empty() {
        ui.insert(
            "audio_out".into(),
            Value::String(c.ui.audio_out.trim().into()),
        );
    }
    if !c.ui.audio_in.trim().is_empty() {
        ui.insert(
            "audio_in".into(),
            Value::String(c.ui.audio_in.trim().into()),
        );
    }
    ui.insert("raw_keys".into(), Value::String(c.ui.raw_keys.arg().into()));
    root.insert("ui".into(), Value::Table(ui));

    let body = toml::to_string(&Value::Table(root)).unwrap_or_default();
    format!(
        "# WindowBridge settings. Written by the WindowBridge control panel; edit it there.\n\
         # The engine reads quic_port, [machines] and [layout]; the control panel reads [ui].\n{body}"
    )
}

/// Parse a config; `me` is this computer's name (engine `device_name()`, case-insensitive).
pub fn from_toml(text: &str, me: &str) -> Result<Config, String> {
    let t: toml::Table = text.parse().map_err(|e| format!("config.toml: {e}"))?;
    let port = t
        .get("quic_port")
        .and_then(|v| v.as_integer())
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(DEFAULT_PORT);
    let mut c = Config::blank(me, "");
    c.port = port;
    // A settings file from before the wizard existed counts as set up.
    c.ui.setup_done = true;
    if let Some(machines) = t.get("machines").and_then(|m| m.as_table()) {
        for (name, m) in machines {
            let s = |k: &str| {
                m.get(k)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string()
            };
            if name.eq_ignore_ascii_case(me) {
                c.this_fp = normalize_fp(&s("cert_fingerprint"));
            } else if c.other_name.is_empty() {
                c.other_name = name.clone();
                c.other_ip = s("ip");
                c.other_fp = normalize_fp(&s("cert_fingerprint"));
            }
        }
    }
    // Same rule as the engine's `parse_layout`: `left_of = { a = b }` means a is left of b.
    if let Some(l) = t
        .get("layout")
        .and_then(|v| v.as_table())
        .and_then(|l| l.get("left_of"))
        .and_then(|v| v.as_table())
    {
        for (a, b) in l {
            let Some(b) = b.as_str() else { continue };
            if b.eq_ignore_ascii_case(me) && a.eq_ignore_ascii_case(&c.other_name) {
                c.other_side = Side::Left;
            } else if a.eq_ignore_ascii_case(me) && b.eq_ignore_ascii_case(&c.other_name) {
                c.other_side = Side::Right;
            }
        }
    }
    if let Some(u) = t.get("ui").and_then(|v| v.as_table()) {
        if let Some(m) = u
            .get("hotkey")
            .and_then(|v| v.as_str())
            .and_then(Mods::parse)
        {
            c.ui.hotkey = m;
        }
        if let Some(b) = u.get("video").and_then(|v| v.as_bool()) {
            c.ui.video = b;
        }
        match u.get("video_codec").and_then(|v| v.as_str()) {
            Some("h264") => c.ui.codec = Codec::H264,
            Some("hevc") => c.ui.codec = Codec::Hevc,
            _ => {}
        }
        if let Some(n) = u.get("video_max_mbps").and_then(|v| v.as_integer()) {
            c.ui.max_mbps = n.clamp(8, 1000) as u32;
        }
        if let Some(b) = u.get("autostart").and_then(|v| v.as_bool()) {
            c.ui.autostart = b;
        }
        if let Some(b) = u.get("share_input").and_then(|v| v.as_bool()) {
            c.ui.share_input = b;
        }
        if let Some(b) = u.get("share_clipboard").and_then(|v| v.as_bool()) {
            c.ui.share_clipboard = b;
        }
        if let Some(b) = u.get("share_audio").and_then(|v| v.as_bool()) {
            c.ui.share_audio = b;
        }
        if let Some(s) = u.get("audio_out").and_then(|v| v.as_str()) {
            c.ui.audio_out = s.trim().to_string();
        }
        if let Some(s) = u.get("audio_in").and_then(|v| v.as_str()) {
            c.ui.audio_in = s.trim().to_string();
        }
        if let Some(r) = u
            .get("raw_keys")
            .and_then(|v| v.as_str())
            .and_then(RawKeys::parse)
        {
            c.ui.raw_keys = r;
        }
        if let Some(b) = u.get("setup_done").and_then(|v| v.as_bool()) {
            c.ui.setup_done = b;
        }
    }
    Ok(c)
}

/// Load `config.toml` from `dir`; `Ok(None)` when it does not exist (first run).
pub fn load(dir: &Path, me: &str) -> Result<Option<Config>, String> {
    let p = config_path(dir);
    match std::fs::read_to_string(&p) {
        Ok(text) => from_toml(&text, me).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", p.display())),
    }
}

/// Write `config.toml` atomically (temp file + rename). Old `[machines]`/`[layout]` tables found
/// in the existing file are kept as they are, so the migration to `desk.toml` can still read them.
pub fn save(dir: &Path, c: &Config) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let p = config_path(dir);
    let mut body = to_toml(c);
    if let Ok(old) = std::fs::read_to_string(&p)
        && let Ok(old) = old.parse::<toml::Table>()
    {
        let mut keep = toml::Table::new();
        for k in ["machines", "layout"] {
            if let Some(v) = old.get(k) {
                keep.insert(k.into(), v.clone());
            }
        }
        if !keep.is_empty() {
            body.push_str(&toml::to_string(&keep).unwrap_or_default());
        }
    }
    let tmp = dir.join("config.toml.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &p)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP_A: &str = "8b57b09835e69178395c6156972e5b0118e91bd25f7c045b0ce5f9cb6c1e42c6";
    const FP_B: &str = "929980a51c0ea779218ce60205cf1e8affd5080e6c9044dc6fef3f3405d3ccc5";

    const OLD: &str = "quic_port = 49200
[machines.PC-Tim]
os=\"windows\"
ip=\"192.168.50.238\"
cert_fingerprint=\"8b57b09835e69178395c6156972e5b0118e91bd25f7c045b0ce5f9cb6c1e42c6\"
[machines.PC-Tim.display]
width=1
[machines.linux-ai]
os=\"linux\"
ip=\"192.168.50.45\"
cert_fingerprint=\"929980a51c0ea779218ce60205cf1e8affd5080e6c9044dc6fef3f3405d3ccc5\"
[layout]
left_of = { \"linux-ai\" = \"PC-Tim\" }
";

    fn custom() -> Config {
        let mut c = Config::blank("PC-Tim", FP_A);
        c.ui.hotkey = Mods {
            win: false,
            ctrl: true,
            alt: true,
            shift: false,
        };
        c.ui.codec = Codec::H264;
        c.ui.max_mbps = 40;
        c.ui.video = false;
        c.ui.autostart = true;
        c.ui.share_input = true;
        c.ui.raw_keys = RawKeys::Off;
        c.ui.share_clipboard = false;
        c.ui.setup_done = true;
        c.port = 50000;
        c
    }

    #[test]
    fn settings_round_trip_and_no_old_tables_are_written() {
        let c = custom();
        let text = to_toml(&c);
        let back = from_toml(&text, "PC-Tim").unwrap();
        assert_eq!(back.ui, c.ui);
        assert_eq!(back.port, 50000);
        let t: toml::Table = text.parse().unwrap();
        assert!(!t.contains_key("machines") && !t.contains_key("layout"));
        assert!(t["ui"].is_table());
        assert!(!text.contains("fingerprint"));
    }

    #[test]
    fn setup_done_defaults() {
        // No file at all: the wizard has not run.
        assert!(!Config::blank("x", "").ui.setup_done);
        // A file from before the wizard counts as set up; the key wins when present.
        assert!(from_toml(OLD, "PC-Tim").unwrap().ui.setup_done);
        assert!(
            !from_toml(
                "[ui]
setup_done = false
",
                "PC-Tim"
            )
            .unwrap()
            .ui
            .setup_done
        );
    }

    #[test]
    fn parses_the_old_testbed_for_the_migration() {
        let c = from_toml(OLD, "PC-Tim").unwrap();
        assert_eq!(c.other_name, "linux-ai");
        assert_eq!(c.other_ip, "192.168.50.45");
        assert_eq!(c.other_side, Side::Left);
        assert_eq!(c.this_fp, FP_A);
        assert_eq!(c.other_fp, FP_B);
        assert_eq!(c.ui.hotkey, Mods::default());
        let c = from_toml(OLD, "linux-ai").unwrap();
        assert_eq!(c.other_name, "PC-Tim");
        assert_eq!(c.other_side, Side::Right);
    }

    #[test]
    fn saving_keeps_the_old_tables_for_the_migration() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(config_path(d.path()), OLD).unwrap();
        save(d.path(), &custom()).unwrap();
        let text = std::fs::read_to_string(config_path(d.path())).unwrap();
        let t: toml::Table = text.parse().unwrap();
        assert!(t["machines"].as_table().unwrap().contains_key("linux-ai"));
        assert!(t["layout"]["left_of"].is_table());
        let back = load(d.path(), "PC-Tim").unwrap().unwrap();
        assert_eq!(back.other_name, "linux-ai");
        assert_eq!(back.ui, custom().ui);
        // Saving again does not duplicate anything.
        save(d.path(), &custom()).unwrap();
        let again: toml::Table = std::fs::read_to_string(config_path(d.path()))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(again.len(), t.len());
    }

    #[test]
    fn fresh_save_has_no_old_tables() {
        let d = tempfile::tempdir().unwrap();
        assert!(load(d.path(), "PC-Tim").unwrap().is_none());
        save(d.path(), &custom()).unwrap();
        let t: toml::Table = std::fs::read_to_string(config_path(d.path()))
            .unwrap()
            .parse()
            .unwrap();
        assert!(!t.contains_key("machines"));
        assert_eq!(load(d.path(), "PC-Tim").unwrap().unwrap().ui, custom().ui);
    }

    #[test]
    fn validation_messages() {
        let ok = custom();
        assert!(validate(&ok, "49200").is_empty());
        assert!(validate(&ok, "80").port.is_some());
        assert!(validate(&ok, "abc").port.is_some());
        let mut c = ok.clone();
        c.ui.hotkey = Mods {
            win: false,
            ctrl: false,
            alt: false,
            shift: false,
        };
        c.ui.max_mbps = 3;
        let p = validate(&c, "49200");
        assert!(p.hotkey.is_some() && p.mbps.is_some());
    }

    #[test]
    fn fingerprint_paste_is_normalised() {
        let spaced = format!(
            " {}:{} 
",
            FP_B[..32].to_uppercase(),
            &FP_B[32..]
        );
        assert_eq!(normalize_fp(&spaced), FP_B);
        assert!(is_fingerprint(FP_A) && !is_fingerprint("abc"));
    }

    #[test]
    fn hotkey_strings() {
        assert_eq!(Mods::default().engine_string(), "win+shift+alt");
        assert_eq!(Mods::parse("win+shift+alt"), Some(Mods::default()));
        assert_eq!(Mods::parse("ctrl+alt").unwrap().engine_string(), "ctrl+alt");
        assert!(Mods::parse("hyper").is_none());
        assert_eq!(
            Mods::default().words(Platform::Windows),
            "Windows + Shift + Alt"
        );
    }

    #[test]
    fn audio_settings_round_trip() {
        let mut c = Config::blank("A", "");
        c.ui.share_audio = false;
        c.ui.audio_out = "Headphones".into();
        c.ui.audio_in = "USB Mic".into();
        let t = to_toml(&c);
        let back = from_toml(&t, "A").unwrap();
        assert!(!back.ui.share_audio);
        assert_eq!(back.ui.audio_out, "Headphones");
        assert_eq!(back.ui.audio_in, "USB Mic");
    }
}
