//! "Check my setup": observed facts in, plain findings out. `evaluate` is pure and unit-tested;
//! `gather` (bottom) is the thin part that looks at the machine.

use crate::config::Platform;
use crate::engine::Ctx;
use crate::status::{AudioState, EngineStatus, KvmState};
use serde_json::{Value, json};
use std::path::Path;

/// The UDP port of the installer's firewall rule (`wb-setup` `plan.rs`: `UDP_PORT`).
pub const UDP_PORT: u16 = 49200;
/// The installer's rule name (`wb-setup` `plan.rs`: `FIREWALL_RULE`).
pub const FIREWALL_RULE: &str = "WindowBridge";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Bad,
}

impl Level {
    pub fn word(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warn => "attention",
            Level::Bad => "problem",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fix {
    /// Start the engine.
    StartEngine,
    /// Windows: add the firewall rule (asks for permission once).
    AddFirewall,
    /// Linux: a command for the person to run themselves.
    CopyCommand(String),
    /// Open the "add a computer" wizard.
    AddComputer,
}

impl Fix {
    pub fn label(&self) -> &'static str {
        match self {
            Fix::StartEngine => "Start it",
            Fix::AddFirewall => "Fix it",
            Fix::CopyCommand(_) => "Copy the command",
            Fix::AddComputer => "Add a computer",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub id: &'static str,
    pub level: Level,
    pub title: String,
    pub text: String,
    pub fix: Option<Fix>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinuxFw {
    #[cfg_attr(windows, allow(dead_code))]
    Firewalld,
    Ufw,
}

impl LinuxFw {
    /// The one line the person runs themselves (this program never runs `sudo`).
    pub fn command(self) -> String {
        match self {
            LinuxFw::Firewalld => format!(
                "sudo firewall-cmd --permanent --add-port={UDP_PORT}/udp --add-service=mdns && sudo firewall-cmd --reload"
            ),
            LinuxFw::Ufw => format!("sudo ufw allow {UDP_PORT}/udp && sudo ufw allow 5353/udp"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            LinuxFw::Firewalld => "firewalld",
            LinuxFw::Ufw => "ufw",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerFact {
    pub name: String,
    pub connected: bool,
    /// Seen on the network just now; `None` when discovery cannot tell.
    pub seen: Option<bool>,
}

/// Everything the checker needs to know, observed once.
#[derive(Clone, Debug)]
pub struct Facts {
    pub platform: Platform,
    pub engine_found: bool,
    pub engine_running: bool,
    /// Network discovery works (`status.desk.mdns`); `None` when the engine is not running.
    pub mdns: Option<bool>,
    /// Windows: is the firewall rule there? `None` = could not ask.
    pub firewall_rule: Option<bool>,
    /// Linux: an active firewall that may need a port opened.
    pub linux_firewall: Option<LinuxFw>,
    pub software_renderer: bool,
    pub share_input: bool,
    pub share_clipboard: bool,
    pub share_audio: bool,
    pub kvm: Option<KvmState>,
    pub audio: Option<AudioState>,
    pub peers: Vec<PeerFact>,
    /// Adverts that claimed to be a paired computer but were not (ignored by the engine).
    pub mismatches: u64,
}

impl Facts {
    pub fn blank(platform: Platform) -> Facts {
        Facts {
            platform,
            engine_found: true,
            engine_running: false,
            mdns: None,
            firewall_rule: None,
            linux_firewall: None,
            software_renderer: false,
            share_input: false,
            share_clipboard: false,
            share_audio: true,
            kvm: None,
            audio: None,
            peers: Vec::new(),
            mismatches: 0,
        }
    }
}

fn f(id: &'static str, level: Level, title: &str, text: impl Into<String>) -> Finding {
    Finding {
        id,
        level,
        title: title.into(),
        text: text.into(),
        fix: None,
    }
}

/// The installer's `netsh` parameters, word for word (`wb-setup/src/plan.rs`
/// `firewall_add_params`); a test compares them with that source.
pub fn firewall_add_params(engine_exe: &Path) -> String {
    format!(
        "advfirewall firewall add rule name=\"{FIREWALL_RULE}\" dir=in action=allow protocol=UDP \
         localport={UDP_PORT} program=\"{}\" profile=private",
        engine_exe.display()
    )
}

/// Turn facts into findings, most important first.
pub fn evaluate(x: &Facts) -> Vec<Finding> {
    let mut out = Vec::new();

    // Engine.
    if !x.engine_found {
        out.push(f(
            "engine",
            Level::Bad,
            "WindowBridge program",
            "The WindowBridge engine program was not found next to this window. Reinstall WindowBridge.",
        ));
    } else if x.engine_running {
        out.push(f(
            "engine",
            Level::Ok,
            "WindowBridge is running",
            "WindowBridge is running on this computer.",
        ));
    } else {
        let mut r = f(
            "engine",
            Level::Bad,
            "WindowBridge is not running",
            "WindowBridge is not running, so no other computer can connect.",
        );
        r.fix = Some(Fix::StartEngine);
        out.push(r);
    }

    // Graphics.
    if x.software_renderer {
        out.push(f(
            "graphics",
            Level::Bad,
            "Graphics",
            "The graphics driver is not working. Restart this computer.",
        ));
    }

    // Finding other computers.
    match x.mdns {
        Some(true) => out.push(f(
            "discovery",
            Level::Ok,
            "Finding other computers",
            "This computer can look for other computers on your network.",
        )),
        Some(false) => out.push(f(
            "discovery",
            Level::Warn,
            "Finding other computers",
            "This network does not let WindowBridge look for other computers. You can still pair by choosing \"Enter its address instead\" in the Add a computer steps.",
        )),
        None => {}
    }

    // Firewall.
    match x.platform {
        Platform::Windows => match x.firewall_rule {
            Some(true) => out.push(f(
                "firewall",
                Level::Ok,
                "Windows Firewall",
                "Windows Firewall lets other computers on your home network connect.",
            )),
            Some(false) => {
                let mut r = f(
                    "firewall",
                    Level::Warn,
                    "Windows Firewall",
                    "Windows Firewall may stop other computers from connecting. Fix it adds a permission for WindowBridge on your private network; Windows asks you to confirm once.",
                );
                r.fix = Some(Fix::AddFirewall);
                out.push(r);
            }
            None => {}
        },
        Platform::Linux => match x.linux_firewall {
            Some(_) if !x.peers.is_empty() && x.peers.iter().all(|p| p.connected) => out.push(f(
                "firewall",
                Level::Ok,
                "Firewall",
                "Firewall lets your paired computers connect.",
            )),
            Some(fw) => {
                let mut r = f(
                    "firewall",
                    Level::Warn,
                    "Firewall",
                    format!(
                        "A firewall ({}) is on and may stop other computers from connecting. Copy the line below, paste it in a terminal and press Enter (it asks for your password), then check again.",
                        fw.name()
                    ),
                );
                r.fix = Some(Fix::CopyCommand(fw.command()));
                out.push(r);
            }
            None => out.push(f(
                "firewall",
                Level::Ok,
                "Firewall",
                "No firewall that blocks WindowBridge was found.",
            )),
        },
    }

    // Mouse and keyboard sharing.
    if x.share_input
        && let Some(k) = x.kvm.as_ref().filter(|_| x.engine_running)
    {
        if k.paused || k.paused_by.is_some() {
            let text = match &k.paused_by {
                Some(n) => format!(
                    "Another mouse-sharing program ({n}) is running, so WindowBridge is not sharing the mouse and keyboard. Close it to use WindowBridge for this."
                ),
                None => "Another mouse-sharing program is running, so WindowBridge is not sharing the mouse and keyboard. Close it to use WindowBridge for this.".into(),
            };
            out.push(f("kvm", Level::Warn, "Mouse and keyboard", text));
        } else if k.failed && x.platform == Platform::Linux {
            let mut text = "This computer did not allow WindowBridge to use the mouse and keyboard. Turn \"Let the other computer control this mouse and keyboard\" off and on in Setup, restart WindowBridge, and press Allow when the system asks.".to_string();
            if x.share_clipboard {
                text.push_str(" Sharing copied text needs the same permission.");
            }
            out.push(f("kvm", Level::Bad, "Mouse and keyboard", text));
        } else if k.failed {
            out.push(f(
                "kvm",
                Level::Bad,
                "Mouse and keyboard",
                "WindowBridge could not start sharing the mouse and keyboard. Restart WindowBridge.",
            ));
        } else if let Some(w) = &k.warning {
            out.push(f(
                "kvm",
                Level::Warn,
                "Mouse and keyboard",
                format!("Sharing works, but note: {w}."),
            ));
        } else {
            out.push(f(
                "kvm",
                Level::Ok,
                "Mouse and keyboard",
                "Sharing the mouse and keyboard is ready.",
            ));
        }
    }

    // Encrypted LAN audio bridge.
    if x.share_audio
        && x.engine_running
        && let Some(a) = &x.audio
        && a.enabled
    {
        if a.peer_attached {
            let dev = if a.output_device.is_empty() {
                "active".to_string()
            } else {
                format!("ready on {}", a.output_device)
            };
            out.push(f(
                "audio",
                Level::Ok,
                "Encrypted LAN audio",
                format!("Encrypted audio bridge is {dev}."),
            ));
        } else if x.peers.iter().any(|p| p.connected) {
            out.push(f(
                "audio",
                Level::Warn,
                "Encrypted LAN audio",
                "Audio bridge is enabled, but the connected peer has not attached audio (check that both computers run WindowBridge 1.5+).",
            ));
        }
    }

    // Paired computers.
    if x.peers.is_empty() {
        let mut r = f(
            "peers",
            Level::Warn,
            "Other computers",
            "No other computer is paired yet.",
        );
        r.fix = Some(Fix::AddComputer);
        out.push(r);
    }
    for p in &x.peers {
        let title = p.name.clone();
        if p.connected {
            out.push(f(
                "peer",
                Level::Ok,
                &title,
                format!("{} is connected.", p.name),
            ));
        } else {
            let text = match p.seen {
                Some(true) => format!(
                    "{} is on your network but not connected. If it is running WindowBridge, check its firewall.",
                    p.name
                ),
                Some(false) => format!(
                    "{} was not found on your network. Is it switched on, with WindowBridge open?",
                    p.name
                ),
                None => format!("{} is not connected right now.", p.name),
            };
            out.push(f("peer", Level::Warn, &title, text));
        }
    }

    if x.mismatches > 0 {
        out.push(f(
            "impostor",
            Level::Warn,
            "Unknown computer",
            "A computer on your network is pretending to be one of yours. WindowBridge ignored it. If you did not expect this, check who is on your network.",
        ));
    }
    out
}

/// The worst level in the list (`Ok` for an empty list).
pub fn worst(findings: &[Finding]) -> Level {
    let mut w = Level::Ok;
    for x in findings {
        match x.level {
            Level::Bad => return Level::Bad,
            Level::Warn => w = Level::Warn,
            Level::Ok => {}
        }
    }
    w
}

pub fn findings_json(findings: &[Finding]) -> Value {
    let list: Vec<Value> = findings
        .iter()
        .map(|x| {
            json!({
                "id": x.id,
                "level": x.level.word(),
                "title": x.title,
                "text": x.text,
                "fix": x.fix.as_ref().map(Fix::label),
            })
        })
        .collect();
    json!({"ok": worst(findings) != Level::Bad, "worst": worst(findings).word(), "findings": list})
}

// ---------------------------------------------------------------- gathering (thin)

/// Does `text` show a software renderer? (`llvmpipe` is Mesa's CPU fallback.)
pub fn mentions_software_renderer(text: &str) -> bool {
    text.to_ascii_lowercase().contains("llvmpipe")
}

fn tail(path: &Path, max: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(max)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Look at the machine. Read-only: one `netsh show rule` (Windows) or two `systemctl is-active`
/// (Linux), a read of the end of the engine log, and the discovery table for "seen".
pub fn gather(
    ctx: &Ctx,
    st: &EngineStatus,
    members: &[crate::desk::Member],
    discovery: Option<&crate::desk::Discovery>,
    share_input: bool,
    share_clipboard: bool,
    share_audio: bool,
) -> Facts {
    let mut x = Facts::blank(ctx.platform);
    x.engine_found = ctx.engine.is_file() || !ctx.engine.is_absolute();
    x.engine_running = st.running;
    x.mdns = st
        .desk
        .as_ref()
        .and_then(|d| d.mdns_ok)
        .filter(|_| st.running);
    x.mismatches = st.desk.as_ref().map(|d| d.mismatches).unwrap_or(0);
    x.share_input = share_input;
    x.share_clipboard = share_clipboard;
    x.share_audio = share_audio;
    x.kvm = st.kvm.clone();
    x.audio = st.audio.clone();
    x.firewall_rule = match ctx.platform {
        Platform::Windows => crate::sys::windows_firewall_rule(),
        Platform::Linux => None,
    };
    if ctx.platform == Platform::Linux {
        x.linux_firewall = crate::sys::linux_firewall();
    }
    let raw = st.raw.as_ref().map(|v| v.to_string()).unwrap_or_default();
    x.software_renderer = mentions_software_renderer(&raw)
        || mentions_software_renderer(&tail(&ctx.engine_log(), 65_536));
    x.peers = members
        .iter()
        .map(|m| PeerFact {
            name: m.name.clone(),
            connected: m.connected,
            seen: discovery
                .filter(|d| d.mdns_ok)
                .map(|d| d.devices.iter().any(|f| f.device_id == m.device_id)),
        })
        .collect();
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy() -> Facts {
        let mut x = Facts::blank(Platform::Windows);
        x.engine_running = true;
        x.mdns = Some(true);
        x.firewall_rule = Some(true);
        x.peers = vec![PeerFact {
            name: "linux-ai".into(),
            connected: true,
            seen: Some(true),
        }];
        x
    }

    fn get<'a>(v: &'a [Finding], id: &str) -> &'a Finding {
        v.iter()
            .find(|x| x.id == id)
            .unwrap_or_else(|| panic!("no {id}"))
    }

    #[test]
    fn everything_fine_is_all_green() {
        let v = evaluate(&healthy());
        assert!(v.iter().all(|x| x.level == Level::Ok), "{v:#?}");
        assert_eq!(worst(&v), Level::Ok);
        assert!(v.iter().all(|x| x.fix.is_none()));
    }

    #[test]
    fn engine_not_running_offers_start() {
        let mut x = healthy();
        x.engine_running = false;
        x.mdns = None;
        let v = evaluate(&x);
        let e = get(&v, "engine");
        assert_eq!(e.level, Level::Bad);
        assert_eq!(e.fix, Some(Fix::StartEngine));
        assert!(v.iter().all(|f| f.id != "discovery"), "unknown, so silent");
        x.engine_found = false;
        let e = evaluate(&x);
        assert!(get(&e, "engine").fix.is_none(), "nothing to start");
    }

    #[test]
    fn discovery_unavailable_points_at_the_address() {
        let mut x = healthy();
        x.mdns = Some(false);
        let v = evaluate(&x);
        let d = get(&v, "discovery");
        assert_eq!(d.level, Level::Warn);
        assert!(d.text.contains("address"));
        assert!(!d.text.contains("mDNS"));
    }

    #[test]
    fn windows_firewall_missing_has_a_fix() {
        let mut x = healthy();
        x.firewall_rule = Some(false);
        let v = evaluate(&x);
        let w = get(&v, "firewall");
        assert_eq!(w.level, Level::Warn);
        assert_eq!(w.fix, Some(Fix::AddFirewall));
        assert!(w.text.contains("confirm once"));
        x.firewall_rule = None;
        assert!(evaluate(&x).iter().all(|f| f.id != "firewall"));
    }

    #[test]
    fn linux_firewall_gives_a_command_not_a_button_that_runs_sudo() {
        let mut x = healthy();
        x.platform = Platform::Linux;
        x.linux_firewall = Some(LinuxFw::Ufw);
        // When every paired peer is already connected, inbound UDP 49200 works through the firewall.
        assert_eq!(get(&evaluate(&x), "firewall").level, Level::Ok);

        // Unpaired or disconnected: warn with the copyable command.
        x.peers[0].connected = false;
        let v = evaluate(&x);
        let w = get(&v, "firewall");
        assert_eq!(w.level, Level::Warn);
        match &w.fix {
            Some(Fix::CopyCommand(c)) => {
                assert_eq!(c, "sudo ufw allow 49200/udp && sudo ufw allow 5353/udp");
                assert!(
                    !w.text.contains(c),
                    "the command is shown once, by the Fix block"
                );
            }
            other => panic!("{other:?}"),
        }
        x.linux_firewall = Some(LinuxFw::Firewalld);
        let v = evaluate(&x);
        match &get(&v, "firewall").fix {
            Some(Fix::CopyCommand(c)) => {
                assert!(c.contains("--add-port=49200/udp") && c.contains("--reload"))
            }
            other => panic!("{other:?}"),
        }
        x.linux_firewall = None;
        assert_eq!(get(&evaluate(&x), "firewall").level, Level::Ok);
    }

    #[test]
    fn software_graphics_is_red() {
        let mut x = healthy();
        x.software_renderer = true;
        let v = evaluate(&x);
        let g = get(&v, "graphics");
        assert_eq!(g.level, Level::Bad);
        assert_eq!(
            g.text,
            "The graphics driver is not working. Restart this computer."
        );
        assert_eq!(worst(&v), Level::Bad);
        assert!(mentions_software_renderer("renderer: llvmpipe (LLVM 17)"));
        assert!(mentions_software_renderer("LLVMPIPE"));
        assert!(!mentions_software_renderer("NVIDIA GeForce"));
    }

    #[test]
    fn other_mouse_sharing_software_names_the_program() {
        let mut x = healthy();
        x.share_input = true;
        x.kvm = Some(KvmState {
            enabled: true,
            paused: true,
            paused_by: Some("barrierc.exe".into()),
            ..KvmState::default()
        });
        let v = evaluate(&x);
        let k = get(&v, "kvm");
        assert_eq!(k.level, Level::Warn);
        assert!(k.text.contains("barrierc.exe"));
        // Not asked to share: no opinion.
        x.share_input = false;
        assert!(evaluate(&x).iter().all(|f| f.id != "kvm"));
    }

    #[test]
    fn linux_input_permission_problem() {
        let mut x = healthy();
        x.platform = Platform::Linux;
        x.share_input = true;
        x.share_clipboard = true;
        x.kvm = Some(KvmState {
            enabled: true,
            failed: true,
            ..KvmState::default()
        });
        let v = evaluate(&x);
        let k = get(&v, "kvm");
        assert_eq!(k.level, Level::Bad);
        assert!(k.text.contains("did not allow") && k.text.contains("copied text"));
        x.kvm = Some(KvmState {
            enabled: true,
            peer_ready: true,
            warning: Some("Barrier server is running".into()),
            ..KvmState::default()
        });
        let v = evaluate(&x);
        assert_eq!(get(&v, "kvm").level, Level::Warn);
        x.kvm = Some(KvmState {
            enabled: true,
            peer_ready: true,
            ..KvmState::default()
        });
        assert_eq!(get(&evaluate(&x), "kvm").level, Level::Ok);
    }

    #[test]
    fn each_paired_computer_is_judged() {
        let mut x = healthy();
        x.peers = vec![
            PeerFact {
                name: "a".into(),
                connected: false,
                seen: Some(true),
            },
            PeerFact {
                name: "b".into(),
                connected: false,
                seen: Some(false),
            },
            PeerFact {
                name: "c".into(),
                connected: false,
                seen: None,
            },
        ];
        let v = evaluate(&x);
        let peers: Vec<_> = v.iter().filter(|f| f.id == "peer").collect();
        assert_eq!(peers.len(), 3);
        assert!(peers[0].text.contains("on your network but not connected"));
        assert!(peers[1].text.contains("not found on your network"));
        assert!(peers[2].text.contains("not connected right now"));
        assert!(peers.iter().all(|p| p.level == Level::Warn));
        x.peers.clear();
        let v = evaluate(&x);
        assert_eq!(get(&v, "peers").fix, Some(Fix::AddComputer));
    }

    #[test]
    fn impostor_adverts_are_reported() {
        let mut x = healthy();
        x.mismatches = 2;
        assert_eq!(get(&evaluate(&x), "impostor").level, Level::Warn);
    }

    #[test]
    fn plain_language_only() {
        // Every sentence of every situation is free of the words the owner banned.
        let mut x = healthy();
        x.mdns = Some(false);
        x.firewall_rule = Some(false);
        x.software_renderer = true;
        x.mismatches = 1;
        x.share_input = true;
        x.kvm = Some(KvmState {
            enabled: true,
            paused: true,
            ..KvmState::default()
        });
        x.peers.push(PeerFact {
            name: "z".into(),
            connected: false,
            seen: Some(false),
        });
        for v in [evaluate(&x), evaluate(&Facts::blank(Platform::Linux))] {
            for fnd in v {
                for bad in ["fingerprint", "QUIC", "mDNS", "certificate"] {
                    assert!(
                        !fnd.text.contains(bad) && !fnd.title.contains(bad),
                        "{fnd:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn json_output() {
        let mut x = healthy();
        x.engine_running = false;
        let j = findings_json(&evaluate(&x));
        assert_eq!(j["ok"], false);
        assert_eq!(j["worst"], "problem");
        assert_eq!(j["findings"][0]["id"], "engine");
        assert_eq!(j["findings"][0]["fix"], "Start it");
    }

    /// The firewall text must be the installer's, not a look-alike.
    #[test]
    fn firewall_command_matches_the_installer_source() {
        let src = include_str!("../../wb-setup/src/plan.rs");
        assert!(src.contains("pub const FIREWALL_RULE: &str = \"WindowBridge\";"));
        assert!(src.contains("pub const UDP_PORT: u16 = 49200;"));
        for part in [
            "advfirewall firewall add rule name=\\\"{FIREWALL_RULE}\\\" dir=in action=allow protocol=UDP",
            "localport={UDP_PORT} program=\\\"{}\\\" profile=private",
        ] {
            assert!(src.contains(part), "installer text changed: {part}");
        }
        let p = firewall_add_params(Path::new("C:\\WB\\windowbridge.exe"));
        assert_eq!(
            p,
            "advfirewall firewall add rule name=\"WindowBridge\" dir=in action=allow protocol=UDP \
             localport=49200 program=\"C:\\WB\\windowbridge.exe\" profile=private"
        );
    }

    #[test]
    fn audio_doctor_reports_ok_and_warn() {
        let mut x = healthy();
        x.share_audio = true;
        x.audio = Some(AudioState {
            enabled: true,
            encrypted: true,
            peer_attached: true,
            output_device: "Speakers".into(),
            ..AudioState::default()
        });
        let fs = evaluate(&x);
        let a = fs.iter().find(|f| f.id == "audio").expect("audio finding");
        assert_eq!(a.level, Level::Ok);
        assert!(a.text.contains("Speakers"));

        x.audio.as_mut().unwrap().peer_attached = false;
        let fs2 = evaluate(&x);
        let a2 = fs2.iter().find(|f| f.id == "audio").expect("audio warn");
        assert_eq!(a2.level, Level::Warn);
    }
}
