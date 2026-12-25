//! The control panel window: navigation menu, the pages and the first-run wizard.
//!
//! `app/setup.rs` draws Setup, `app/wizard_ui.rs` the wizard, `app/check.rs` "Check my setup".
//! The pure rules live in `wizard.rs`, `checker.rs` and `desk.rs`.

mod check;
mod setup;
mod wizard_ui;

use crate::autostart::Autostart;
use crate::checker::{self, Finding};
use crate::config::{self, Codec, Config, Mods, Platform, RawKeys};
use crate::desk::{self, Discovery, Fail, Found, Me, Member, PairStatus, PinShown, Placement};
use crate::engine::{self, Ctx};
use crate::status::{self, EngineStatus, SharedWindow};
use crate::sys::WinEntry;
use crate::wizard::{Phase, Step, Wizard};
use crate::{md, sys, theme};
use egui::{Color32, RichText, Vec2};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const INSTRUCTIONS: &str = include_str!("../assets/instructions.md");
const DEMO_FP_A: &str = "8b57b09835e69178395c6156972e5b0118e91bd25f7c045b0ce5f9cb6c1e42c6";
const DEMO_FP_B: &str = "929980a51c0ea779218ce60205cf1e8affd5080e6c9044dc6fef3f3405d3ccc5";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Home,
    Send,
    Setup,
    Check,
    Instructions,
    Help,
}

impl Page {
    pub const ALL: [Page; 6] = [
        Page::Home,
        Page::Send,
        Page::Setup,
        Page::Check,
        Page::Instructions,
        Page::Help,
    ];
    pub fn title(self) -> &'static str {
        match self {
            Page::Home => "Home",
            Page::Send => "Send a window",
            Page::Setup => "Setup",
            Page::Check => "Check my setup",
            Page::Instructions => "Instructions",
            Page::Help => "Help & recovery",
        }
    }
}

/// Results coming back from background threads.
enum Msg {
    Done {
        ok: bool,
        text: String,
    },
    Windows(Vec<WinEntry>),
    Fingerprint(Result<String, String>),
    /// First look at the machine: carried-over setup, paired computers, engine mode.
    Startup {
        offline: Option<desk::OfflineDesk>,
        members: Vec<Member>,
        running: bool,
        desk_mode: bool,
        migrated: Option<String>,
    },
    Discovery(Result<Discovery, Fail>),
    PinShown(Result<PinShown, Fail>),
    PairStatus(Result<PairStatus, Fail>),
    Joined(Result<Member, Fail>),
    NameSaved(Result<Me, Fail>),
    Renamed(Result<Me, Fail>),
    SideSaved(Result<(), Fail>),
    SideChanged(Result<(), Fail>),
    Forgot(Result<(), Fail>),
    Checks(Vec<Finding>),
    /// The wizard's Share step saved the settings (and restarted the engine if needed).
    ShareSaved(Result<(), String>),
    /// Phase 3: 2D screen map + hotkeys loaded from the running engine.
    MapLoaded(Result<serde_json::Value, Fail>),
    MapSaved(Result<(), Fail>),
    HotkeysSaved(Result<(), Fail>),
    /// A fire-and-forget call finished.
    Nothing,
}

/// Setup form state (text fields as typed).
#[derive(Clone, PartialEq)]
struct Form {
    port: String,
    mods: Mods,
    video: bool,
    codec: Codec,
    mbps: u32,
    autostart: bool,
    share_input: bool,
    share_clipboard: bool,
    share_audio: bool,
    audio_out: String,
    audio_in: String,
    raw_keys: RawKeys,
}

impl Form {
    fn from_config(c: &Config, autostart: bool) -> Form {
        Form {
            port: c.port.to_string(),
            mods: c.ui.hotkey,
            video: c.ui.video,
            codec: c.ui.codec,
            mbps: c.ui.max_mbps,
            autostart,
            share_input: c.ui.share_input,
            share_clipboard: c.ui.share_clipboard,
            share_audio: c.ui.share_audio,
            audio_out: c.ui.audio_out.clone(),
            audio_in: c.ui.audio_in.clone(),
            raw_keys: c.ui.raw_keys,
        }
    }

    fn to_config(&self, this_name: &str, this_fp: &str, setup_done: bool) -> Config {
        let mut c = Config::blank(this_name, this_fp);
        c.port = self.port.trim().parse().unwrap_or(config::DEFAULT_PORT);
        c.ui.hotkey = self.mods;
        c.ui.video = self.video;
        c.ui.codec = self.codec;
        c.ui.max_mbps = self.mbps;
        c.ui.autostart = self.autostart;
        c.ui.share_input = self.share_input;
        c.ui.share_clipboard = self.share_clipboard;
        c.ui.share_audio = self.share_audio;
        c.ui.audio_out = self.audio_out.trim().to_string();
        c.ui.audio_in = self.audio_in.trim().to_string();
        c.ui.raw_keys = self.raw_keys;
        c.ui.setup_done = setup_done;
        c
    }
}

/// What a screenshot shows.
enum Shot {
    Page(Page),
    SetupAdvanced,
    Wizard(Box<Wizard>),
    CheckProblems,
}

/// Screenshot mode: render each screen to a PNG, then exit. No side effects.
pub struct Shots {
    dir: PathBuf,
    targets: Vec<(String, Shot)>,
    idx: usize,
    wait: u32,
    requested: bool,
    done: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
}

impl Shots {
    pub fn new(dir: PathBuf) -> Shots {
        Shots {
            dir,
            targets: Vec::new(),
            idx: 0,
            wait: 0,
            requested: false,
            done: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
        }
    }
}

pub static SHOT_FAILED: AtomicBool = AtomicBool::new(false);

pub struct App {
    ctx: Ctx,
    page: Page,
    platform: Platform,
    this_name: String,
    this_fp: Option<String>,
    cfg: Option<Config>,
    config_error: Option<String>,
    status: Arc<Mutex<Arc<EngineStatus>>>,
    kick: Arc<(Mutex<bool>, std::sync::Condvar)>,
    form: Form,
    saved_attempt: bool,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    busy: Option<&'static str>,
    notice: Option<(String, bool)>,
    windows: Vec<WinEntry>,
    windows_loading: bool,
    autostart: Arc<dyn Autostart + Send + Sync>,
    dry: bool,
    shots: Option<Shots>,
    autostart_launch: bool,
    started_once: bool,
    // ---- tray
    tray: Option<crate::tray::Tray>,
    tray_hosted: bool,
    /// Whether the main viewport is currently visible (false while hidden in the Windows tray).
    /// Background pollers skip `request_repaint()` while hidden so `egui-wgpu` never allocates
    /// staging buffers during display sleep/DPI resets or heavy GPU workloads.
    visible: Arc<AtomicBool>,
    quitting: bool,
    tray_notice: bool,
    tray_tip: String,
    // ---- computers
    /// `desk.toml` read without the engine (while it is not running).
    offline: Option<desk::OfflineDesk>,
    /// Pretend data for `--screenshot`.
    demo_members: Vec<Member>,
    demo_me: Option<Me>,
    /// An engine from the old hand-made setup is running.
    testbed_running: bool,
    // ---- Setup page
    name_edit: String,
    name_dirty: bool,
    adv_open: bool,
    forget_ask: Option<String>,
    map_ed: setup::MapEditor,
    // ---- wizard
    wiz: Option<Wizard>,
    wiz_open: bool,
    wiz_busy: Option<&'static str>,
    wiz_msg: Option<String>,
    found: Option<Discovery>,
    discover_inflight: bool,
    last_discover: Instant,
    status_inflight: bool,
    last_pair_poll: Instant,
    last_tick: Instant,
    share_before: (bool, bool, bool),
    // ---- checker
    checks: Option<Vec<Finding>>,
    checks_running: bool,
    checks_asked: bool,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        ctx: Ctx,
        autostart: Arc<dyn Autostart + Send + Sync>,
        shots: Option<Shots>,
        autostart_launch: bool,
        tray_hosted: bool,
    ) -> App {
        theme::apply(&cc.egui_ctx);
        let platform = ctx.platform;
        let dry = shots.is_some();
        let this_name = sys::device_name();
        let (cfg, config_error) = match config::load(&ctx.config_dir, &this_name) {
            Ok(c) => (c, None),
            Err(e) => (None, Some(e)),
        };
        let form = match &cfg {
            Some(c) => Form::from_config(
                c,
                if dry {
                    c.ui.autostart
                } else {
                    autostart.is_enabled()
                },
            ),
            None => Form::from_config(&Config::blank(&this_name, ""), false),
        };
        let (tx, rx) = channel();
        let status = Arc::new(Mutex::new(Arc::new(EngineStatus::stopped())));
        let kick = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let share_before = (form.share_input, form.share_clipboard, form.share_audio);
        let mut app = App {
            ctx,
            page: Page::Home,
            platform,
            name_edit: this_name.clone(),
            this_name,
            this_fp: None,
            cfg,
            config_error,
            status,
            kick,
            form,
            saved_attempt: false,
            tx,
            rx,
            busy: None,
            notice: None,
            windows: Vec::new(),
            windows_loading: false,
            autostart,
            dry,
            shots,
            autostart_launch,
            started_once: false,
            tray: if dry || tray_hosted {
                None
            } else {
                crate::tray::Tray::start(cc.egui_ctx.clone(), theme::icon_rgba())
            },
            tray_hosted,
            visible: Arc::new(AtomicBool::new(true)),
            quitting: false,
            tray_notice: false,
            tray_tip: String::new(),
            offline: None,
            demo_members: Vec::new(),
            demo_me: None,
            testbed_running: false,
            name_dirty: false,
            adv_open: false,
            forget_ask: None,
            map_ed: setup::MapEditor::default(),
            wiz: None,
            wiz_open: false,
            wiz_busy: None,
            wiz_msg: None,
            found: None,
            discover_inflight: false,
            last_discover: Instant::now() - Duration::from_secs(10),
            status_inflight: false,
            last_pair_poll: Instant::now(),
            last_tick: Instant::now(),
            share_before,
            checks: None,
            checks_running: false,
            checks_asked: false,
        };
        if dry {
            app.load_demo();
        } else {
            app.spawn_poller(cc.egui_ctx.clone());
            app.spawn_fingerprint(cc.egui_ctx.clone());
            app.spawn_startup(cc.egui_ctx.clone());
            app.refresh_windows(&cc.egui_ctx);
        }
        app
    }

    /// Preview data for screenshots (never used outside `--screenshot`).
    fn load_demo(&mut self) {
        self.this_fp = Some(DEMO_FP_A.to_string());
        self.this_name = "PC-Tim".into();
        self.name_edit = "PC-Tim".into();
        let (other_os, other_name) = if self.platform == Platform::Windows {
            ("linux", "linux-ai")
        } else {
            ("windows", "PC-Tim")
        };
        self.demo_me = Some(Me {
            device_id: "8b57b09835e69178".into(),
            name: if self.platform == Platform::Windows {
                "PC-Tim".into()
            } else {
                "linux-ai".into()
            },
            os: self.platform.os_name().into(),
            fingerprint: DEMO_FP_A.into(),
            quic_port: 49200,
        });
        self.demo_members = vec![
            Member {
                device_id: "929980a51c0ea779".into(),
                name: other_name.into(),
                os: other_os.into(),
                fingerprint: DEMO_FP_B.into(),
                last_addr: "192.168.50.45:49200".into(),
                side: Placement::Left,
                connected: true,
            },
            Member {
                device_id: "5d02c3e1a47b9f60".into(),
                name: "Studio-PC".into(),
                os: "windows".into(),
                fingerprint: DEMO_FP_B.replace('9', "5"),
                last_addr: "192.168.50.77:49200".into(),
                side: Placement::Right,
                connected: false,
            },
        ];
        self.found = Some(self.demo_discovery());
        let w = |id: &str, t: &str, p: &str, fps| SharedWindow {
            lease_id: id.into(),
            title: t.into(),
            process: p.into(),
            peer: "linux-ai".into(),
            fps,
        };
        let st = EngineStatus {
            running: true,
            role: if self.platform == Platform::Windows {
                "origin"
            } else {
                "viewer"
            }
            .into(),
            peers: vec![other_name.to_string()],
            windows: vec![
                w("a1", "Quarterly report - Notes", "notes.exe", Some(30)),
                w("b2", "Music player", "player.exe", None),
            ],
            members: self.demo_members.clone(),
            ..EngineStatus::default()
        };
        *self.status.lock().unwrap() = Arc::new(st);
        self.windows = vec![
            WinEntry {
                pid: 1,
                title: "Quarterly report - Notes".into(),
                exe: "notes.exe".into(),
            },
            WinEntry {
                pid: 2,
                title: "Music player".into(),
                exe: "player.exe".into(),
            },
            WinEntry {
                pid: 3,
                title: "Photo viewer".into(),
                exe: "viewer.exe".into(),
            },
        ];
        self.cfg = Some(Config::blank(&self.this_name, DEMO_FP_A));
        self.checks = Some(checker::evaluate(&self.demo_facts(false)));
        // The list of screenshots.
        let mut targets: Vec<(String, Shot)> = vec![
            ("home".into(), Shot::Page(Page::Home)),
            ("send".into(), Shot::Page(Page::Send)),
            ("setup".into(), Shot::Page(Page::Setup)),
            ("setup-advanced".into(), Shot::SetupAdvanced),
            ("check".into(), Shot::Page(Page::Check)),
            ("check-problems".into(), Shot::CheckProblems),
            ("instructions".into(), Shot::Page(Page::Instructions)),
            ("help".into(), Shot::Page(Page::Help)),
        ];
        targets.extend(self.wizard_shots());
        if let Some(s) = self.shots.as_mut() {
            s.targets = targets;
        }
    }

    fn demo_discovery(&self) -> Discovery {
        let (other_os, other_name) = if self.platform == Platform::Windows {
            ("linux", "linux-ai")
        } else {
            ("windows", "PC-Tim")
        };
        Discovery {
            mdns_ok: true,
            mismatches: 0,
            devices: vec![
                Found {
                    device_id: "929980a51c0ea779".into(),
                    name: other_name.into(),
                    os: other_os.into(),
                    addrs: vec!["192.168.50.45:49200".into()],
                    paired: true,
                    age_ms: 900,
                },
                Found {
                    device_id: "c1f37a90be24d815".into(),
                    name: "Living-room-PC".into(),
                    os: "windows".into(),
                    addrs: vec!["192.168.50.61:49200".into()],
                    paired: false,
                    age_ms: 1400,
                },
                Found {
                    device_id: "77e0a3d95c1b2f48".into(),
                    name: "ubuntu-laptop".into(),
                    os: "linux".into(),
                    addrs: vec!["192.168.50.62:49200".into()],
                    paired: false,
                    age_ms: 2100,
                },
            ],
        }
    }

    /// Fake facts for the Checker screenshots.
    fn demo_facts(&self, problems: bool) -> checker::Facts {
        use checker::{Facts, LinuxFw, PeerFact};
        let mut x = Facts::blank(self.platform);
        x.engine_running = !problems;
        x.mdns = if problems { None } else { Some(true) };
        if self.platform == Platform::Windows {
            x.firewall_rule = Some(false);
        } else {
            x.linux_firewall = Some(LinuxFw::Ufw);
        }
        x.software_renderer = problems;
        x.share_input = true;
        x.kvm = Some(crate::status::KvmState {
            enabled: true,
            paused: !problems,
            paused_by: Some("barrierc.exe".into()),
            ..crate::status::KvmState::default()
        });
        x.peers = self
            .demo_members
            .iter()
            .map(|m| PeerFact {
                name: m.name.clone(),
                connected: m.connected && !problems,
                seen: if problems { None } else { Some(m.connected) },
            })
            .collect();
        x
    }

    fn spawn_poller(&self, egui_ctx: egui::Context) {
        let ctx = self.ctx.clone();
        let status = self.status.clone();
        let kick = self.kick.clone();
        let visible = self.visible.clone();
        std::thread::spawn(move || {
            // A refusal "recently" = the engine's total grew within the last 10 s.
            let mut seen: Option<u64> = None;
            let mut last_refusal: Option<std::time::Instant> = None;
            loop {
                let mut st = engine::poll_status_full(&ctx);
                if let Some(k) = st.kvm.as_mut() {
                    if seen.is_some_and(|n| k.capture_refusals > n) {
                        last_refusal = Some(std::time::Instant::now());
                    }
                    seen = Some(k.capture_refusals);
                    k.capture_recent =
                        last_refusal.is_some_and(|t| t.elapsed() < Duration::from_secs(10));
                }
                let s = Arc::new(st);
                let changed = {
                    let mut g = status.lock().unwrap();
                    let changed = **g != *s;
                    *g = s;
                    changed
                };
                if changed && visible.load(Ordering::Relaxed) {
                    egui_ctx.request_repaint();
                }
                let wait = if visible.load(Ordering::Relaxed) {
                    Duration::from_secs(2)
                } else {
                    Duration::from_secs(15)
                };
                let (mut g, _) = kick
                    .1
                    .wait_timeout_while(kick.0.lock().unwrap(), wait, |k| !*k)
                    .unwrap();
                *g = false;
            }
        });
    }

    fn spawn_fingerprint(&self, egui_ctx: egui::Context) {
        let ctx = self.ctx.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let r = engine::identity(&ctx);
            let _ = tx.send(Msg::Fingerprint(r));
            egui_ctx.request_repaint();
        });
    }

    /// First look: carry an old hand-made setup over (only when the engine is not running), read
    /// `desk.toml`, and find out whether an engine from the old setup is still running.
    fn spawn_startup(&self, egui_ctx: egui::Context) {
        let ctx = self.ctx.clone();
        let tx = self.tx.clone();
        let me = self.this_name.clone();
        std::thread::spawn(move || {
            let st = engine::poll_status_full(&ctx);
            let desk_mode = st.desk.as_ref().is_some_and(|d| d.desk_mode);
            let mut migrated = None;
            if !st.running
                && let Ok(Some(c)) = config::load(&ctx.config_dir, &me)
                && let Ok(desk::Migrated::Done { name }) =
                    desk::migrate_legacy(&ctx.config_dir, ctx.platform, &me, &c)
            {
                migrated = Some(name);
            }
            let offline = desk::read_offline(&ctx.config_dir);
            let _ = tx.send(Msg::Startup {
                offline,
                members: st.members.clone(),
                running: st.running,
                desk_mode,
                migrated,
            });
            egui_ctx.request_repaint();
        });
    }

    fn refresh_windows(&mut self, egui_ctx: &egui::Context) {
        if self.dry || self.platform != Platform::Windows {
            return;
        }
        self.windows_loading = true;
        let tx = self.tx.clone();
        let c = egui_ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Windows(sys::list_windows()));
            c.request_repaint();
        });
    }

    /// Run `f` off the UI thread and show its message in the status strip.
    fn action(
        &mut self,
        egui_ctx: &egui::Context,
        what: &'static str,
        f: impl FnOnce(&Ctx) -> (bool, String) + Send + 'static,
    ) {
        if self.dry || self.busy.is_some() {
            return;
        }
        self.busy = Some(what);
        let ctx = self.ctx.clone();
        let tx = self.tx.clone();
        let kick = self.kick.clone();
        let c = egui_ctx.clone();
        std::thread::spawn(move || {
            let (ok, text) = f(&ctx);
            let _ = tx.send(Msg::Done { ok, text });
            {
                let mut g = kick.0.lock().unwrap();
                *g = true;
                kick.1.notify_one();
            }
            c.request_repaint();
        });
    }

    /// Run `f` off the UI thread and deliver its message (no busy flag, no status strip).
    fn bg(&self, egui_ctx: &egui::Context, f: impl FnOnce(&Ctx) -> Msg + Send + 'static) {
        if self.dry {
            return;
        }
        let ctx = self.ctx.clone();
        let tx = self.tx.clone();
        let kick = self.kick.clone();
        let c = egui_ctx.clone();
        std::thread::spawn(move || {
            let m = f(&ctx);
            let _ = tx.send(m);
            {
                let mut g = kick.0.lock().unwrap();
                *g = true;
                kick.1.notify_one();
            }
            c.request_repaint();
        });
    }

    fn start(&mut self, egui_ctx: &egui::Context) {
        self.action(egui_ctx, "Starting...", |c| {
            let v = engine::start_engine(c, Duration::from_secs(25));
            (
                v["ok"] == true,
                v["message"].as_str().unwrap_or("").to_string(),
            )
        });
    }

    fn stop(&mut self, egui_ctx: &egui::Context) {
        self.action(egui_ctx, "Stopping...", |c| {
            let v = engine::stop_engine(c, Duration::from_secs(20));
            (
                v["ok"] == true,
                v["message"].as_str().unwrap_or("").to_string(),
            )
        });
    }

    fn return_window(&mut self, egui_ctx: &egui::Context, lease: Option<String>) {
        self.action(egui_ctx, "Returning...", move |c| {
            let r = engine::return_windows(c, lease.as_deref());
            (r.ok(), r.message("Return"))
        });
    }

    fn notice_marker(&self) -> PathBuf {
        self.ctx.config_dir.join("tray-notice-seen")
    }

    fn quit_app(&mut self, egui_ctx: &egui::Context) {
        self.quitting = true;
        if self.tray_hosted {
            crate::tray::signal_quit_event();
        }
        egui_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn show_window(egui_ctx: &egui::Context) {
        egui_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        egui_ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        egui_ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    /// Tray clicks, tooltip refresh and the close-to-tray behaviour.
    fn tray_tick(&mut self, ctx: &egui::Context) {
        if let Some(tray) = &self.tray {
            let cmds = tray.poll();
            let tip = self.status().headline(self.linux());
            if tip != self.tray_tip {
                tray.set_tooltip(&tip);
                self.tray_tip = tip;
            }
            for cmd in cmds {
                match cmd {
                    crate::tray::TrayCmd::Open => {
                        self.visible.store(true, Ordering::Relaxed);
                        Self::show_window(ctx);
                    }
                    crate::tray::TrayCmd::ReturnAll => self.return_window(ctx, None),
                    crate::tray::TrayCmd::Quit => self.quit_app(ctx),
                }
            }
        } else if !self.tray_hosted {
            return;
        }
        if !self.quitting && ctx.input(|i| i.viewport().close_requested()) {
            if self.tray_hosted && self.notice_marker().exists() {
                // Hosted by lightweight tray daemon: exit this GPU window process cleanly to free RAM.
                return;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.notice_marker().exists() {
                self.visible.store(false, Ordering::Relaxed);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                self.tray_notice = true;
            }
        }
        if self.tray_notice {
            egui::Window::new("WindowBridge keeps running")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_max_width(360.0);
                    ui.label(
                        "WindowBridge keeps running in the tray (the icon near the clock). Use its menu and choose Quit to close it completely.",
                    );
                    ui.add_space(6.0);
                    if ui.button("OK").clicked() {
                        let _ = std::fs::create_dir_all(&self.ctx.config_dir);
                        let _ = std::fs::write(self.notice_marker(), "seen\n");
                        self.tray_notice = false;
                        if self.tray_hosted {
                            self.quitting = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        } else {
                            self.visible.store(false, Ordering::Relaxed);
                            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                        }
                    }
                });
        }
    }

    fn status(&self) -> Arc<EngineStatus> {
        self.status.lock().unwrap().clone()
    }

    // ------------------------------------------------------------ computers

    /// The paired computers: from the engine while it runs, else from `desk.toml`.
    fn members(&self) -> Vec<Member> {
        if self.dry {
            return self.demo_members.clone();
        }
        let st = self.status();
        if st.running && st.desk.as_ref().is_some_and(|d| d.desk_mode) {
            return st.members.clone();
        }
        self.offline
            .as_ref()
            .map(|o| o.members.clone())
            .unwrap_or_default()
    }

    /// This computer as the engine knows it.
    fn me(&self) -> Option<Me> {
        if self.dry {
            return self.demo_me.clone();
        }
        self.status().desk.as_ref().and_then(|d| d.me.clone())
    }

    /// The name this computer goes by.
    fn me_name(&self) -> String {
        self.me()
            .map(|m| m.name)
            .filter(|n| !n.is_empty())
            .or_else(|| self.offline.as_ref().and_then(|o| o.me_name.clone()))
            .unwrap_or_else(|| self.this_name.clone())
    }

    /// The computer the hotkeys and the Send page talk to: the first one with a side.
    fn primary(&self) -> Option<Member> {
        let m = self.members();
        m.iter()
            .find(|x| x.side != Placement::None)
            .or(m.first())
            .cloned()
    }

    fn peer_name(&self) -> String {
        self.primary()
            .map(|m| m.name)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "the other computer".into())
    }

    fn linux(&self) -> bool {
        self.platform == Platform::Linux
    }

    fn setup_done(&self) -> bool {
        self.cfg.as_ref().is_some_and(|c| c.ui.setup_done)
    }

    /// The saved hotkey keys + End, in words (the key that brings the shared mouse back).
    fn kvm_release_words(&self) -> String {
        let mods = self.cfg.as_ref().map(|c| c.ui.hotkey).unwrap_or_default();
        format!("{} + End", mods.words(self.platform))
    }

    fn drain(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Done { ok, text } => {
                    self.busy = None;
                    self.notice = Some((text, ok));
                    self.checks_asked = false;
                }
                Msg::Windows(w) => {
                    self.windows = w;
                    self.windows_loading = false;
                }
                Msg::Fingerprint(Ok(fp)) => self.this_fp = Some(fp),
                Msg::Fingerprint(Err(e)) => {
                    self.notice = Some((e, false));
                }
                Msg::Startup {
                    offline,
                    members,
                    running,
                    desk_mode,
                    migrated,
                } => {
                    self.testbed_running = running && !desk_mode;
                    let count = if running && desk_mode {
                        members.len()
                    } else {
                        offline.as_ref().map(|o| o.members.len()).unwrap_or(0)
                    };
                    self.offline = offline;
                    // Reload settings: the first look may have changed what is on disk.
                    if let Ok(c) = config::load(&self.ctx.config_dir, &self.this_name) {
                        self.cfg = c;
                    }
                    if self.testbed_running {
                        self.notice = Some((
                            "WindowBridge is running with an earlier setup. Press Stop and Start on Home to use the new setup.".into(),
                            false,
                        ));
                    } else if let Some(step) = Wizard::resume_step(count, self.setup_done()) {
                        let mut w = Wizard::at(&self.me_name(), step);
                        if step == Step::Where {
                            self.resume_where(&mut w);
                        }
                        self.wiz = Some(w);
                        self.wiz_open = true;
                    } else if let Some(name) = migrated {
                        self.notice = Some((
                            format!("Your earlier setup with {name} was carried over."),
                            true,
                        ));
                    }
                }
                Msg::Nothing => {}
                Msg::Discovery(r) => {
                    self.discover_inflight = false;
                    self.last_discover = Instant::now();
                    match r {
                        Ok(d) => {
                            self.found = Some(d);
                            if self.wiz.as_ref().is_some_and(|w| w.step == Step::Find) {
                                self.wiz_msg = None;
                            }
                        }
                        Err(f) => {
                            // Try again in a few seconds; say why in plain words.
                            self.last_discover = Instant::now() + Duration::from_secs(3);
                            if self.wiz.as_ref().is_some_and(|w| w.step == Step::Find) {
                                self.wiz_msg =
                                    Some(desk::explain(&f.code, &Default::default()).text);
                            }
                        }
                    }
                }
                Msg::PinShown(r) => {
                    if let Some(w) = self.wiz.as_mut() {
                        match r {
                            Ok(p) => w.pin_shown(&p),
                            Err(f) => w.show_failed(&f),
                        }
                    }
                }
                Msg::PairStatus(r) => {
                    self.status_inflight = false;
                    self.last_pair_poll = Instant::now();
                    if let (Some(w), Ok(s)) = (self.wiz.as_mut(), r) {
                        w.status(&s);
                        if w.phase == Phase::Paired {
                            let mut g = self.kick.0.lock().unwrap();
                            *g = true;
                            self.kick.1.notify_one();
                        }
                    }
                }
                Msg::Joined(r) => {
                    if let Some(w) = self.wiz.as_mut() {
                        w.join_result(r);
                    }
                }
                Msg::NameSaved(r) => {
                    self.wiz_busy = None;
                    match r {
                        Ok(me) => {
                            if let Some(w) = self.wiz.as_mut() {
                                w.name = me.name;
                                w.next();
                            }
                            self.wiz_msg = None;
                        }
                        Err(f) => {
                            self.wiz_msg = Some(desk::explain(&f.code, &Default::default()).text)
                        }
                    }
                }
                Msg::Renamed(r) => {
                    self.busy = None;
                    match r {
                        Ok(me) => {
                            self.name_dirty = false;
                            self.name_edit = me.name.clone();
                            self.notice =
                                Some((format!("This computer is now called {}.", me.name), true));
                        }
                        Err(f) => {
                            self.notice =
                                Some((desk::explain(&f.code, &Default::default()).text, false))
                        }
                    }
                }
                Msg::SideSaved(r) => {
                    self.wiz_busy = None;
                    match r {
                        Ok(()) => {
                            if let Some(w) = self.wiz.as_mut() {
                                w.next();
                            }
                            self.wiz_msg = None;
                        }
                        Err(f) => {
                            self.wiz_msg = Some(desk::explain(&f.code, &Default::default()).text)
                        }
                    }
                }
                Msg::SideChanged(r) => {
                    self.busy = None;
                    if let Err(f) = r {
                        self.notice =
                            Some((desk::explain(&f.code, &Default::default()).text, false));
                    }
                }
                Msg::Forgot(r) => {
                    self.busy = None;
                    self.forget_ask = None;
                    self.notice = Some(match r {
                        Ok(()) => ("That computer was forgotten.".into(), true),
                        Err(f) => (desk::explain(&f.code, &Default::default()).text, false),
                    });
                }
                Msg::Checks(v) => {
                    self.checks_running = false;
                    self.checks = Some(v);
                }
                Msg::MapLoaded(r) => {
                    self.map_ed.loading = false;
                    if let Ok(v) = r {
                        self.map_ed.apply_loaded(&v);
                    }
                }
                Msg::MapSaved(r) => {
                    self.busy = None;
                    match r {
                        Ok(()) => {
                            self.map_ed.dirty = false;
                            self.notice = Some((
                                "2D screen map saved and sent to connected computers.".into(),
                                true,
                            ));
                        }
                        Err(f) => {
                            self.notice = Some((f.error, false));
                        }
                    }
                }
                Msg::HotkeysSaved(r) => {
                    self.busy = None;
                    match r {
                        Ok(()) => {
                            self.map_ed.hotkeys_dirty = false;
                            self.notice = Some((
                                "Shortcuts saved (restart the engine on Home to apply new OS grabs)."
                                    .into(),
                                true,
                            ));
                        }
                        Err(f) => {
                            self.notice = Some((f.error, false));
                        }
                    }
                }
                Msg::ShareSaved(r) => {
                    self.wiz_busy = None;
                    match r {
                        Ok(()) => {
                            if let Some(w) = self.wiz.as_mut() {
                                w.next();
                            }
                            self.wiz_msg = None;
                        }
                        Err(e) => self.wiz_msg = Some(e),
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ pages

    fn page_home(&mut self, ui: &mut egui::Ui) {
        let st = self.status();
        theme::heading(ui, "WindowBridge");
        let (colour, sub) = if !st.running {
            (
                theme::IDLE,
                "Press Start to begin sharing windows.".to_string(),
            )
        } else if st.connected() {
            (
                theme::OK,
                "Everything is working. Send a window with the hotkey.".to_string(),
            )
        } else {
            (
                theme::WARN,
                "The engine is running. Waiting for the other computer to connect.".to_string(),
            )
        };
        let busy = self.busy;
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::dot(ui, colour, 9.0);
                ui.label(
                    RichText::new(
                        busy.map(str::to_string)
                            .unwrap_or_else(|| st.headline(self.linux())),
                    )
                    .size(24.0)
                    .strong(),
                );
            });
            ui.label(theme::muted(sub));
            if let Some(line) = st.kvm_line(self.linux(), &self.kvm_release_words()) {
                ui.label(theme::muted(line));
            }
            if let Some(note) = st.kvm_warning() {
                ui.label(theme::muted(note));
            }
            if let Some(line) = st.audio_line(self.linux()) {
                ui.label(theme::muted(line));
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let can_start = !st.running && busy.is_none();
                let can_stop = st.running && busy.is_none();
                if ui
                    .add_enabled(can_start, theme::primary_button("Start"))
                    .clicked()
                {
                    let c = ui.ctx().clone();
                    self.start(&c);
                }
                if ui
                    .add_enabled(can_stop, theme::secondary_button("Stop"))
                    .clicked()
                {
                    let c = ui.ctx().clone();
                    self.stop(&c);
                }
                if busy.is_some() {
                    ui.spinner();
                }
            });
        });

        self.resume_banner(ui);
        if self.members().is_empty() && self.wiz.is_none() && !self.testbed_running {
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("No other computer is paired yet").strong());
                ui.label(theme::muted(
                    "Pair this computer with another one in a minute, no typing of addresses needed.",
                ));
                if ui.add(theme::primary_button("Add a computer")).clicked() {
                    self.open_wizard(Step::Name);
                }
            });
        }

        theme::subheading(
            ui,
            if self.linux() {
                "Windows shown here"
            } else {
                "Windows on the other computer"
            },
        );
        if st.windows.is_empty() {
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                let t = if self.linux() {
                    "Nothing is being shown right now. Windows arrive when you send them from the Windows PC, or pull one with the hotkey."
                } else {
                    "No windows are being shown right now. Select a window and press the hotkey, or use Send a window."
                };
                ui.label(theme::muted(t));
            });
        } else {
            for w in st.windows.iter() {
                theme::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            let t = if w.title.is_empty() {
                                w.process.clone()
                            } else {
                                w.title.clone()
                            };
                            ui.add(egui::Label::new(RichText::new(t).strong()).truncate());
                            let mut line = String::new();
                            if !w.process.is_empty() && !w.title.is_empty() {
                                line.push_str(&w.process);
                                line.push_str("  -  ");
                            }
                            line.push_str(&format!(
                                "on {}",
                                if w.peer.is_empty() {
                                    "the other computer"
                                } else {
                                    &w.peer
                                }
                            ));
                            if let Some(f) = w.fps {
                                line.push_str(&format!("  -  {f} fps"));
                            }
                            ui.label(theme::muted(line));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(self.busy.is_none(), theme::secondary_button("Return"))
                                .clicked()
                            {
                                let c = ui.ctx().clone();
                                self.return_window(&c, Some(w.lease_id.clone()));
                            }
                        });
                    });
                });
            }
            if ui
                .add_enabled(self.busy.is_none(), theme::secondary_button("Return all"))
                .clicked()
            {
                let c = ui.ctx().clone();
                self.return_window(&c, None);
            }
        }

        theme::subheading(ui, "Hotkeys");
        let mods = self
            .cfg
            .as_ref()
            .map(|c| c.ui.hotkey)
            .unwrap_or_default()
            .words(self.platform);
        let (toward, away) = match self.primary().map(|m| m.side) {
            Some(Placement::Right) => ("Right", "Left"),
            _ => ("Left", "Right"),
        };
        let peer = self.peer_name();
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let lines: [(String, String); 2] = if self.linux() {
                [
                    (
                        format!("{mods} + {toward} arrow"),
                        format!("Send the window back to {peer}"),
                    ),
                    (
                        format!("{mods} + {away} arrow"),
                        format!("Bring the active window here from {peer}"),
                    ),
                ]
            } else {
                [
                    (
                        format!("{mods} + {toward} arrow"),
                        format!("Send the active window to {peer}"),
                    ),
                    (
                        format!("{mods} + {away} arrow"),
                        format!("Bring the newest window back from {peer}"),
                    ),
                ]
            };
            for (keys, what) in lines {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new(keys).strong().color(theme::ACCENT));
                    ui.label(what);
                });
            }
            ui.label(theme::muted(
                "The arrow is the direction the window travels.",
            ));
        });
        if self.tray.is_some() || self.tray_hosted {
            ui.add_space(12.0);
            if ui
                .add(theme::secondary_button("Quit WindowBridge"))
                .clicked()
            {
                let c = ui.ctx().clone();
                self.quit_app(&c);
            }
            ui.label(theme::muted(
                "Closes this window and the tray icon. Sharing is not stopped; press Stop first to end it.",
            ));
        }
    }

    fn page_send(&mut self, ui: &mut egui::Ui) {
        theme::heading(ui, "Send a window");
        let st = self.status();
        let peer = self.peer_name();
        ui.label(theme::muted(format!(
            "Pick a window to show on {peer}. It is sent live and can be returned at any time."
        )));
        if self.linux() {
            ui.label(theme::muted(
                "X11 and Xwayland windows appear below. Native Wayland windows can be sent using the hotkey.",
            ));
        }
        ui.horizontal(|ui| {
            if ui.add(theme::secondary_button("Refresh")).clicked() {
                let c = ui.ctx().clone();
                self.refresh_windows(&c);
            }
            if self.windows_loading {
                ui.spinner();
            }
            if !st.connected() {
                ui.label(
                    RichText::new("Start WindowBridge on both computers first (see Home).")
                        .color(theme::WARN),
                );
            }
        });
        let can_send = st.connected() && self.busy.is_none();
        let mut send: Option<u32> = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.windows.is_empty() && !self.windows_loading {
                    ui.label(theme::muted("No windows found. Press Refresh."));
                }
                for w in &self.windows {
                    theme::card().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.set_max_width((ui.available_width() - 150.0).max(100.0));
                                ui.add(
                                    egui::Label::new(RichText::new(&w.title).strong()).truncate(),
                                );
                                ui.label(theme::muted(if w.exe.is_empty() {
                                    "unknown program"
                                } else {
                                    &w.exe
                                }));
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let label = format!("Send to {}", short(&peer, 12));
                                    if ui
                                        .add_enabled(can_send, theme::primary_button(&label))
                                        .clicked()
                                    {
                                        send = Some(w.pid);
                                    }
                                },
                            );
                        });
                    });
                }
            });
        if let Some(pid) = send {
            let c = ui.ctx().clone();
            let peer_arg = self.primary().map(|m| m.name);
            self.action(&c, "Sending...", move |ctx| {
                let r = engine::teleport(ctx, pid, peer_arg.as_deref());
                (r.ok(), r.message("Send"))
            });
        }
    }

    fn page_instructions(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                md::render(ui, INSTRUCTIONS);
                ui.add_space(16.0);
            });
    }

    fn page_help(&mut self, ui: &mut egui::Ui) {
        theme::heading(ui, "Help & recovery");
        theme::subheading(ui, "Recover windows");
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label("The safety net. If a window you sent is missing or stuck, press this and every window comes back to the middle of your screen. Stop and the guardian already do this for you; this is the last resort.");
            ui.add_space(4.0);
            if ui.add_enabled(self.busy.is_none(), theme::primary_button("Recover windows")).clicked() {
                let c = ui.ctx().clone();
                self.action(&c, "Recovering...", |ctx| {
                    let r = engine::recover_all(ctx);
                    (r.ok(), r.message("Recover"))
                });
            }
        });
        theme::subheading(ui, "Troubleshooting");
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label("Something not working? Check my setup looks at the usual causes and can fix some of them for you.");
            if ui.add(theme::primary_button("Check my setup")).clicked() {
                self.wiz_open = false;
                self.checks_asked = false;
                self.page = Page::Check;
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.add(theme::secondary_button("Open log folder")).clicked() {
                    match sys::open_folder(&config::logs_dir(&self.ctx.config_dir)) {
                        Ok(()) => {}
                        Err(e) => {
                            self.notice = Some((format!("Could not open the folder: {e}"), false))
                        }
                    }
                }
                if ui
                    .add(theme::secondary_button("Copy diagnostics"))
                    .clicked()
                {
                    let text = self.diagnostics();
                    ui.ctx().copy_text(text);
                    self.notice = Some((
                        "Diagnostics copied. They contain no window titles.".into(),
                        true,
                    ));
                }
            });
            ui.label(theme::muted(
                "Diagnostics list the version, system and engine status, without window titles.",
            ));
        });
        theme::subheading(ui, "About");
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(format!("WindowBridge {VERSION}"));
            ui.label(theme::muted(
                "Licences of the open-source parts are listed in THIRD-PARTY-NOTICES.txt, next to this program.",
            ));
        });
    }

    pub fn diagnostics(&self) -> String {
        build_diagnostics(
            &self.ctx,
            self.cfg.as_ref(),
            &self.status(),
            self.members().len(),
        )
    }

    fn nav(&mut self, ui: &mut egui::Ui) {
        ui.add_space(18.0);
        ui.horizontal(|ui| {
            ui.add_space(14.0);
            ui.label(RichText::new("WindowBridge").size(19.0).strong());
        });
        ui.add_space(14.0);
        for p in Page::ALL {
            if theme::nav_item(ui, p.title(), self.page == p && !self.wiz_open) {
                self.page = p;
                self.wiz_open = false;
                if p == Page::Check {
                    self.checks_asked = false;
                }
                if p == Page::Send {
                    let c = ui.ctx().clone();
                    self.refresh_windows(&c);
                }
            }
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(14.0);
            let st = self.status();
            ui.horizontal(|ui| {
                ui.add_space(14.0);
                let (c, t) = if !st.running {
                    (theme::IDLE, "Engine stopped".to_string())
                } else if st.connected() {
                    (theme::OK, "Connected".to_string())
                } else {
                    (theme::WARN, "Not connected".to_string())
                };
                theme::dot(ui, c, 5.0);
                ui.label(theme::muted(t));
            });
        });
    }

    fn strip(&mut self, ui: &mut egui::Ui) {
        let Some((text, ok)) = self.notice.clone() else {
            return;
        };
        let colour = if ok { theme::OK } else { theme::BAD };
        egui::Frame::new()
            .fill(theme::CARD)
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    theme::dot(ui, colour, 4.0);
                    ui.add(egui::Label::new(text).wrap());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Dismiss").clicked() {
                            self.notice = None;
                        }
                    });
                });
            });
    }

    /// Open the wizard (resumable: an open one is shown again as it was).
    fn open_wizard(&mut self, step: Step) {
        if self.wiz.is_none() {
            self.wiz = Some(Wizard::at(&self.me_name(), step));
            if !self.dry {
                self.found = None;
            }
        }
        self.wiz_open = true;
        self.wiz_msg = None;
    }

    /// "Setup is not finished" with a way back in.
    fn resume_banner(&mut self, ui: &mut egui::Ui) {
        if self.wiz.is_none() || self.wiz_open {
            return;
        }
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Adding a computer is not finished").strong());
            ui.label(theme::muted(
                "Nothing you already did is lost. Carry on where you stopped.",
            ));
            if ui.add(theme::primary_button("Continue")).clicked() {
                self.wiz_open = true;
            }
        });
    }

    fn step_shots(&mut self, ctx: &egui::Context) {
        let Some(s) = self.shots.as_ref() else { return };
        if s.idx >= s.targets.len() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let (stem, page, wiz, adv, problems) = {
            let (stem, shot) = &s.targets[s.idx];
            match shot {
                Shot::Page(p) => (stem.clone(), *p, None, false, false),
                Shot::SetupAdvanced => (stem.clone(), Page::Setup, None, true, false),
                Shot::CheckProblems => (stem.clone(), Page::Check, None, false, true),
                Shot::Wizard(w) => (stem.clone(), Page::Home, Some((**w).clone()), false, false),
            }
        };
        self.page = page;
        self.wiz_open = wiz.is_some();
        self.wiz = wiz;
        self.adv_open = adv;
        self.checks = Some(checker::evaluate(&self.demo_facts(problems)));
        self.found = Some(if stem.contains("find-empty") {
            Discovery {
                mdns_ok: true,
                ..Discovery::default()
            }
        } else {
            self.demo_discovery()
        });
        ctx.request_repaint();
        let Some(s) = self.shots.as_mut() else { return };
        if !s.requested {
            s.wait += 1;
            if s.wait >= 20 {
                s.requested = true;
                let path = s.dir.join(format!("{stem}.png"));
                let done = s.done.clone();
                let failed = s.failed.clone();
                ctx.request_screenshot(move |img| {
                    if write_png(&path, &img).is_err() {
                        failed.store(true, Ordering::Relaxed);
                        SHOT_FAILED.store(true, Ordering::Relaxed);
                    }
                    done.store(true, Ordering::Relaxed);
                });
            }
        } else if s.done.swap(false, Ordering::Relaxed) {
            s.idx += 1;
            s.wait = 0;
            s.requested = false;
        }
    }
}

fn write_png(path: &std::path::Path, img: &egui::ColorImage) -> Result<(), String> {
    let [w, h] = img.size;
    let mut rgba = Vec::with_capacity(w * h * 4);
    for p in &img.pixels {
        rgba.extend_from_slice(&[p.r(), p.g(), p.b(), 255]);
    }
    let f = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w as u32, h as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(&rgba).map_err(|e| e.to_string())
}

fn short(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}...", s.chars().take(n).collect::<String>())
    }
}

/// Plain-text diagnostics: version, system, settings summary, scrubbed status. No window titles,
/// no names, no addresses.
pub fn build_diagnostics(
    ctx: &Ctx,
    cfg: Option<&Config>,
    st: &EngineStatus,
    paired: usize,
) -> String {
    let mut s = String::new();
    s.push_str(&format!("WindowBridge control panel {VERSION}\n"));
    s.push_str(&format!("System: {}\n", sys::os_description()));
    s.push_str(&format!(
        "Engine: {} (found: {})\n",
        ctx.engine.display(),
        ctx.engine.is_file() || !ctx.engine.is_absolute()
    ));
    match cfg {
        Some(c) => s.push_str(&format!(
            "Settings: hotkey {}, video {}{}, {} paired computer(s)\n",
            c.ui.hotkey.engine_string(),
            if c.ui.video { "on" } else { "off" },
            if ctx.platform == Platform::Windows && c.ui.video {
                format!(" ({}, max {} Mbit/s)", c.ui.codec.arg(), c.ui.max_mbps)
            } else {
                String::new()
            },
            paired
        )),
        None => s.push_str("Settings: none saved yet\n"),
    }
    s.push_str(&format!("Engine running: {}\n", st.running));
    match &st.raw {
        Some(v) => s.push_str(&format!(
            "Engine status (titles removed):\n{}\n",
            serde_json::to_string_pretty(&status::scrub(v)).unwrap_or_default()
        )),
        None => {
            if let Some(e) = &st.error {
                s.push_str(&format!("Last engine message: {e}\n"));
            }
        }
    }
    s
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.drain();
        self.tray_tick(&ctx);
        if self.autostart_launch && !self.started_once {
            self.started_once = true;
            if self.tray.is_some() || self.tray_hosted {
                self.visible.store(false, Ordering::Relaxed);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            if !self.dry {
                self.start(&ctx);
            }
        }
        self.drive_wizard(&ctx);
        egui::Panel::left("nav")
            .exact_size(210.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::NAV_BG)
                    .inner_margin(egui::Margin::symmetric(10, 0)),
            )
            .show(ui, |ui| self.nav(ui));
        egui::Panel::bottom("strip")
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin {
                        left: 26,
                        right: 26,
                        top: 0,
                        bottom: 14,
                    }),
            )
            .show(ui, |ui| {
                self.strip(ui);
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(26, 20)),
            )
            .show(ui, |ui| {
                if self.wiz_open && self.wiz.is_some() {
                    egui::Panel::bottom("wiz_footer")
                        .frame(egui::Frame::new().fill(theme::BG))
                        .show(ui, |ui| self.wizard_footer(ui));
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.page_wizard(ui));
                    return;
                }
                match self.page {
                    Page::Send => self.page_send(ui),
                    Page::Instructions => self.page_instructions(ui),
                    Page::Home | Page::Setup | Page::Help | Page::Check => {
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| match self.page {
                                Page::Home => self.page_home(ui),
                                Page::Setup => self.page_setup(ui),
                                Page::Check => self.page_check(ui),
                                _ => self.page_help(ui),
                            });
                    }
                }
            });
        self.step_shots(&ctx);
        let _ = Color32::WHITE;
        let _ = Vec2::ZERO;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_have_no_titles_names_or_addresses() {
        let ctx = Ctx {
            engine: PathBuf::from("windowbridge"),
            config_dir: PathBuf::from("."),
            platform: Platform::Windows,
        };
        let mut c = Config::blank("PC-Tim", DEMO_FP_A);
        c.other_name = "linux-ai".into();
        c.other_ip = "192.168.50.45".into();
        c.other_fp = DEMO_FP_A.into();
        let raw = serde_json::json!({"ok":true,"leases":[{"title":"Secret Bank","pid":1}],"history":[{"title":"Old"}],
            "desk":{"mode":"desk","config_dir":"C:\\Users\\tim\\AppData","me":{"device_id":"8b57b09835e69178","name":"PC-Tim","fingerprint":"ff00","quic_port":49200},"members":1}});
        let st = status::parse(&raw);
        let d = build_diagnostics(&ctx, Some(&c), &st, 1);
        assert!(d.contains(VERSION) && d.contains("hevc"));
        for bad in [
            "Secret Bank",
            "Old",
            "linux-ai",
            "192.168.50.45",
            "PC-Tim",
            "tim",
            "ff00",
        ] {
            assert!(!d.contains(bad), "{bad} leaked");
        }
    }

    #[test]
    fn form_round_trips_into_a_valid_config() {
        let mut c = Config::blank("PC-Tim", DEMO_FP_A);
        c.ui.autostart = true;
        c.ui.setup_done = true;
        let f = Form::from_config(&c, true);
        let back = f.to_config("PC-Tim", DEMO_FP_A, true);
        assert!(back.ui.autostart && back.ui.setup_done);
        assert!(config::validate(&back, &f.port).is_empty());
    }
}
