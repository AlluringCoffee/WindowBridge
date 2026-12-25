//! Parsing of `windowbridge status` (one JSON object) for both platforms, and diagnostics
//! scrubbing.

use crate::desk::{DeskStatus, Member};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedWindow {
    pub lease_id: String,
    /// Window title (shown in the UI only; never logged or copied to diagnostics).
    pub title: String,
    pub process: String,
    pub peer: String,
    pub fps: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EngineStatus {
    pub running: bool,
    /// `"origin"` (Windows) or `"viewer"` (Linux) when running.
    pub role: String,
    /// Names of connected computers.
    pub peers: Vec<String>,
    pub windows: Vec<SharedWindow>,
    pub pid: Option<u64>,
    /// Last problem text when the engine is not running (for diagnostics only).
    pub error: Option<String>,
    /// The raw object (scrubbed before it is ever copied).
    pub raw: Option<Value>,
    /// Software KVM state (`status.kvm`), when the engine reports it.
    pub kvm: Option<KvmState>,
    /// Encrypted LAN audio bridge state (`status.audio`), when the engine reports it.
    pub audio: Option<AudioState>,
    /// `status.desk` (desk mode: this computer, discovery, pairing).
    pub desk: Option<DeskStatus>,
    /// Paired computers (`members`), filled in by the poller; empty until it has asked.
    pub members: Vec<Member>,
}

/// `status.kvm` of the engine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KvmState {
    pub enabled: bool,
    /// Windows: the other computer can take input; Linux: this computer can inject input.
    pub peer_ready: bool,
    /// The mouse and keyboard are on the other computer (Windows) / being controlled (Linux).
    pub remote: bool,
    /// The engine reported a problem starting it (Linux: portal refused or unavailable).
    pub failed: bool,
    /// Another mouse-sharing program is running: the sharing is paused (its exe name).
    pub paused_by: Option<String>,
    /// Paused for some reason, whatever it is.
    pub paused: bool,
    /// Informational note from the engine ("Barrier server is running").
    pub warning: Option<String>,
    /// Crossings refused because a program captured the mouse (running total).
    pub capture_refusals: u64,
    /// A refusal happened recently (set by the poller, not by the engine).
    pub capture_recent: bool,
}

/// `status.audio` of the engine (v1.5+).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioState {
    pub enabled: bool,
    pub encrypted: bool,
    pub peer_attached: bool,
    pub output_device: String,
    pub input_device: String,
    pub mic_active: bool,
    pub stream_live: bool,
    pub standby: bool,
    pub underruns: u64,
    pub packets_rx: u64,
    pub packets_tx: u64,
}

impl EngineStatus {
    pub fn stopped() -> Self {
        Self::default()
    }

    pub fn connected(&self) -> bool {
        self.running && !self.peers.is_empty()
    }

    /// The one status line about mouse and keyboard sharing; `None` when it is off. `release` is
    /// the key combination that brings the mouse back, in words (for example `Windows + Shift +
    /// Alt + End`).
    pub fn kvm_line(&self, linux: bool, release: &str) -> Option<String> {
        let k = self.kvm.as_ref().filter(|k| self.running && k.enabled)?;
        let text = if k.paused {
            match &k.paused_by {
                Some(n) => format!("paused: another mouse-sharing program is running ({n})"),
                None => "paused: another mouse-sharing program is running".to_string(),
            }
        } else if k.capture_recent {
            "not crossing: a program has captured the mouse".to_string()
        } else if k.failed && !k.peer_ready {
            "could not start (permission refused or not available)".to_string()
        } else if linux {
            if k.remote {
                "the other computer is controlling this one".into()
            } else if k.peer_ready {
                "ready, the other computer can control this one".into()
            } else {
                "waiting for permission".into()
            }
        } else if k.remote {
            format!("you are controlling the other computer (press {release} to come back)")
        } else if k.peer_ready {
            "ready, push the pointer through the screen edge".into()
        } else {
            "waiting for the other computer to allow it".into()
        };
        Some(format!("Mouse and keyboard sharing: {text}"))
    }

    /// A note about other mouse-sharing software that does not stop the sharing.
    pub fn kvm_warning(&self) -> Option<String> {
        let k = self.kvm.as_ref().filter(|k| self.running && k.enabled)?;
        k.warning.as_ref().map(|w| format!("Note: {w}."))
    }

    /// One-line summary of the encrypted LAN audio bridge; `None` when disabled or unreported.
    pub fn audio_line(&self, linux: bool) -> Option<String> {
        let a = self.audio.as_ref().filter(|a| self.running && a.enabled)?;
        let enc = if a.encrypted { "encrypted " } else { "" };
        let text = if !a.peer_attached {
            format!("{enc}LAN stream waiting for paired peer")
        } else if a.mic_active {
            if !a.output_device.is_empty() && !linux {
                format!(
                    "{enc}LAN audio active + mic streaming ({})",
                    a.output_device
                )
            } else {
                format!("{enc}LAN audio active + mic streaming")
            }
        } else if a.stream_live || (!linux && !a.output_device.is_empty()) {
            if a.output_device.is_empty() {
                format!("{enc}LAN audio ready")
            } else {
                format!("{enc}LAN audio ready ({})", a.output_device)
            }
        } else if a.standby {
            format!("{enc}LAN audio ready (idle standby)")
        } else {
            format!("{enc}LAN audio active")
        };
        Some(format!("Audio bridge: {text}"))
    }

    /// Big status line text.
    pub fn headline(&self, linux: bool) -> String {
        if !self.running {
            "Engine stopped".into()
        } else if let Some(p) = self.peers.first() {
            format!("Connected to {p}")
        } else if linux {
            "Running, waiting for the other computer".into()
        } else {
            "Running, not connected".into()
        }
    }
}

fn str_of(v: &Value, k: &str) -> String {
    v.get(k)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Parse one status reply. `None` stands for "no engine" (`ok` false or malformed).
pub fn parse(v: &Value) -> EngineStatus {
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        return EngineStatus {
            error: v.get("error").and_then(Value::as_str).map(str::to_string),
            audio: v.get("audio").filter(|a| a.is_object()).map(|a| {
                let b = |n: &str| a.get(n).and_then(Value::as_bool).unwrap_or(false);
                let u = |n: &str| a.get(n).and_then(Value::as_u64).unwrap_or(0);
                let s = |n: &str| {
                    a.get(n)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                let output_device = {
                    let w = s("output_device");
                    if w.is_empty() { s("capture_source") } else { w }
                };
                let input_device = {
                    let w = s("input_device");
                    if w.is_empty() { s("mic_source") } else { w }
                };
                AudioState {
                    enabled: b("enabled"),
                    encrypted: b("encrypted"),
                    peer_attached: b("peer_attached"),
                    output_device,
                    input_device,
                    mic_active: b("mic_active"),
                    stream_live: b("stream_live"),
                    standby: b("standby"),
                    underruns: u("underruns"),
                    packets_rx: u("packets_rx"),
                    packets_tx: u("packets_tx"),
                }
            }),
            ..EngineStatus::default()
        };
    }
    let mut s = EngineStatus {
        running: true,
        pid: v.get("agent_pid").and_then(Value::as_u64),
        raw: Some(v.clone()),
        desk: v
            .get("desk")
            .filter(|d| d.is_object())
            .map(DeskStatus::from_json),
        kvm: v.get("kvm").filter(|k| k.is_object()).map(|k| {
            let b = |n: &str| k.get(n).and_then(Value::as_bool).unwrap_or(false);
            KvmState {
                enabled: b("enabled"),
                peer_ready: b("peer_ready"),
                remote: b("remote"),
                failed: k.get("error").is_some_and(|e| !e.is_null()),
                paused: k
                    .get("paused")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty()),
                paused_by: k
                    .get("other_program")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                warning: k.get("warning").and_then(Value::as_str).map(str::to_string),
                capture_refusals: k
                    .get("capture_refusals")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                capture_recent: false,
            }
        }),
        audio: v.get("audio").filter(|a| a.is_object()).map(|a| {
            let b = |n: &str| a.get(n).and_then(Value::as_bool).unwrap_or(false);
            let u = |n: &str| a.get(n).and_then(Value::as_u64).unwrap_or(0);
            let s = |n: &str| {
                a.get(n)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let output_device = {
                let w = s("output_device");
                if w.is_empty() { s("capture_source") } else { w }
            };
            let input_device = {
                let w = s("input_device");
                if w.is_empty() { s("mic_source") } else { w }
            };
            AudioState {
                enabled: b("enabled"),
                encrypted: b("encrypted"),
                peer_attached: b("peer_attached"),
                output_device,
                input_device,
                mic_active: b("mic_active"),
                stream_live: b("stream_live"),
                standby: b("standby"),
                underruns: u("underruns"),
                packets_rx: u("packets_rx"),
                packets_tx: u("packets_tx"),
            }
        }),
        ..EngineStatus::default()
    };
    let add_peer = |peers: &mut Vec<String>, n: String| {
        if !n.is_empty() && !peers.iter().any(|p| p.eq_ignore_ascii_case(&n)) {
            peers.push(n);
        }
    };
    if v.get("role").and_then(Value::as_str) == Some("viewer") {
        // Linux viewer: sessions[] with state connected | lease | ended.
        s.role = "viewer".into();
        for sess in v
            .get("sessions")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let state = str_of(sess, "state");
            if state != "lease" && state != "connected" {
                continue;
            }
            add_peer(&mut s.peers, str_of(sess, "origin"));
            if state == "connected" && str_of(sess, "origin").is_empty() {
                add_peer(&mut s.peers, "the other computer".into());
            }
            if state == "lease" {
                s.windows.push(SharedWindow {
                    lease_id: str_of(sess, "lease_id"),
                    title: str_of(sess, "title"),
                    process: str_of(sess, "process"),
                    peer: str_of(sess, "origin"),
                    fps: sess.pointer("/stats/fps").and_then(Value::as_u64),
                });
            }
        }
        for l in v
            .get("outbound_leases")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            add_peer(&mut s.peers, str_of(l, "peer"));
            let lid = str_of(l, "lease_id");
            if !lid.is_empty() && !s.windows.iter().any(|w| w.lease_id == lid) {
                s.windows.push(SharedWindow {
                    lease_id: lid,
                    title: str_of(l, "title"),
                    process: str_of(l, "process"),
                    peer: str_of(l, "peer"),
                    fps: l.pointer("/stats/fps").and_then(Value::as_u64),
                });
            }
        }
    } else {
        // Windows origin: peers[] (one entry per connection) and leases[].
        s.role = "origin".into();
        for p in v
            .get("peers")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let viewer = p.get("viewer").and_then(Value::as_bool).unwrap_or(false);
            let retired = p.get("retired").and_then(Value::as_bool).unwrap_or(false);
            if viewer && !retired {
                add_peer(&mut s.peers, str_of(p, "name"));
            }
        }
        for l in v
            .get("leases")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let pid = l.get("pid").and_then(Value::as_u64);
            s.windows.push(SharedWindow {
                lease_id: str_of(l, "lease_id"),
                title: str_of(l, "title"),
                process: pid.map(|p| format!("process {p}")).unwrap_or_default(),
                peer: str_of(l, "peer"),
                fps: l.pointer("/stats/fps").and_then(Value::as_u64),
            });
        }
        for sess in v
            .pointer("/inbound_sessions/live")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let state = str_of(sess, "state");
            if state != "lease" && state != "connected" {
                continue;
            }
            add_peer(&mut s.peers, str_of(sess, "origin"));
            if state == "lease" {
                let lid = str_of(sess, "lease_id");
                if !lid.is_empty() && !s.windows.iter().any(|w| w.lease_id == lid) {
                    s.windows.push(SharedWindow {
                        lease_id: lid,
                        title: str_of(sess, "title"),
                        process: str_of(sess, "process"),
                        peer: str_of(sess, "origin"),
                        fps: sess.pointer("/stats/fps").and_then(Value::as_u64),
                    });
                }
            }
        }
    }
    s
}

/// Parse the last JSON object line of `text` (the engine also writes log lines on stderr, and
/// some replies are preceded by other output).
pub fn last_json(text: &str) -> Option<Value> {
    text.lines()
        .rev()
        .map(str::trim)
        .filter(|l| l.starts_with('{'))
        .find_map(|l| serde_json::from_str::<Value>(l).ok())
}

/// Keys that carry window titles or other free text from the other computer.
const SCRUB_KEYS: [&str; 9] = [
    "title",
    "caption",
    "badge",
    "history",
    "active_window",
    "app_id",
    "me",
    "config_dir",
    "fingerprint",
];

/// Copy of `v` with titles/captions (and whole `history`) removed, for diagnostics.
pub fn scrub(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter(|(k, _)| !SCRUB_KEYS.contains(&k.as_str()))
                .map(|(k, x)| (k.clone(), scrub(x)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(scrub).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn windows_sample() -> Value {
        json!({"agent_pid":11760,"dials":{"192.168.50.45:49200":"connected: 1 leased, 1 idle (max 4 leases)"},
          "hotkeys":{"Win+Alt+Shift+Left":"registered","Win+Alt+Shift+Right":"registered"},
          "layout":{"left":"linux-ai","right":null},
          "leases":[{"lease_id":"e58b1e2d33b038d3","hwnd":358353156,"pid":4242,"park":"AlphaGhost","peer_id":5,
                     "peer":"linux-ai","title":"World of Warcraft","via":"hotkey","seq":1,"stats":{"fps":28}}],
          "listen":"127.0.0.1:49200","ok":true,
          "peers":[{"label":"192.168.50.45:49200","lease":"e58b1e2d33b038d3","name":"linux-ai","peer_id":5,"pooled":false,"retired":false,"viewer":true},
                   {"label":"192.168.50.45:49200","lease":null,"name":"linux-ai","peer_id":6,"pooled":true,"retired":false,"viewer":true}]})
    }

    #[test]
    fn windows_idle_and_connected() {
        let idle = json!({"agent_pid":11760,"leases":[],"layout":{"left":"linux-ai","right":null},"ok":true,
            "peers":[{"label":"192.168.50.45:49200","lease":null,"name":"linux-ai","peer_id":5,"pooled":true,"retired":false,"viewer":true}]});
        let s = parse(&idle);
        assert!(s.running && s.connected());
        assert_eq!(s.headline(false), "Connected to linux-ai");
        assert!(s.windows.is_empty());
        let none = parse(&json!({"ok":true,"peers":[],"leases":[]}));
        assert_eq!(none.headline(false), "Running, not connected");
    }

    #[test]
    fn windows_with_lease() {
        let s = parse(&windows_sample());
        assert_eq!(s.peers, vec!["linux-ai"]);
        assert_eq!(s.windows.len(), 1);
        let w = &s.windows[0];
        assert_eq!(
            (w.lease_id.as_str(), w.peer.as_str(), w.fps),
            ("e58b1e2d33b038d3", "linux-ai", Some(28))
        );
        assert_eq!(w.title, "World of Warcraft");
    }

    #[test]
    fn linux_sessions() {
        let v = json!({"ok":true,"role":"viewer","agent_pid":57544,"listen":"0.0.0.0:49200","leases_live":1,
          "active_window":{"caption":"secret","pid":1,"resource_class":"x","is_pip":false},
          "history":[{"title":"old one","state":"ended"}],
          "hotkeys":["Meta+Alt+Shift+Left"],
          "sessions":[
            {"slot":1,"state":"lease","origin":"PC-Tim","process":"Wow.exe","title":"World of Warcraft","lease_id":"4a57e003e387fecc",
             "badge":"x","stats":{"fps":30,"decoder_backend":"nvdec","showing":"video"}},
            {"slot":2,"state":"ended","origin":"PC-Tim","process":"old.exe","title":"gone","lease_id":"aa"}]});
        let s = parse(&v);
        assert_eq!(s.role, "viewer");
        assert_eq!(s.peers, vec!["PC-Tim"]);
        assert_eq!(s.windows.len(), 1);
        assert_eq!(s.windows[0].process, "Wow.exe");
        assert_eq!(s.windows[0].fps, Some(30));
        assert_eq!(s.headline(true), "Connected to PC-Tim");
        let waiting = parse(&json!({"ok":true,"role":"viewer","sessions":[]}));
        assert_eq!(
            waiting.headline(true),
            "Running, waiting for the other computer"
        );
    }

    #[test]
    fn kvm_status_line() {
        let off = parse(&json!({"ok":true,"peers":[],"leases":[],
            "kvm":{"enabled":false,"peer_ready":false,"remote":false}}));
        assert_eq!(off.kvm_line(false, "X"), None);
        assert_eq!(
            parse(&json!({"ok":true,"peers":[]})).kvm_line(false, "X"),
            None
        );
        let mk = |ready, remote| {
            parse(&json!({"ok":true,"peers":[],"leases":[],
                "kvm":{"enabled":true,"peer_ready":ready,"remote":remote}}))
        };
        let w = mk(false, false).kvm_line(false, "Win + End").unwrap();
        assert!(w.starts_with("Mouse and keyboard sharing: waiting"), "{w}");
        assert!(
            mk(true, false)
                .kvm_line(false, "Win + End")
                .unwrap()
                .contains("ready")
        );
        let r = mk(true, true).kvm_line(false, "Win + End").unwrap();
        assert!(
            r.contains("controlling the other computer") && r.contains("Win + End"),
            "{r}"
        );
        assert!(
            mk(true, true)
                .kvm_line(true, "")
                .unwrap()
                .contains("controlling this one")
        );
        assert!(
            mk(false, false)
                .kvm_line(true, "")
                .unwrap()
                .contains("waiting for permission")
        );
        let bad = parse(&json!({"ok":true,"role":"viewer","sessions":[],
            "kvm":{"enabled":true,"peer_ready":false,"remote":false,"error":"portal refused"}}));
        let l = bad.kvm_line(true, "").unwrap();
        assert!(l.contains("could not start"), "{l}");
        assert!(
            !l.contains("portal refused"),
            "raw error text stays out of the line"
        );
    }

    #[test]
    fn kvm_status_line_pause_capture_and_warning() {
        let st = parse(&json!({"ok":true,"peers":[],"leases":[],
            "kvm":{"enabled":true,"peer_ready":true,"remote":false,
                   "paused":["other_kvm"],"other_program":"barrierc.exe",
                   "warning":"Barrier server is running","capture_refusals":0}}));
        let l = st.kvm_line(false, "X").unwrap();
        assert_eq!(
            l,
            "Mouse and keyboard sharing: paused: another mouse-sharing program is running (barrierc.exe)"
        );
        assert_eq!(
            st.kvm_warning().as_deref(),
            Some("Note: Barrier server is running.")
        );
        let mut cap = parse(&json!({"ok":true,"peers":[],"leases":[],
            "kvm":{"enabled":true,"peer_ready":true,"remote":false,
                   "paused":[],"warning":null,"capture_refusals":3}}));
        assert!(cap.kvm_line(false, "X").unwrap().contains("ready"));
        assert_eq!(cap.kvm_warning(), None);
        cap.kvm.as_mut().unwrap().capture_recent = true;
        assert!(
            cap.kvm_line(false, "X")
                .unwrap()
                .contains("not crossing: a program has captured the mouse")
        );
    }

    #[test]
    fn status_desk_block() {
        let st = parse(&json!({"ok":true,"peers":[],"leases":[],
            "desk":{"mode":"desk","config_dir":"C:/x","me":{"device_id":"3f9a0c1d2e4b5a69","name":"PC-Tim",
            "os":"windows","fingerprint":"ff","quic_port":49200},"members":1,"mdns":"unavailable",
            "pairing":"idle","fingerprint_mismatches":2}}));
        let d = st.desk.unwrap();
        assert!(d.desk_mode);
        assert_eq!(d.mdns_ok, Some(false));
        assert_eq!(d.mismatches, 2);
        assert!(parse(&json!({"ok":true})).desk.is_none());
    }

    #[test]
    fn stopped_and_errors() {
        let s = parse(&json!({"ok":false,"error":"no agent"}));
        assert!(!s.running);
        assert_eq!(s.headline(false), "Engine stopped");
        assert_eq!(s.error.as_deref(), Some("no agent"));
        assert!(!parse(&json!("garbage")).running);
    }

    #[test]
    fn scrub_removes_titles() {
        let v = json!({"leases":[{"title":"Bank","lease_id":"a"}],"history":[{"title":"x"}],
            "active_window":{"caption":"c"},"sessions":[{"title":"t","badge":"b","process":"p.exe"}]});
        let out = scrub(&v).to_string();
        for bad in [
            "Bank",
            "caption",
            "\"t\"",
            "badge",
            "history",
            "active_window",
            "title",
        ] {
            assert!(!out.contains(bad), "{bad} leaked: {out}");
        }
        assert!(out.contains("p.exe") && out.contains("lease_id"));
    }

    #[test]
    fn last_json_skips_noise() {
        let t = "INFO something\n{\"ok\":false}\nnoise\n{\"ok\":true,\"x\":1}\ntrailing";
        assert_eq!(last_json(t).unwrap()["x"], 1);
        assert!(last_json("nothing here").is_none());
    }

    #[test]
    fn parses_linux_outbound_and_windows_inbound_and_scrubs_titles() {
        let lin = json!({
            "ok": true,
            "role": "viewer",
            "sessions": [],
            "outbound_leases": [
                {"lease_id": "abc123", "title": "SecretDoc", "process": "gedit", "peer": "PC-Tim"}
            ]
        });
        let s_lin = parse(&lin);
        assert_eq!(s_lin.peers, vec!["PC-Tim"]);
        assert_eq!(s_lin.windows.len(), 1);
        assert_eq!(s_lin.windows[0].title, "SecretDoc");
        assert_eq!(s_lin.windows[0].process, "gedit");
        assert!(!scrub(&lin).to_string().contains("SecretDoc"));

        let win = json!({
            "ok": true,
            "peers": [],
            "leases": [],
            "inbound_sessions": {
                "live": [
                    {"state": "lease", "lease_id": "def456", "title": "LinTerm", "process": "xfce4-terminal", "origin": "linux-ai", "stats": {"fps": 60}}
                ]
            }
        });
        let s_win = parse(&win);
        assert_eq!(s_win.peers, vec!["linux-ai"]);
        assert_eq!(s_win.windows.len(), 1);
        assert_eq!(s_win.windows[0].title, "LinTerm");
        assert_eq!(s_win.windows[0].fps, Some(60));
        assert!(!scrub(&win).to_string().contains("LinTerm"));
    }

    #[test]
    fn audio_status_parses_and_formats() {
        let v = json!({
            "ok": true,
            "peers": [],
            "audio": {
                "enabled": true,
                "encrypted": true,
                "peer_attached": true,
                "output_device": "Speakers",
                "input_device": "Mic",
                "mic_active": true,
                "stream_live": true,
                "packets_rx": 100,
                "packets_tx": 50
            }
        });
        let st = parse(&v);
        let a = st.audio.as_ref().expect("audio parsed");
        assert!(a.enabled && a.encrypted && a.peer_attached && a.mic_active);
        let line = st.audio_line(false).expect("audio line");
        assert!(
            line.contains("encrypted")
                && line.contains("mic streaming")
                && line.contains("Speakers")
        );
    }
}
