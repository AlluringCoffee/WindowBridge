//! Software KVM, Linux agent side, **X11 backend** (XFCE and other X11 sessions without KWin).
//!
//! Chosen at start by [`detect`]; the Plasma path ([`crate::kvm_linux`] with the portal + libei,
//! Klipper and KWin scripts) is untouched and remains the default on Wayland.
//!
//! * Input: XTEST fake input on the root window. The announced input area is the root window's
//!   size (all monitors as one area, re-read periodically so RandR changes follow). Keys go
//!   HID usage -> evdev code (the libei mapping) -> X keycode = evdev + 8.
//! * Clipboard: the X11 `CLIPBOARD` selection, text only (`UTF8_STRING`), owned by a hidden
//!   window while the engine runs; changes are noticed through XFixes. Same [`ClipSync`]
//!   semantics as the Klipper path. INCR transfers (very large pastes) are not read.
//! * Hotkeys: `XGrabKey` on the root window for the planned shortcuts (`Meta+Alt+Shift+Arrow`),
//!   reported as the same `hotkey` payload the KWin script sends (without `active`).
//! * Edge return: the Windows side tracks the virtual cursor itself and sends `Leave`; nothing
//!   is needed here.
//!
//! Never logged: typed keys, clipboard text, window titles.
//!
//! [`ClipSync`]: wb_core::clipboard::ClipSync

use crate::kvm_link::{ClipPayload, ClipStats, Inbound, KvmReadyState, KvmStatus};
use crate::kvm_linux::Router;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc as std_mpsc};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{info, warn};
use wb_linux::eis::EisCmd;
use wb_linux::{MappedPlacement, OutputInfo, PlacedWindow, Rect, WindowRef};
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::Event;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::xtest::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// Which desktop integration the Linux agent uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// KDE Plasma Wayland: RemoteDesktop portal + libei, Klipper, KWin scripts.
    Portal,
    /// X11 session: XTEST, X selections, XGrabKey.
    X11,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Backend::Portal => "portal",
            Backend::X11 => "x11",
        }
    }
}

/// Pure backend choice. X11 when the session says so, when there is an X display and no Wayland
/// one, or when KWin is not on the bus (unless the session is explicitly Wayland, where the
/// portal is the only way in).
pub fn select_backend(
    session_type: Option<&str>,
    wayland_display: Option<&str>,
    display: Option<&str>,
    kwin_available: bool,
) -> Backend {
    let set = |v: Option<&str>| v.is_some_and(|s| !s.trim().is_empty());
    let session = session_type.map(|s| s.trim().to_ascii_lowercase());
    match session.as_deref() {
        Some("x11") => return Backend::X11,
        Some("wayland") => return Backend::Portal,
        _ => {}
    }
    if !set(wayland_display) && set(display) {
        return Backend::X11;
    }
    if !kwin_available {
        return Backend::X11;
    }
    Backend::Portal
}

static BACKEND: OnceLock<Backend> = OnceLock::new();

/// The backend chosen at start ([`detect`]); `Portal` before that.
pub fn backend() -> Backend {
    BACKEND.get().copied().unwrap_or(Backend::Portal)
}

/// Decide the backend once (environment + whether `org.kde.KWin` has an owner on the bus).
pub async fn detect(conn: &zbus::Connection) -> Backend {
    let kwin = match conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &("org.kde.KWin",),
        )
        .await
    {
        Ok(m) => m.body().deserialize::<bool>().unwrap_or(false),
        Err(_) => false,
    };
    let env = |k: &str| std::env::var(k).ok();
    let b = select_backend(
        env("XDG_SESSION_TYPE").as_deref(),
        env("WAYLAND_DISPLAY").as_deref(),
        env("DISPLAY").as_deref(),
        kwin,
    );
    let _ = BACKEND.set(b);
    info!(backend = b.name(), kwin, "desktop backend selected");
    backend()
}

/// The X display to use: `$DISPLAY`, else `:0` (a user service may not inherit it).
fn display_name() -> String {
    std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| ":0".into())
}

fn connect() -> Result<(RustConnection, usize)> {
    let d = display_name();
    x11rb::connect(Some(&d)).with_context(|| format!("X11 connect to {d}"))
}

struct WakePipe {
    rd: std::os::fd::OwnedFd,
    wr: std::os::fd::OwnedFd,
}

impl WakePipe {
    fn new() -> Result<Self> {
        use std::os::fd::FromRawFd;
        let mut fds = [0i32; 2];
        // SAFETY: valid 2-int array; O_NONBLOCK | O_CLOEXEC supported on Linux.
        let r = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if r != 0 {
            bail!("pipe2: {}", std::io::Error::last_os_error());
        }
        // SAFETY: fds[0] and fds[1] are newly created valid pipe descriptors.
        unsafe {
            Ok(Self {
                rd: std::os::fd::OwnedFd::from_raw_fd(fds[0]),
                wr: std::os::fd::OwnedFd::from_raw_fd(fds[1]),
            })
        }
    }
}

#[derive(Clone)]
struct WakeTx(std::os::fd::RawFd);

impl WakeTx {
    fn wake(&self) {
        let b = [1u8; 1];
        // SAFETY: best-effort 1-byte non-blocking write to wake poll(2).
        unsafe {
            let _ = libc::write(self.0, b.as_ptr().cast(), 1);
        }
    }
}

fn drain_wake(rd: std::os::fd::RawFd) {
    let mut buf = [0u8; 64];
    // SAFETY: non-blocking read draining any pending wake bytes.
    unsafe { while libc::read(rd, buf.as_mut_ptr().cast(), buf.len()) > 0 {} }
}

fn poll_fds(x11_fd: std::os::fd::RawFd, wake_rd: Option<std::os::fd::RawFd>, timeout_ms: i32) {
    let mut pfd = [
        libc::pollfd {
            fd: x11_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_rd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let nfds = if wake_rd.is_some() { 2 } else { 1 };
    // SAFETY: valid pollfd array of length `nfds`.
    unsafe {
        let _ = libc::poll(pfd.as_mut_ptr(), nfds, timeout_ms);
    }
    if let Some(rd) = wake_rd
        && (pfd[1].revents & libc::POLLIN) != 0
    {
        drain_wake(rd);
    }
}

// ---------------------------------------------------------------------------------------------
// Input mapping (pure)
// ---------------------------------------------------------------------------------------------

/// evdev key code -> X keycode (the evdev/xkb convention: +8). `None` past the X keycode range.
pub fn evdev_to_keycode(code: u32) -> Option<u8> {
    u8::try_from(code.checked_add(8)?).ok()
}

/// evdev button code -> X core button.
pub fn evdev_to_xbutton(code: u32) -> Option<u8> {
    Some(match code {
        0x110 => 1, // BTN_LEFT
        0x111 => 3, // BTN_RIGHT
        0x112 => 2, // BTN_MIDDLE
        0x113 => 8, // BTN_SIDE (back)
        0x114 => 9, // BTN_EXTRA (forward)
        _ => return None,
    })
}

/// Turns 1/120 wheel steps into X wheel button clicks, keeping the remainder.
/// Input uses the libei convention of [`EisCmd::Scroll`]: positive `dy` = down, positive `dx` =
/// right. X buttons: 4 up, 5 down, 6 left, 7 right.
#[derive(Debug, Default)]
pub struct WheelAcc {
    x: i32,
    y: i32,
}

impl WheelAcc {
    /// The buttons to click (each one press + release), in order.
    pub fn feed(&mut self, dx_v120: i32, dy_v120: i32) -> Vec<u8> {
        let mut out = Vec::new();
        self.y = self.y.saturating_add(dy_v120);
        self.x = self.x.saturating_add(dx_v120);
        while self.y >= 120 {
            self.y -= 120;
            out.push(5);
        }
        while self.y <= -120 {
            self.y += 120;
            out.push(4);
        }
        while self.x >= 120 {
            self.x -= 120;
            out.push(7);
        }
        while self.x <= -120 {
            self.x += 120;
            out.push(6);
        }
        out
    }

    pub fn reset(&mut self) {
        *self = WheelAcc::default();
    }
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

// ---------------------------------------------------------------------------------------------
// XTEST injector (one thread, its own connection)
// ---------------------------------------------------------------------------------------------

struct Injector {
    conn: RustConnection,
    root: xproto::Window,
    down_keys: HashSet<u8>,
    down_buttons: HashSet<u8>,
    wheel: WheelAcc,
    last_pos: Option<(i32, i32)>,
    screen_size: (u32, u32),
}

impl Injector {
    fn open() -> Result<Injector> {
        let (conn, screen) = connect()?;
        if conn
            .extension_information(xtest::X11_EXTENSION_NAME)?
            .is_none()
        {
            bail!("the X server has no XTEST extension");
        }
        conn.xtest_get_version(2, 2)?
            .reply()
            .context("XTEST version")?;
        let root = conn
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| anyhow!("X screen {screen} missing"))?
            .root;
        Ok(Injector {
            conn,
            root,
            down_keys: HashSet::new(),
            down_buttons: HashSet::new(),
            wheel: WheelAcc::default(),
            last_pos: None,
            screen_size: (0, 0),
        })
    }

    /// Root window size: every monitor as one area.
    fn size(&mut self) -> Result<(u32, u32)> {
        let g = self.conn.get_geometry(self.root)?.reply()?;
        let s = (u32::from(g.width), u32::from(g.height));
        self.screen_size = s;
        Ok(s)
    }

    fn fake(&self, ty: u8, detail: u8, x: i16, y: i16) -> Result<()> {
        self.conn
            .xtest_fake_input(ty, detail, x11rb::CURRENT_TIME, self.root, x, y, 0)?;
        Ok(())
    }

    fn key(&mut self, kc: u8, pressed: bool) -> Result<()> {
        let ty = if pressed {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        self.fake(ty, kc, 0, 0)?;
        if pressed {
            self.down_keys.insert(kc);
        } else {
            self.down_keys.remove(&kc);
        }
        Ok(())
    }

    fn button(&mut self, b: u8, pressed: bool) -> Result<()> {
        let ty = if pressed {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.fake(ty, b, 0, 0)?;
        if pressed {
            self.down_buttons.insert(b);
        } else {
            self.down_buttons.remove(&b);
        }
        Ok(())
    }

    fn apply(&mut self, c: EisCmd) -> Result<()> {
        match c {
            EisCmd::Enter { x, y } | EisCmd::Motion { x, y, .. } => {
                // Absolute (detail 0) on the root window: the peer sends positions in the
                // announced root size.
                self.last_pos = Some((x, y));
                self.fake(xproto::MOTION_NOTIFY_EVENT, 0, clamp_i16(x), clamp_i16(y))?;
            }
            EisCmd::Button { code, pressed } => {
                if let Some(b) = evdev_to_xbutton(code) {
                    self.button(b, pressed)?;
                }
            }
            EisCmd::Scroll { dx_v120, dy_v120 } => {
                for b in self.wheel.feed(dx_v120, dy_v120) {
                    self.fake(xproto::BUTTON_PRESS_EVENT, b, 0, 0)?;
                    self.fake(xproto::BUTTON_RELEASE_EVENT, b, 0, 0)?;
                }
            }
            EisCmd::Key { code, pressed } => {
                if let Some(kc) = evdev_to_keycode(code) {
                    self.key(kc, pressed)?;
                }
            }
            EisCmd::Leave => self.release_all()?,
        }
        self.conn.flush()?;
        Ok(())
    }

    fn release_all(&mut self) -> Result<()> {
        let keys: Vec<u8> = self.down_keys.drain().collect();
        let buttons: Vec<u8> = self.down_buttons.drain().collect();
        for k in keys {
            self.fake(xproto::KEY_RELEASE_EVENT, k, 0, 0)?;
        }
        for b in buttons {
            self.fake(xproto::BUTTON_RELEASE_EVENT, b, 0, 0)?;
        }
        self.wheel.reset();
        if let Some((lx, ly)) = self.last_pos.take()
            && self.screen_size.0 > 32
            && self.screen_size.1 > 32
        {
            let nx = lx.clamp(16, self.screen_size.0 as i32 - 17);
            let ny = ly.clamp(16, self.screen_size.1 as i32 - 17);
            if (nx, ny) != (lx, ly) {
                self.fake(xproto::MOTION_NOTIFY_EVENT, 0, clamp_i16(nx), clamp_i16(ny))?;
            }
        }
        Ok(())
    }
}

/// How often the root size is re-read (RandR changes).
const SIZE_EVERY: Duration = Duration::from_secs(15);

/// The injector thread: applies commands, publishes the root size (0 x 0 once the X connection
/// is lost, after which the thread ends).
fn injector_thread(cmds: std_mpsc::Receiver<EisCmd>, size: watch::Sender<(u32, u32)>) {
    let mut inj = match Injector::open() {
        Ok(i) => i,
        Err(e) => {
            warn!("software KVM (X11) unavailable: {e:#}");
            size.send_replace((0, 0));
            return;
        }
    };
    loop {
        match inj.size() {
            Ok(s) => {
                size.send_if_modified(|cur| {
                    let ch = *cur != s;
                    *cur = s;
                    ch
                });
            }
            Err(e) => {
                warn!("software KVM (X11): connection lost: {e:#}");
                break;
            }
        }
        let deadline = std::time::Instant::now() + SIZE_EVERY;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match cmds.recv_timeout(left) {
                Ok(c) => {
                    if let Err(e) = inj.apply(c) {
                        warn!("software KVM (X11): injection failed: {e:#}");
                        size.send_replace((0, 0));
                        return;
                    }
                }
                Err(std_mpsc::RecvTimeoutError::Timeout) => break,
                Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = inj.release_all();
                    let _ = inj.conn.flush();
                    return;
                }
            }
        }
    }
    size.send_replace((0, 0));
}

/// The X11 controller task (counterpart of `kvm_linux::run`).
pub async fn run(
    ready: watch::Sender<KvmReadyState>,
    mut inbound: mpsc::UnboundedReceiver<Inbound>,
    kvm_out: broadcast::Sender<(usize, KvmEvent)>,
    status: Arc<KvmStatus>,
    mut stop: oneshot::Receiver<()>,
) {
    let (cmd_tx, cmd_rx) = std_mpsc::channel::<EisCmd>();
    let (size_tx, mut size_rx) = watch::channel((0u32, 0u32));
    let th = std::thread::Builder::new()
        .name("wb-kvm-x11".into())
        .spawn(move || injector_thread(cmd_rx, size_tx));
    if let Err(e) = th {
        status.set_error(Some(format!("X11 injector thread: {e}")));
        return;
    }
    let (out_cmd_tx, out_cmd_rx) = std_mpsc::channel::<OutboundCmd>();
    let inbound_busy = Arc::new(AtomicBool::new(false));
    let ib_clone = inbound_busy.clone();
    let _ = std::thread::Builder::new()
        .name("wb-kvm-x11-out".into())
        .spawn(move || outbound_controller_thread(out_cmd_rx, kvm_out, ib_clone));
    info!(display = %display_name(), "software KVM: X11 backend (XTEST + two-way controller)");
    let mut router = Router::default();
    let mut other: Option<&'static str> = None;
    let mut last_idle: Option<&'static str> = None;
    let mut last = (0u32, 0u32);
    let mut scan = tokio::time::interval(crate::kvm_linux::SCAN_EVERY);
    scan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let publish = |s: (u32, u32), status: &KvmStatus| {
        let out = if s.0 > 0 && s.1 > 0 {
            info!(
                width = s.0,
                height = s.1,
                "software KVM: this desktop can take the peer's mouse and keyboard (X11)"
            );
            KvmReadyState {
                width: s.0,
                height: s.1,
                absolute: true,
            }
        } else {
            KvmReadyState::default()
        };
        status.set_ready(out.width > 0);
        ready.send_replace(out);
    };
    loop {
        tokio::select! {
            ch = size_rx.changed() => {
                if ch.is_err() {
                    break;
                }
                let s = *size_rx.borrow_and_update();
                last = s;
                if s.0 == 0 {
                    status.set_error(Some("X11 display unavailable (XTEST)".into()));
                    if router.is_remote() {
                        router.devices_lost();
                        status.set_remote(false);
                    }
                }
                if other.is_none() {
                    publish(s, &status);
                }
            }
            _ = scan.tick() => {
                let sc = tokio::task::spawn_blocking(crate::kvm_linux::scan_other_kvm)
                    .await
                    .unwrap_or_default();
                if sc.idle != last_idle {
                    last_idle = sc.idle;
                    status.set_warning(sc.idle.map(|n| format!("{n} is running in the background (not connected)")));
                    if let Some(n) = sc.idle {
                        info!(program = n, "software KVM: another mouse-sharing client process is present but not connected; staying active");
                    }
                }
                if sc.active != other {
                    other = sc.active;
                    match sc.active {
                        Some(n) => {
                            info!(program = n, "software KVM: paused, another mouse-sharing program is connected");
                            if router.is_remote() {
                                let _ = cmd_tx.send(EisCmd::Leave);
                                router.devices_lost();
                                inbound_busy.store(false, Ordering::Relaxed);
                                status.set_remote(false);
                            }
                            let _ = out_cmd_tx.send(OutboundCmd::Paused(true));
                            ready.send_replace(KvmReadyState::default());
                            status.set_ready(false);
                            status.set_paused(vec!["other_kvm".into()], Some(n.into()));
                            status.clip().paused.store(true, Ordering::Relaxed);
                        }
                        None => {
                            info!("software KVM: no other mouse-sharing program is connected; active again");
                            let _ = out_cmd_tx.send(OutboundCmd::Paused(false));
                            status.set_paused(Vec::new(), None);
                            status.clip().paused.store(false, Ordering::Relaxed);
                            publish(last, &status);
                        }
                    }
                }
            }
            m = inbound.recv() => {
                let Some(m) = m else { break };
                match &m {
                    Inbound::PeerReady { conn, device_id, width, height, absolute } => {
                        let _ = out_cmd_tx.send(OutboundCmd::PeerReady {
                            conn: *conn,
                            device_id: device_id.clone(),
                            width: *width,
                            height: *height,
                            absolute: *absolute,
                        });
                    }
                    Inbound::ConnClosed { conn } => {
                        let _ = out_cmd_tx.send(OutboundCmd::ConnClosed { conn: *conn });
                    }
                    Inbound::Panic => {
                        let _ = out_cmd_tx.send(OutboundCmd::Panic);
                    }
                    Inbound::Event { .. } => {}
                }
                for c in router.on_inbound(m) {
                    let _ = cmd_tx.send(c);
                }
                inbound_busy.store(router.is_remote(), Ordering::Relaxed);
                status.set_remote(router.is_remote());
            }
            _ = &mut stop => {
                let _ = out_cmd_tx.send(OutboundCmd::Stop);
                let _ = cmd_tx.send(EisCmd::Leave);
                tokio::time::sleep(Duration::from_millis(100)).await;
                break;
            }
        }
    }
    // Dropping the sender ends the thread (it releases anything still down).
    drop(out_cmd_tx);
    drop(cmd_tx);
    ready.send_replace(KvmReadyState::default());
    status.set_ready(false);
    status.set_remote(false);
    info!("software KVM: X11 input session closed");
}

// ---------------------------------------------------------------------------------------------
// X11 Outbound KVM Controller (Phase 3 two-way KVM: Linux -> Windows / peers)
// ---------------------------------------------------------------------------------------------

use wb_proto::KvmEvent;

enum OutboundCmd {
    PeerReady {
        conn: usize,
        device_id: String,
        width: u32,
        height: u32,
        absolute: bool,
    },
    ConnClosed {
        conn: usize,
    },
    Paused(bool),
    Panic,
    Stop,
}

fn evdev_to_hid_table() -> &'static [u16; 256] {
    static TAB: OnceLock<[u16; 256]> = OnceLock::new();
    TAB.get_or_init(|| {
        let mut t = [0u16; 256];
        for hid in 0x04u16..=0xE7 {
            if let Some(ev) = wb_core::input_router::hid_to_evdev(hid)
                && usize::from(ev) < t.len()
                && t[usize::from(ev)] == 0
            {
                t[usize::from(ev)] = hid;
            }
        }
        t
    })
}

fn xbutton_to_proto(detail: u8) -> Option<wb_proto::Button> {
    Some(match detail {
        1 => wb_proto::Button::Left,
        3 => wb_proto::Button::Right,
        2 => wb_proto::Button::Middle,
        8 => wb_proto::Button::X1,
        9 => wb_proto::Button::X2,
        _ => return None,
    })
}

/// Decide whether `outbound_controller_thread` should feed the local pointer position to `Kvm`.
/// Seeds `last_pt` on startup or after inbound KVM activity without triggering an edge crossing,
/// and only feeds on actual pointer motion or while a `crossing_delay_ms` push is in progress.
pub fn outbound_pointer_step(
    inbound_busy: bool,
    since_inbound_ms: u64,
    last_pt: Option<(i16, i16)>,
    pt: (i16, i16),
    push_active: bool,
) -> (Option<(i16, i16)>, bool) {
    if inbound_busy || since_inbound_ms < 350 {
        return (None, false);
    }
    match last_pt {
        None => (Some(pt), false),
        Some(prev) if prev == pt => (Some(pt), push_active),
        Some(_) => (Some(pt), true),
    }
}

fn outbound_controller_thread(
    cmds: std_mpsc::Receiver<OutboundCmd>,
    kvm_out: broadcast::Sender<(usize, KvmEvent)>,
    inbound_busy: Arc<AtomicBool>,
) {
    use std::collections::BTreeMap;
    use wb_core::kvm::{
        Action, KeyIn, Kvm, KvmConfig, KvmTuning, MeshHop, MeshPeer, MouseIn, MouseKind,
        PauseReason, Rect as KvmRect,
    };
    use wb_core::map::{DEFAULT_GAP_TOL, compute_segments};
    use wb_proto::{Edge, Mods};

    let Ok((conn, screen)) = connect() else {
        return;
    };
    let root = conn.setup().roots[screen].root;

    let geom_rect = |conn: &RustConnection| -> KvmRect {
        match conn.get_geometry(root).ok().and_then(|c| c.reply().ok()) {
            Some(g) => KvmRect {
                left: 0,
                top: 0,
                right: i32::from(g.width.max(1)),
                bottom: i32::from(g.height.max(1)),
            },
            None => KvmRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
        }
    };

    let mut cur_desktop = geom_rect(&conn);
    let mut kvm = Kvm::new(
        KvmConfig {
            release_mods: Mods::META | Mods::SHIFT | Mods::ALT,
        },
        cur_desktop,
    );
    let mut peers: BTreeMap<usize, (String, u32, u32, bool)> = BTreeMap::new();
    let mut grabbed = false;
    let mut paused = false;
    let mut last_pt: Option<(i16, i16)> = None;
    let mut stationary_since_ms = 0u64;
    let t0 = std::time::Instant::now();
    let mut last_inbound_ms = 0u64;
    let mut last_mesh_ms = 0u64;
    let hid_tab = evdev_to_hid_table();

    let rebuild_mesh = |kvm: &mut Kvm, peers: &BTreeMap<usize, (String, u32, u32, bool)>| {
        if peers.is_empty() {
            kvm.set_mesh(Vec::new(), Vec::new());
            return;
        }
        if let Some(desk) = crate::desk::global() {
            let df = desk.desk_file();
            kvm.set_tuning(KvmTuning {
                dead_corners_px: df.me.dead_corners_px as i32,
                crossing_delay_ms: u64::from(df.me.crossing_delay_ms),
            });
            let nodes = df.map_nodes();
            let mut dev_to_conn: BTreeMap<String, usize> = BTreeMap::new();
            for (&cid, (dev_id, _, _, _)) in peers {
                if !dev_id.is_empty() && df.member(dev_id).is_none_or(|m| m.accept_input) {
                    dev_to_conn.insert(dev_id.to_ascii_lowercase(), cid);
                }
            }
            let mpeers: Vec<MeshPeer> = dev_to_conn
                .values()
                .filter_map(|&cid| {
                    let (_, w, h, abs) = peers.get(&cid)?;
                    Some(MeshPeer {
                        peer_id: cid as u64,
                        width: *w,
                        height: *h,
                        absolute: *abs,
                    })
                })
                .collect();
            let id_of = |n: &wb_core::map::MapNode| -> Option<u64> {
                if n.device_id.eq_ignore_ascii_case(&df.me.device_id) {
                    Some(0)
                } else {
                    dev_to_conn
                        .get(&n.device_id.to_ascii_lowercase())
                        .map(|&c| c as u64)
                }
            };
            let active_nodes: Vec<_> = nodes.into_iter().filter(|n| id_of(n).is_some()).collect();
            let mut hops = Vec::new();
            for src in &active_nodes {
                let Some(from_id) = id_of(src) else { continue };
                for seg in compute_segments(src, &active_nodes, DEFAULT_GAP_TOL) {
                    let to_id = if seg.device_id.eq_ignore_ascii_case(&df.me.device_id) {
                        Some(0)
                    } else {
                        dev_to_conn
                            .get(&seg.device_id.to_ascii_lowercase())
                            .map(|&c| c as u64)
                    };
                    if let Some(to_id) = to_id {
                        hops.push(MeshHop {
                            from_id,
                            edge: seg.edge,
                            from_start_bp: seg.my_start_bp,
                            from_end_bp: seg.my_end_bp,
                            to_id,
                            to_start_bp: seg.peer_start_bp,
                            to_end_bp: seg.peer_end_bp,
                        });
                    }
                }
            }
            kvm.set_mesh(mpeers, hops);
        } else if let Some((&cid, &(_, w, h, abs))) = peers.iter().next() {
            kvm.set_mesh(
                vec![MeshPeer {
                    peer_id: cid as u64,
                    width: w,
                    height: h,
                    absolute: abs,
                }],
                vec![
                    MeshHop {
                        from_id: 0,
                        edge: Edge::Right,
                        from_start_bp: 0,
                        from_end_bp: 10_000,
                        to_id: cid as u64,
                        to_start_bp: 0,
                        to_end_bp: 10_000,
                    },
                    MeshHop {
                        from_id: cid as u64,
                        edge: Edge::Left,
                        from_start_bp: 0,
                        from_end_bp: 10_000,
                        to_id: 0,
                        to_start_bp: 0,
                        to_end_bp: 10_000,
                    },
                ],
            );
        }
    };

    loop {
        let now_ms = t0.elapsed().as_millis() as u64;
        let busy = inbound_busy.load(Ordering::Relaxed);
        if busy {
            last_inbound_ms = now_ms;
            last_pt = None;
            if grabbed || kvm.is_remote() {
                kvm.panic_release();
                for (target, act) in kvm.take_targeted_actions() {
                    if let Action::Send(ev) = act
                        && let Some(tid) = target
                    {
                        let _ = kvm_out.send((tid as usize, ev));
                    }
                }
                if grabbed {
                    let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
                    let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
                    let _ = conn.flush();
                    grabbed = false;
                }
            }
        }
        let mut dirty = false;
        while let Ok(cmd) = cmds.try_recv() {
            match cmd {
                OutboundCmd::PeerReady {
                    conn: cid,
                    device_id,
                    width,
                    height,
                    absolute,
                } => {
                    if width == 0 || height == 0 {
                        peers.remove(&cid);
                    } else {
                        peers.insert(cid, (device_id, width, height, absolute));
                    }
                    dirty = true;
                }
                OutboundCmd::ConnClosed { conn: cid } => {
                    if peers.remove(&cid).is_some() {
                        dirty = true;
                    }
                }
                OutboundCmd::Paused(on) => {
                    paused = on;
                    kvm.set_pause(PauseReason::OtherKvm, on);
                }
                OutboundCmd::Panic => kvm.panic_release(),
                OutboundCmd::Stop => {
                    if grabbed {
                        let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
                        let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
                        let _ = conn.flush();
                    }
                    return;
                }
            }
        }
        if dirty || now_ms.saturating_sub(last_mesh_ms) >= 1500 {
            last_mesh_ms = now_ms;
            cur_desktop = geom_rect(&conn);
            kvm.set_desktop(cur_desktop);
            rebuild_mesh(&mut kvm, &peers);
        }

        let mut wait_ms = 250u64;
        if !grabbed {
            if !peers.is_empty()
                && !paused
                && !busy
                && now_ms.saturating_sub(last_inbound_ms) >= 350
                && let Ok(cookie) = conn.query_pointer(root)
                && let Ok(rep) = cookie.reply()
            {
                let pt = (rep.root_x, rep.root_y);
                let moved = last_pt.is_some_and(|p| p != pt);
                let (next_pt, should_feed) = outbound_pointer_step(
                    busy,
                    now_ms.saturating_sub(last_inbound_ms),
                    last_pt,
                    pt,
                    kvm.has_pending_push(),
                );
                last_pt = next_pt;
                if moved || stationary_since_ms == 0 {
                    stationary_since_ms = now_ms;
                }
                if should_feed {
                    let _ = kvm.mouse(
                        now_ms,
                        MouseIn {
                            x: i32::from(rep.root_x),
                            y: i32::from(rep.root_y),
                            injected: false,
                            kind: MouseKind::Move,
                        },
                    );
                }
                let dt = now_ms.saturating_sub(stationary_since_ms);
                let near_edge = rep.root_x <= 96
                    || rep.root_y <= 96
                    || i32::from(rep.root_x) >= cur_desktop.right - 96
                    || i32::from(rep.root_y) >= cur_desktop.bottom - 96;
                wait_ms = if dt < 500 {
                    if near_edge { 8 } else { 25 }
                } else if dt < 5000 {
                    100
                } else {
                    40
                };
            } else if peers.is_empty() || paused {
                wait_ms = 1000;
            }
        } else {
            let mut batch_prev: Option<(i32, i32)> = None;
            let mut need_flush = false;
            while let Ok(Some(ev)) = conn.poll_for_event() {
                match ev {
                    Event::MotionNotify(e) => {
                        let (px, py) = kvm.park_point();
                        let (rx, ry) = (i32::from(e.root_x), i32::from(e.root_y));
                        if rx == px && ry == py {
                            batch_prev = Some((px, py));
                        } else {
                            let (base_x, base_y) = batch_prev.unwrap_or((px, py));
                            let _ = kvm.mouse(
                                now_ms,
                                MouseIn {
                                    x: px + (rx - base_x),
                                    y: py + (ry - base_y),
                                    injected: false,
                                    kind: MouseKind::Move,
                                },
                            );
                            batch_prev = Some((rx, ry));
                            if kvm.is_remote() {
                                let _ = conn.warp_pointer(
                                    x11rb::NONE,
                                    root,
                                    0,
                                    0,
                                    0,
                                    0,
                                    clamp_i16(px),
                                    clamp_i16(py),
                                );
                                batch_prev = None;
                                need_flush = true;
                            }
                        }
                    }
                    Event::ButtonPress(e) | Event::ButtonRelease(e) => {
                        let pressed = e.response_type == xproto::BUTTON_PRESS_EVENT;
                        if pressed && (4..=7).contains(&e.detail) {
                            let (dx, dy) = match e.detail {
                                4 => (0, 120),
                                5 => (0, -120),
                                6 => (-120, 0),
                                7 => (120, 0),
                                _ => (0, 0),
                            };
                            let _ = kvm.mouse(
                                now_ms,
                                MouseIn {
                                    x: 0,
                                    y: 0,
                                    injected: false,
                                    kind: MouseKind::Wheel {
                                        dx_v120: dx,
                                        dy_v120: dy,
                                    },
                                },
                            );
                        } else if let Some(b) = xbutton_to_proto(e.detail) {
                            let _ = kvm.mouse(
                                now_ms,
                                MouseIn {
                                    x: 0,
                                    y: 0,
                                    injected: false,
                                    kind: MouseKind::Button { button: b, pressed },
                                },
                            );
                        }
                    }
                    Event::KeyPress(e) | Event::KeyRelease(e) => {
                        let pressed = e.response_type == xproto::KEY_PRESS_EVENT;
                        let evdev = usize::from(e.detail.saturating_sub(8));
                        let hid = hid_tab.get(evdev).copied().unwrap_or(0);
                        let _ = kvm.key(
                            now_ms,
                            KeyIn {
                                hid,
                                pressed,
                                injected: false,
                            },
                        );
                    }
                    _ => {}
                }
            }
            if need_flush {
                let _ = conn.flush();
            }
            kvm.tick(now_ms);
        }

        for (target, act) in kvm.take_targeted_actions() {
            match act {
                Action::Send(ev) => {
                    if let Some(tid) = target {
                        let _ = kvm_out.send((tid as usize, ev));
                    }
                }
                Action::Park { x, y } => {
                    if !grabbed {
                        let pmask = xproto::EventMask::BUTTON_PRESS
                            | xproto::EventMask::BUTTON_RELEASE
                            | xproto::EventMask::POINTER_MOTION;
                        let pg = conn
                            .grab_pointer(
                                false,
                                root,
                                pmask,
                                xproto::GrabMode::ASYNC,
                                xproto::GrabMode::ASYNC,
                                root,
                                x11rb::NONE,
                                x11rb::CURRENT_TIME,
                            )
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .is_some_and(|r| r.status == xproto::GrabStatus::SUCCESS);
                        if pg {
                            let try_grab_kbd = || {
                                conn.grab_keyboard(
                                    false,
                                    root,
                                    x11rb::CURRENT_TIME,
                                    xproto::GrabMode::ASYNC,
                                    xproto::GrabMode::ASYNC,
                                )
                                .ok()
                                .and_then(|c| c.reply().ok())
                                .is_some_and(|r| r.status == xproto::GrabStatus::SUCCESS)
                            };
                            let mut kg = try_grab_kbd();
                            if !kg {
                                std::thread::sleep(Duration::from_millis(5));
                                kg = try_grab_kbd();
                            }
                            if kg {
                                grabbed = true;
                            } else {
                                let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
                                let _ = conn.flush();
                                kvm.panic_release();
                                for (t2, a2) in kvm.take_targeted_actions() {
                                    if let Action::Send(ev) = a2
                                        && let Some(tid) = t2
                                    {
                                        let _ = kvm_out.send((tid as usize, ev));
                                    }
                                }
                                break;
                            }
                        } else {
                            kvm.panic_release();
                            for (t2, a2) in kvm.take_targeted_actions() {
                                if let Action::Send(ev) = a2
                                    && let Some(tid) = t2
                                {
                                    let _ = kvm_out.send((tid as usize, ev));
                                }
                            }
                            break;
                        }
                    }
                    let _ = conn.warp_pointer(
                        x11rb::NONE,
                        root,
                        0,
                        0,
                        0,
                        0,
                        clamp_i16(x),
                        clamp_i16(y),
                    );
                    let _ = conn.flush();
                }
                Action::Restore { x, y } => {
                    if grabbed {
                        let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
                        let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
                        grabbed = false;
                    }
                    let _ = conn.warp_pointer(
                        x11rb::NONE,
                        root,
                        0,
                        0,
                        0,
                        0,
                        clamp_i16(x),
                        clamp_i16(y),
                    );
                    let _ = conn.flush();
                }
                Action::InjectKey { .. } => {}
            }
        }
        if !kvm.is_remote() && grabbed {
            let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
            let _ = conn.flush();
            grabbed = false;
        }
        if grabbed {
            use std::os::fd::AsRawFd;
            poll_fds(conn.stream().as_raw_fd(), None, 10);
        } else {
            match cmds.recv_timeout(Duration::from_millis(wait_ms)) {
                Ok(cmd) => match cmd {
                    OutboundCmd::PeerReady {
                        conn: cid,
                        device_id,
                        width,
                        height,
                        absolute,
                    } => {
                        if width == 0 || height == 0 {
                            peers.remove(&cid);
                        } else {
                            peers.insert(cid, (device_id, width, height, absolute));
                        }
                        kvm.set_desktop(geom_rect(&conn));
                        rebuild_mesh(&mut kvm, &peers);
                    }
                    OutboundCmd::ConnClosed { conn: cid } => {
                        if peers.remove(&cid).is_some() {
                            kvm.set_desktop(geom_rect(&conn));
                            rebuild_mesh(&mut kvm, &peers);
                        }
                    }
                    OutboundCmd::Paused(on) => {
                        paused = on;
                        kvm.set_pause(PauseReason::OtherKvm, on);
                    }
                    OutboundCmd::Panic => kvm.panic_release(),
                    OutboundCmd::Stop => {
                        let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
                        let _ = conn.ungrab_pointer(x11rb::CURRENT_TIME);
                        let _ = conn.flush();
                        return;
                    }
                },
                Err(std_mpsc::RecvTimeoutError::Timeout) => {}
                Err(std_mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Clipboard (CLIPBOARD selection, text only)
// ---------------------------------------------------------------------------------------------

struct Atoms {
    clipboard: u32,
    utf8: u32,
    utf8_mime: u32,
    image_png: u32,
    targets: u32,
    text: u32,
    string_atom: u32,
    incr: u32,
    props: [u32; 2],
}

#[derive(Clone, Debug)]
struct ConvState {
    prop: u32,
    step: usize,
    retries_left: u8,
    retry_at: Option<std::time::Instant>,
}

/// Ordered X11 selection target fallback chain for clipboard reads.
pub fn clipboard_target_chain(
    utf8: u32,
    utf8_mime: u32,
    text: u32,
    string_atom: u32,
    image_png: u32,
) -> [u32; 5] {
    [utf8, utf8_mime, text, string_atom, image_png]
}

fn intern(conn: &RustConnection, name: &str) -> Result<u32> {
    Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

/// What the selection thread tells the async side.
enum ClipUp {
    Ready,
    Failed(String),
    Local(ClipPayload),
}

fn clip_thread(
    up: mpsc::UnboundedSender<ClipUp>,
    down: std_mpsc::Receiver<ClipPayload>,
    wake_rd: std::os::fd::OwnedFd,
    stats: Arc<ClipStats>,
) {
    if let Err(e) = clip_loop(&up, &down, &wake_rd, &stats) {
        let _ = up.send(ClipUp::Failed(format!("{e:#}")));
    }
}

fn clip_loop(
    up: &mpsc::UnboundedSender<ClipUp>,
    down: &std_mpsc::Receiver<ClipPayload>,
    wake_rd: &std::os::fd::OwnedFd,
    stats: &ClipStats,
) -> Result<()> {
    let (conn, screen) = connect()?;
    if conn
        .extension_information(xfixes::X11_EXTENSION_NAME)?
        .is_none()
    {
        bail!("the X server has no XFIXES extension");
    }
    conn.xfixes_query_version(5, 0)?.reply()?;
    let root = conn.setup().roots[screen].root;
    let win = conn.generate_id()?;
    conn.create_window(
        0,
        win,
        root,
        -10,
        -10,
        1,
        1,
        0,
        xproto::WindowClass::INPUT_ONLY,
        0,
        &xproto::CreateWindowAux::new().event_mask(xproto::EventMask::PROPERTY_CHANGE),
    )?
    .check()?;
    let a = Atoms {
        clipboard: intern(&conn, "CLIPBOARD")?,
        utf8: intern(&conn, "UTF8_STRING")?,
        utf8_mime: intern(&conn, "text/plain;charset=utf-8")?,
        image_png: intern(&conn, "image/png")?,
        targets: intern(&conn, "TARGETS")?,
        text: intern(&conn, "TEXT")?,
        string_atom: u32::from(xproto::AtomEnum::STRING),
        incr: intern(&conn, "INCR")?,
        props: [
            intern(&conn, "WINDOWBRIDGE_CLIP_0")?,
            intern(&conn, "WINDOWBRIDGE_CLIP_1")?,
        ],
    };
    let chain = clipboard_target_chain(a.utf8, a.utf8_mime, a.text, a.string_atom, a.image_png);
    conn.xfixes_select_selection_input(
        win,
        a.clipboard,
        xfixes::SelectionEventMask::SET_SELECTION_OWNER,
    )?
    .check()?;
    conn.flush()?;
    let max_req = conn.maximum_request_bytes();
    let _ = up.send(ClipUp::Ready);
    // The payload we own (the peer's), served to SelectionRequests.
    let mut owned: Option<ClipPayload> = None;
    let mut incr_rx: Option<(u32, u32, Vec<u8>)> = None;
    let mut conv: Option<ConvState> = None;
    let mut prop_idx: usize = 0;
    let emit_raw = |target: u32, raw: Vec<u8>| -> bool {
        if target == a.utf8 || target == a.utf8_mime || target == a.text {
            match String::from_utf8(raw) {
                Ok(t) => return up.send(ClipUp::Local(ClipPayload::Text(t))).is_ok(),
                Err(_) => ClipStats::bump(&stats.errors),
            }
        } else if target == a.string_atom {
            let t = match String::from_utf8(raw) {
                Ok(s) => s,
                Err(e) => e.into_bytes().into_iter().map(char::from).collect(),
            };
            return up.send(ClipUp::Local(ClipPayload::Text(t))).is_ok();
        } else if target == a.image_png && wb_core::clipboard::is_png(&raw) {
            return up
                .send(ClipUp::Local(ClipPayload::Image(bytes::Bytes::from(raw))))
                .is_ok();
        }
        true
    };
    loop {
        // Drain peer->X11 updates BEFORE polling X11 events so no `.reply()` runs between
        // `poll_for_event()` returning `None` and `poll_fds()`.
        loop {
            match down.try_recv() {
                Ok(t) => {
                    owned = Some(t);
                    conn.set_selection_owner(win, a.clipboard, x11rb::CURRENT_TIME)?;
                    let o = conn.get_selection_owner(a.clipboard)?.reply()?.owner;
                    if o == win {
                        ClipStats::bump(&stats.received);
                    } else {
                        owned = None;
                        ClipStats::bump(&stats.errors);
                    }
                }
                Err(std_mpsc::TryRecvError::Empty) => break,
                Err(std_mpsc::TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if let Some(c) = conv.as_mut()
            && let Some(deadline) = c.retry_at
            && std::time::Instant::now() >= deadline
        {
            c.retry_at = None;
            let o = conn.get_selection_owner(a.clipboard)?.reply()?.owner;
            if o != x11rb::NONE && o != win {
                conn.convert_selection(
                    win,
                    a.clipboard,
                    chain[c.step],
                    c.prop,
                    x11rb::CURRENT_TIME,
                )?;
                conn.flush()?;
            } else {
                conv = None;
            }
        }
        while let Some(ev) = conn.poll_for_event()? {
            match ev {
                Event::XfixesSelectionNotify(e) if e.selection == a.clipboard => {
                    if e.owner != win && e.owner != x11rb::NONE {
                        incr_rx = None;
                        prop_idx ^= 1;
                        let prop = a.props[prop_idx];
                        conv = Some(ConvState {
                            prop,
                            step: 0,
                            retries_left: 2,
                            retry_at: None,
                        });
                        conn.convert_selection(
                            win,
                            a.clipboard,
                            chain[0],
                            prop,
                            x11rb::CURRENT_TIME,
                        )?;
                        conn.flush()?;
                    }
                }
                Event::SelectionNotify(e) if e.requestor == win => {
                    if e.property == x11rb::NONE {
                        if let Some(c) = conv.as_mut()
                            && c.retry_at.is_none()
                            && e.target == chain[c.step]
                        {
                            c.step += 1;
                            if c.step < chain.len() {
                                conn.convert_selection(
                                    win,
                                    a.clipboard,
                                    chain[c.step],
                                    c.prop,
                                    x11rb::CURRENT_TIME,
                                )?;
                                conn.flush()?;
                            } else if c.retries_left > 0 {
                                c.retries_left -= 1;
                                c.step = 0;
                                c.retry_at = Some(
                                    std::time::Instant::now()
                                        + std::time::Duration::from_millis(40),
                                );
                            } else {
                                conv = None;
                            }
                        }
                        continue;
                    }
                    let r = conn
                        .get_property(
                            true,
                            win,
                            e.property,
                            xproto::AtomEnum::ANY,
                            0,
                            u32::MAX / 4,
                        )?
                        .reply()?;
                    if r.type_ == a.incr {
                        incr_rx = Some((e.property, e.target, Vec::new()));
                        conv = None;
                        conn.flush()?;
                        continue;
                    }
                    if r.value.is_empty()
                        && e.target != a.image_png
                        && let Some(c) = conv.as_mut()
                        && c.retry_at.is_none()
                        && e.target == chain[c.step]
                    {
                        c.step += 1;
                        if c.step < chain.len() {
                            conn.convert_selection(
                                win,
                                a.clipboard,
                                chain[c.step],
                                c.prop,
                                x11rb::CURRENT_TIME,
                            )?;
                            conn.flush()?;
                            continue;
                        }
                    }
                    conv = None;
                    if !emit_raw(e.target, r.value) {
                        return Ok(());
                    }
                }
                Event::PropertyNotify(e)
                    if e.window == win && e.state == xproto::Property::NEW_VALUE =>
                {
                    if let Some((prop, target, mut buf)) = incr_rx.take() {
                        if e.atom != prop {
                            incr_rx = Some((prop, target, buf));
                            continue;
                        }
                        let r = conn
                            .get_property(true, win, prop, xproto::AtomEnum::ANY, 0, u32::MAX / 4)?
                            .reply()?;
                        if r.value.is_empty() {
                            if !emit_raw(target, buf) {
                                return Ok(());
                            }
                        } else if buf.len() + r.value.len() <= wb_core::clipboard::MAX_IMAGE_BYTES {
                            buf.extend_from_slice(&r.value);
                            incr_rx = Some((prop, target, buf));
                        } else {
                            ClipStats::bump(&stats.skipped_too_big);
                        }
                    }
                }
                Event::SelectionRequest(e) => {
                    let prop = if e.property == x11rb::NONE {
                        e.target
                    } else {
                        e.property
                    };
                    let mut ok = false;
                    if let Some(payload) = owned.as_ref().filter(|_| e.selection == a.clipboard) {
                        match payload {
                            ClipPayload::Text(t) => {
                                if e.target == a.targets {
                                    let list =
                                        [a.targets, a.utf8, a.utf8_mime, a.text, a.string_atom];
                                    conn.change_property32(
                                        xproto::PropMode::REPLACE,
                                        e.requestor,
                                        prop,
                                        xproto::AtomEnum::ATOM,
                                        &list,
                                    )?;
                                    ok = true;
                                } else if (e.target == a.utf8
                                    || e.target == a.utf8_mime
                                    || e.target == a.text
                                    || e.target == a.string_atom)
                                    && t.len() + 64 < max_req
                                {
                                    conn.change_property8(
                                        xproto::PropMode::REPLACE,
                                        e.requestor,
                                        prop,
                                        if e.target == a.text { a.utf8 } else { e.target },
                                        t.as_bytes(),
                                    )?;
                                    ok = true;
                                }
                            }
                            ClipPayload::Image(png) => {
                                if e.target == a.targets {
                                    let list = [a.targets, a.image_png];
                                    conn.change_property32(
                                        xproto::PropMode::REPLACE,
                                        e.requestor,
                                        prop,
                                        xproto::AtomEnum::ATOM,
                                        &list,
                                    )?;
                                    ok = true;
                                } else if e.target == a.image_png && png.len() + 64 < max_req {
                                    conn.change_property8(
                                        xproto::PropMode::REPLACE,
                                        e.requestor,
                                        prop,
                                        a.image_png,
                                        png,
                                    )?;
                                    ok = true;
                                }
                            }
                        }
                    }
                    let n = xproto::SelectionNotifyEvent {
                        response_type: xproto::SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: e.time,
                        requestor: e.requestor,
                        selection: e.selection,
                        target: e.target,
                        property: if ok { prop } else { x11rb::NONE },
                    };
                    conn.send_event(false, e.requestor, xproto::EventMask::NO_EVENT, n)?;
                    conn.flush()?;
                }
                Event::SelectionClear(e) if e.selection == a.clipboard => {
                    owned = None;
                }
                _ => {}
            }
        }
        conn.flush()?;
        let timeout_ms = conv.as_ref().and_then(|c| c.retry_at).map_or(-1, |dl| {
            dl.saturating_duration_since(std::time::Instant::now())
                .as_millis()
                .clamp(1, 40) as i32
        });
        {
            use std::os::fd::AsRawFd;
            poll_fds(
                conn.stream().as_raw_fd(),
                Some(wake_rd.as_raw_fd()),
                timeout_ms,
            );
        }
    }
}

/// Shared clipboard (text + PNG) through the X11 CLIPBOARD selection (counterpart of the Klipper
/// task). Without a usable display: one warning, `clipboard.enabled` false.
pub async fn clipboard_task(
    out: broadcast::Sender<ClipPayload>,
    mut peer_clip: mpsc::UnboundedReceiver<ClipPayload>,
    stats: Arc<ClipStats>,
) {
    use std::os::fd::AsRawFd;
    use wb_core::clipboard::{ClipSync, Local};
    let (up_tx, mut up_rx) = mpsc::unbounded_channel();
    let (down_tx, down_rx) = std_mpsc::channel::<ClipPayload>();
    let Ok(wake) = WakePipe::new() else {
        warn!("shared clipboard unavailable (X11 wake pipe)");
        stats.enabled.store(false, Ordering::Relaxed);
        return;
    };
    let wake_tx = WakeTx(wake.wr.as_raw_fd());
    let _wake_wr = wake.wr;
    let st = stats.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("wb-clip-x11".into())
        .spawn(move || clip_thread(up_tx, down_rx, wake.rd, st))
    {
        warn!("shared clipboard unavailable (X11 thread): {e}");
        stats.enabled.store(false, Ordering::Relaxed);
        return;
    }
    match up_rx.recv().await {
        Some(ClipUp::Ready) => {
            info!("shared clipboard: on (text + PNG, X11 CLIPBOARD selection)")
        }
        Some(ClipUp::Failed(e)) => {
            warn!("shared clipboard unavailable (X11): {e}");
            stats.enabled.store(false, Ordering::Relaxed);
            return;
        }
        _ => {
            stats.enabled.store(false, Ordering::Relaxed);
            return;
        }
    }
    let mut sync = ClipSync::default();
    let t0 = std::time::Instant::now();
    loop {
        tokio::select! {
            m = up_rx.recv() => {
                match m {
                    Some(ClipUp::Local(payload)) => {
                        if !stats.active() {
                            continue;
                        }
                        let now_ms = t0.elapsed().as_millis() as u64;
                        let dec = match &payload {
                            ClipPayload::Text(text) => sync.on_local(now_ms, text),
                            ClipPayload::Image(png) => sync.on_local_image(now_ms, png),
                        };
                        match dec {
                            Local::Send => {
                                let _ = out.send(payload);
                                ClipStats::bump(&stats.sent);
                            }
                            Local::TooBig => ClipStats::bump(&stats.skipped_too_big),
                            Local::Ignore => {}
                        }
                    }
                    Some(ClipUp::Failed(e)) => {
                        warn!("shared clipboard (X11) stopped: {e}");
                        stats.enabled.store(false, Ordering::Relaxed);
                        break;
                    }
                    Some(ClipUp::Ready) => {}
                    None => break,
                }
            }
            p = peer_clip.recv() => {
                let Some(p) = p else { break };
                let now_ms = t0.elapsed().as_millis() as u64;
                let ok = match &p {
                    ClipPayload::Text(t) => sync.on_peer(now_ms, t),
                    ClipPayload::Image(png) => sync.on_peer_image(now_ms, png),
                };
                if stats.active() && ok {
                    if down_tx.send(p).is_err() {
                        ClipStats::bump(&stats.errors);
                    } else {
                        wake_tx.wake();
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Hotkeys (XGrabKey)
// ---------------------------------------------------------------------------------------------

/// One shortcut to grab: Qt-style `keys` (`Meta+Alt+Shift+Right`) and the payload fields.
#[derive(Clone, Debug)]
pub struct HotkeySpec {
    pub keys: String,
    pub arrow: String,
    pub action: String,
}

/// X modifier mask bits.
const SHIFT: u16 = 1;
const LOCK: u16 = 1 << 1;
const CONTROL: u16 = 1 << 2;
const MOD1: u16 = 1 << 3; // Alt
const MOD2: u16 = 1 << 4; // NumLock
const MOD4: u16 = 1 << 6; // Super / Meta
const RELEVANT: u16 = SHIFT | CONTROL | MOD1 | MOD4;

/// Parse a Qt key sequence of modifiers + key into `(modifier mask, keysym)`.
pub fn parse_keys(keys: &str) -> Option<(u16, u32)> {
    let mut mask = 0u16;
    let mut sym = None;
    for t in keys.split('+').map(str::trim) {
        let low = t.to_ascii_lowercase();
        match low.as_str() {
            "meta" | "super" | "win" => mask |= MOD4,
            "ctrl" | "control" => mask |= CONTROL,
            "alt" => mask |= MOD1,
            "shift" => mask |= SHIFT,
            "left" => sym = Some(0xff51),
            "up" => sym = Some(0xff52),
            "right" => sym = Some(0xff53),
            "down" => sym = Some(0xff54),
            "home" => sym = Some(0xff50),
            "end" => sym = Some(0xff57),
            "pageup" | "pgup" => sym = Some(0xff55),
            "pagedown" | "pgdn" => sym = Some(0xff56),
            "backspace" | "bksp" => sym = Some(0xff08),
            "tab" => sym = Some(0xff09),
            "enter" | "return" => sym = Some(0xff0d),
            "escape" | "esc" => sym = Some(0xff1b),
            "delete" | "del" => sym = Some(0xffff),
            "space" => sym = Some(0x0020),
            s if s.len() == 1 && s.as_bytes()[0].is_ascii_alphanumeric() => {
                sym = Some(u32::from(s.as_bytes()[0]));
            }
            s if s.starts_with('f') => {
                let n: u32 = s[1..].parse().ok()?;
                if (1..=12).contains(&n) {
                    sym = Some(0xffbe + (n - 1));
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some((mask, sym?))
}

/// The keycodes that produce `sym` (any column of the core keyboard mapping).
fn keycodes_for(min: u8, per: u8, syms: &[u32], sym: u32) -> Vec<u8> {
    let per = usize::from(per.max(1));
    syms.chunks(per)
        .enumerate()
        .filter(|(_, c)| c.contains(&sym))
        .filter_map(|(i, _)| u8::try_from(usize::from(min) + i).ok())
        .collect()
}

struct HotkeyThread {
    stop: Arc<AtomicBool>,
    wake_wr: std::os::fd::OwnedFd,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for HotkeyThread {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        self.stop.store(true, Ordering::Relaxed);
        WakeTx(self.wake_wr.as_raw_fd()).wake();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

type HotkeyChan = (
    mpsc::UnboundedSender<Value>,
    Mutex<Option<mpsc::UnboundedReceiver<Value>>>,
);

static HOTKEY_CHAN: OnceLock<HotkeyChan> = OnceLock::new();
static HOTKEYS: Mutex<Option<HotkeyThread>> = Mutex::new(None);

fn hotkey_chan() -> &'static HotkeyChan {
    HOTKEY_CHAN.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, Mutex::new(Some(rx)))
    })
}

/// The `hotkey` payloads (`{"key","action","active":null}`) of grabbed shortcuts; once.
pub fn take_hotkey_events() -> Option<mpsc::UnboundedReceiver<Value>> {
    hotkey_chan()
        .1
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

/// Grab (or replace) the shortcuts. Errors when the display is unusable or a key is taken.
pub fn install_hotkeys(specs: &[HotkeySpec]) -> Result<()> {
    let mut slot = HOTKEYS.lock().unwrap_or_else(|e| e.into_inner());
    *slot = None; // ungrab the previous set first
    let mut grabs = Vec::new();
    for s in specs {
        let (mask, sym) =
            parse_keys(&s.keys).ok_or_else(|| anyhow!("unsupported keys {:?}", s.keys))?;
        grabs.push((mask, sym, s.arrow.clone(), s.action.clone()));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let wake = WakePipe::new()?;
    let (res_tx, res_rx) = std_mpsc::channel::<Result<()>>();
    let tx = hotkey_chan().0.clone();
    let st = stop.clone();
    let wake_rd = wake.rd;
    let join = std::thread::Builder::new()
        .name("wb-hotkeys-x11".into())
        .spawn(move || hotkey_thread(grabs, tx, st, wake_rd, res_tx))?;
    match res_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {
            *slot = Some(HotkeyThread {
                stop,
                wake_wr: wake.wr,
                join: Some(join),
            });
            Ok(())
        }
        Ok(Err(e)) => {
            let _ = join.join();
            Err(e)
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            bail!("X11 hotkey thread did not answer")
        }
    }
}

/// Ungrab everything (agent shutdown).
pub fn remove_hotkeys() {
    *HOTKEYS.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

type Grab = (u16, u32, String, String);

fn hotkey_thread(
    grabs: Vec<Grab>,
    tx: mpsc::UnboundedSender<Value>,
    stop: Arc<AtomicBool>,
    wake_rd: std::os::fd::OwnedFd,
    res: std_mpsc::Sender<Result<()>>,
) {
    let setup = (|| -> Result<_> {
        let (conn, screen) = connect()?;
        let root = conn.setup().roots[screen].root;
        let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
        let map = conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
        let mut bound: Vec<(u8, u16, String, String)> = Vec::new();
        for (mask, sym, arrow, action) in &grabs {
            let kcs = keycodes_for(min, map.keysyms_per_keycode, &map.keysyms, *sym);
            if kcs.is_empty() {
                bail!("no keycode for the {arrow} arrow");
            }
            for kc in kcs {
                for extra in [0, LOCK, MOD2, LOCK | MOD2] {
                    conn.grab_key(
                        false,
                        root,
                        xproto::ModMask::from(*mask | extra),
                        kc,
                        xproto::GrabMode::ASYNC,
                        xproto::GrabMode::ASYNC,
                    )?
                    .check()
                    .with_context(|| format!("XGrabKey {arrow} (already bound by the desktop?)"))?;
                }
                bound.push((kc, *mask, arrow.clone(), action.clone()));
            }
        }
        conn.flush()?;
        Ok((conn, root, bound))
    })();
    let (conn, root, bound) = match setup {
        Ok(v) => {
            let _ = res.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = res.send(Err(e));
            return;
        }
    };
    while !stop.load(Ordering::Relaxed) {
        loop {
            match conn.poll_for_event() {
                Ok(Some(Event::KeyPress(e))) => {
                    let state = u16::from(e.state) & RELEVANT;
                    if let Some((_, _, arrow, action)) = bound
                        .iter()
                        .find(|(kc, m, ..)| *kc == e.detail && *m == state)
                    {
                        let active = active_hotkey_json(&conn, root);
                        let _ = tx.send(json!({"key": arrow, "action": action, "active": active}));
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    warn!("X11 hotkeys: connection lost: {e:#}");
                    return;
                }
            }
        }
        {
            use std::os::fd::AsRawFd;
            poll_fds(conn.stream().as_raw_fd(), Some(wake_rd.as_raw_fd()), -1);
        }
    }
    for (kc, mask, ..) in &bound {
        for extra in [0, LOCK, MOD2, LOCK | MOD2] {
            let _ = conn.ungrab_key(*kc, root, xproto::ModMask::from(*mask | extra));
        }
    }
    let _ = conn.flush();
}

// ---------------------------------------------------------------------------------------------
// EWMH + RandR window management (outputs, active window, PiP placement & focus hand-back)
// ---------------------------------------------------------------------------------------------

/// Format an X11 window ID as the `uuid` string stored in `WindowRef` / `PlacedWindow`.
pub fn format_x11_uuid(xid: u32) -> String {
    format!("0x{xid:x}")
}

/// Parse an X11 `uuid` (`"0x..."` or decimal) back into a non-zero `xid`.
pub fn parse_x11_uuid(uuid: &str) -> Option<u32> {
    let s = uuid.trim();
    let xid = if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(h, 16).ok()?
    } else {
        s.parse::<u32>().ok()?
    };
    (xid != 0).then_some(xid)
}

/// Intersect a monitor's raw geometry with the EWMH `_NET_WORKAREA` so desktop panels are excluded;
/// falls back to `geom` when `_NET_WORKAREA` does not overlap `geom`.
pub fn intersect_rect(geom: Rect, work: Rect) -> Rect {
    let x1 = geom.x.max(work.x);
    let y1 = geom.y.max(work.y);
    let x2 = (geom.x + geom.width).min(work.x + work.width);
    let y2 = (geom.y + geom.height).min(work.y + work.height);
    if x2 > x1 && y2 > y1 {
        Rect::new(x1, y1, x2 - x1, y2 - y1)
    } else {
        geom
    }
}

/// Extract the EWMH `_NET_WORKAREA` `(x, y, width, height)` for `desktop` (fallback: desktop 0).
pub fn parse_workarea_for_desktop(vals: &[u32], desktop: u32) -> Option<Rect> {
    let idx = (desktop as usize).saturating_mul(4);
    let slice = if vals.len() >= idx + 4 {
        &vals[idx..idx + 4]
    } else if vals.len() >= 4 {
        &vals[..4]
    } else {
        return None;
    };
    let (x, y, w, h) = (
        slice[0] as i32,
        slice[1] as i32,
        slice[2] as i32,
        slice[3] as i32,
    );
    (w > 0 && h > 0).then(|| Rect::new(x, y, w, h))
}

/// Parse X11 `WM_CLASS` (`"instance\0general\0"`): prefer `general` (`res_class`), else `instance`.
pub fn parse_wm_class(bytes: &[u8]) -> String {
    let mut parts = bytes
        .split(|&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned());
    let inst = parts.next().unwrap_or_default();
    let general = parts.next().unwrap_or_default();
    if !general.is_empty() { general } else { inst }
}

fn read_u32_prop(conn: &RustConnection, win: xproto::Window, atom: u32) -> Option<u32> {
    let r = conn
        .get_property(false, win, atom, xproto::AtomEnum::ANY, 0, 4)
        .ok()?
        .reply()
        .ok()?;
    r.value32()?.next()
}

fn read_u32_vec_prop(conn: &RustConnection, win: xproto::Window, atom: u32) -> Vec<u32> {
    let Ok(c) = conn.get_property(false, win, atom, xproto::AtomEnum::ANY, 0, 256) else {
        return Vec::new();
    };
    let Ok(r) = c.reply() else {
        return Vec::new();
    };
    r.value32().map_or_else(Vec::new, Iterator::collect)
}

fn read_active_xid(conn: &RustConnection, root: xproto::Window) -> Option<u32> {
    let atom = intern(conn, "_NET_ACTIVE_WINDOW").ok()?;
    let xid = read_u32_prop(conn, root, atom)?;
    (xid != 0).then_some(xid)
}

fn window_ref_conn(conn: &RustConnection, xid: u32) -> Option<WindowRef> {
    if xid == 0 {
        return None;
    }
    conn.get_geometry(xid).ok()?.reply().ok()?;
    let pid = intern(conn, "_NET_WM_PID")
        .ok()
        .and_then(|a| read_u32_prop(conn, xid, a))
        .unwrap_or(0);
    let resource_class = conn
        .get_property(
            false,
            xid,
            xproto::AtomEnum::WM_CLASS,
            xproto::AtomEnum::STRING,
            0,
            256,
        )
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| parse_wm_class(&r.value))
        .unwrap_or_default();
    let caption = intern(conn, "_NET_WM_NAME")
        .ok()
        .and_then(|a| {
            conn.get_property(false, xid, a, xproto::AtomEnum::ANY, 0, 512)
                .ok()?
                .reply()
                .ok()
        })
        .filter(|r| !r.value.is_empty())
        .or_else(|| {
            conn.get_property(
                false,
                xid,
                xproto::AtomEnum::WM_NAME,
                xproto::AtomEnum::ANY,
                0,
                512,
            )
            .ok()?
            .reply()
            .ok()
        })
        .map(|r| String::from_utf8_lossy(&r.value).into_owned())
        .unwrap_or_default();
    Some(WindowRef {
        uuid: format_x11_uuid(xid),
        pid,
        caption,
        resource_class,
    })
}

fn active_hotkey_json(conn: &RustConnection, root: xproto::Window) -> Value {
    let Some(xid) = read_active_xid(conn, root) else {
        return Value::Null;
    };
    let Some(w) = window_ref_conn(conn, xid) else {
        return Value::Null;
    };
    json!({
        "pid": w.pid,
        "resourceClass": w.resource_class,
        "desktopFileName": "",
    })
}

/// Query all active X11 outputs via RandR 1.5 (fallback RandR 1.3 CRTCs, then root window),
/// intersecting each monitor's work area with EWMH `_NET_WORKAREA`.
pub fn outputs() -> Result<Vec<OutputInfo>> {
    let (conn, screen) = connect()?;
    let root = conn
        .setup()
        .roots
        .get(screen)
        .ok_or_else(|| anyhow!("X screen {screen} missing"))?
        .root;
    let rg = conn.get_geometry(root)?.reply()?;
    let root_rect = Rect::new(
        0,
        0,
        i32::from(rg.width).max(1),
        i32::from(rg.height).max(1),
    );
    let cur_desk = intern(&conn, "_NET_CURRENT_DESKTOP")
        .ok()
        .and_then(|a| read_u32_prop(&conn, root, a))
        .unwrap_or(0);
    let net_work = intern(&conn, "_NET_WORKAREA")
        .ok()
        .map(|a| read_u32_vec_prop(&conn, root, a))
        .and_then(|v| parse_workarea_for_desktop(&v, cur_desk))
        .unwrap_or(root_rect);

    let mut outs = Vec::new();
    let has_randr = conn
        .extension_information(x11rb::protocol::randr::X11_EXTENSION_NAME)?
        .is_some();
    if has_randr
        && let Ok(ver_cookie) = conn.randr_query_version(1, 5)
        && let Ok(ver) = ver_cookie.reply()
    {
        if (ver.major_version, ver.minor_version) >= (1, 5)
            && let Ok(mc) = conn.randr_get_monitors(root, true)
            && let Ok(mr) = mc.reply()
        {
            for (i, m) in mr.monitors.iter().enumerate() {
                if m.width == 0 || m.height == 0 {
                    continue;
                }
                let name = conn
                    .get_atom_name(m.name)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| String::from_utf8_lossy(&r.name).into_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("X11-{i}"));
                let geom = Rect::new(
                    i32::from(m.x),
                    i32::from(m.y),
                    i32::from(m.width),
                    i32::from(m.height),
                );
                outs.push(OutputInfo {
                    name,
                    geometry: geom,
                    work_area: intersect_rect(geom, net_work),
                    scale: 1.0,
                });
            }
        }
        if outs.is_empty()
            && (ver.major_version, ver.minor_version) >= (1, 3)
            && let Ok(sc) = conn.randr_get_screen_resources_current(root)
            && let Ok(sr) = sc.reply()
        {
            for (i, &out_id) in sr.outputs.iter().enumerate() {
                let Ok(oc) = conn.randr_get_output_info(out_id, sr.config_timestamp) else {
                    continue;
                };
                let Ok(oi) = oc.reply() else { continue };
                if oi.crtc == 0 {
                    continue;
                }
                let Ok(cc) = conn.randr_get_crtc_info(oi.crtc, sr.config_timestamp) else {
                    continue;
                };
                let Ok(ci) = cc.reply() else { continue };
                if ci.width == 0 || ci.height == 0 {
                    continue;
                }
                let name = String::from_utf8_lossy(&oi.name).into_owned();
                let name = if name.is_empty() {
                    format!("X11-{i}")
                } else {
                    name
                };
                let geom = Rect::new(
                    i32::from(ci.x),
                    i32::from(ci.y),
                    i32::from(ci.width),
                    i32::from(ci.height),
                );
                outs.push(OutputInfo {
                    name,
                    geometry: geom,
                    work_area: intersect_rect(geom, net_work),
                    scale: 1.0,
                });
            }
        }
    }
    if outs.is_empty() {
        outs.push(OutputInfo {
            name: "X11-0".into(),
            geometry: root_rect,
            work_area: net_work,
            scale: 1.0,
        });
    }
    Ok(outs)
}

/// Currently active X11 window (`_NET_ACTIVE_WINDOW`), if any.
pub fn active_window() -> Result<Option<WindowRef>> {
    let (conn, screen) = connect()?;
    let root = conn
        .setup()
        .roots
        .get(screen)
        .ok_or_else(|| anyhow!("X screen {screen} missing"))?
        .root;
    let Some(xid) = read_active_xid(&conn, root) else {
        return Ok(None);
    };
    Ok(window_ref_conn(&conn, xid))
}

fn window_state_conn(
    conn: &RustConnection,
    root: xproto::Window,
    xid: u32,
) -> Result<PlacedWindow> {
    let g = conn.get_geometry(xid)?.reply()?;
    let tr = conn.translate_coordinates(xid, root, 0, 0)?.reply()?;
    let state_atom = intern(conn, "_NET_WM_STATE")?;
    let above_atom = intern(conn, "_NET_WM_STATE_ABOVE")?;
    let keep_above = read_u32_vec_prop(conn, xid, state_atom).contains(&above_atom);
    Ok(PlacedWindow {
        uuid: format_x11_uuid(xid),
        geometry: Rect::new(
            i32::from(tr.dst_x),
            i32::from(tr.dst_y),
            i32::from(g.width),
            i32::from(g.height),
        ),
        keep_above,
    })
}

/// Read back an X11 window's root-relative geometry and `_NET_WM_STATE_ABOVE` state.
pub fn window_state(xid: u32) -> Result<PlacedWindow> {
    let (conn, screen) = connect()?;
    let root = conn
        .setup()
        .roots
        .get(screen)
        .ok_or_else(|| anyhow!("X screen {screen} missing"))?
        .root;
    window_state_conn(&conn, root, xid)
}

fn send_root_client_message(
    conn: &RustConnection,
    root: xproto::Window,
    win: xproto::Window,
    ty: u32,
    data: [u32; 5],
) -> Result<()> {
    let ev = xproto::ClientMessageEvent::new(32, win, ty, data);
    conn.send_event(
        false,
        root,
        xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
        ev,
    )?;
    Ok(())
}

fn apply_x11_placement(
    conn: &RustConnection,
    root: xproto::Window,
    xid: u32,
    rect: Rect,
    keep_above: bool,
) -> Result<()> {
    let w = rect.width.max(1) as u32;
    let h = rect.height.max(1) as u32;
    let state_atom = intern(conn, "_NET_WM_STATE")?;
    let above_atom = intern(conn, "_NET_WM_STATE_ABOVE")?;
    let action = u32::from(keep_above); // 1 = _NET_WM_STATE_ADD, 0 = _NET_WM_STATE_REMOVE
    send_root_client_message(conn, root, xid, state_atom, [action, above_atom, 0, 2, 0])?;
    if let Ok(mr_atom) = intern(conn, "_NET_MOVERESIZE_WINDOW") {
        // StaticGravity (10) | x/y/w/h present (0x0F << 8) | source indication = 2 (pager/tool).
        let flags: u32 = 10 | (0x0F << 8) | (2 << 12);
        let _ = send_root_client_message(
            conn,
            root,
            xid,
            mr_atom,
            [flags, rect.x as u32, rect.y as u32, w, h],
        );
    }
    conn.configure_window(
        xid,
        &xproto::ConfigureWindowAux::new()
            .x(rect.x)
            .y(rect.y)
            .width(w)
            .height(h),
    )?;
    conn.flush()?;
    Ok(())
}

fn activate_conn(conn: &RustConnection, root: xproto::Window, xid: u32) -> Result<WindowRef> {
    let active_atom = intern(conn, "_NET_ACTIVE_WINDOW")?;
    send_root_client_message(
        conn,
        root,
        xid,
        active_atom,
        [2, x11rb::CURRENT_TIME, 0, 0, 0],
    )?;
    let _ = conn.set_input_focus(xproto::InputFocus::POINTER_ROOT, xid, x11rb::CURRENT_TIME);
    conn.flush()?;
    window_ref_conn(conn, xid).ok_or_else(|| anyhow!("X11 window 0x{xid:x} is gone"))
}

/// Activate a specific X11 window (`_NET_ACTIVE_WINDOW`, used only to hand focus back).
pub fn activate_window(xid: u32) -> Result<WindowRef> {
    let (conn, screen) = connect()?;
    let root = conn
        .setup()
        .roots
        .get(screen)
        .ok_or_else(|| anyhow!("X screen {screen} missing"))?
        .root;
    activate_conn(&conn, root, xid)
}

/// Move/resize an existing X11 PiP window and enforce `_NET_WM_STATE_ABOVE` (`pip-size` / `pip-resize`).
pub fn place(xid: u32, rect: Rect, keep_above: bool) -> Result<PlacedWindow> {
    let (conn, screen) = connect()?;
    let root = conn
        .setup()
        .roots
        .get(screen)
        .ok_or_else(|| anyhow!("X screen {screen} missing"))?
        .root;
    apply_x11_placement(&conn, root, xid, rect, keep_above)?;
    std::thread::sleep(Duration::from_millis(15));
    window_state_conn(&conn, root, xid)
}

/// Wait briefly for the newly created X11 PiP window to become viewable, apply EWMH keep-above +
/// geometry, and hand focus back to `prev` if the window manager activated the PiP.
pub fn place_when_mapped(
    xid: u32,
    rect: Rect,
    keep_above: bool,
    prev: Option<WindowRef>,
    timeout: Duration,
) -> Result<MappedPlacement> {
    let (conn, screen) = connect()?;
    let root = conn
        .setup()
        .roots
        .get(screen)
        .ok_or_else(|| anyhow!("X screen {screen} missing"))?
        .root;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match conn.get_window_attributes(xid)?.reply() {
            Ok(a) if a.map_state == xproto::MapState::VIEWABLE => break,
            Ok(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => break,
        }
    }
    apply_x11_placement(&conn, root, xid, rect, keep_above)?;
    std::thread::sleep(Duration::from_millis(20));
    let mut st = window_state_conn(&conn, root, xid)?;
    if !st.geometry.approx_eq(&rect, 2) {
        apply_x11_placement(&conn, root, xid, rect, keep_above)?;
        std::thread::sleep(Duration::from_millis(15));
        st = window_state_conn(&conn, root, xid)?;
    }
    let active_now = read_active_xid(&conn, root);
    let stole_focus = active_now == Some(xid);
    let mut handed_back = false;
    if stole_focus
        && let Some(prev_ref) = &prev
        && let Some(prev_xid) = parse_x11_uuid(&prev_ref.uuid)
        && prev_xid != xid
        && activate_conn(&conn, root, prev_xid).is_ok()
    {
        std::thread::sleep(Duration::from_millis(10));
        handed_back = read_active_xid(&conn, root) != Some(xid);
    }
    let active_after = read_active_xid(&conn, root).and_then(|a| window_ref_conn(&conn, a));
    Ok(MappedPlacement {
        uuid: st.uuid,
        geometry: st.geometry,
        keep_above: st.keep_above,
        stole_focus,
        handed_back,
        prev,
        active_after,
    })
}

pub fn start_drag_watcher(rt: tokio::runtime::Handle) {
    if backend() != Backend::X11 || std::env::var_os("WB_NO_DRAG_TELEPORT").is_some() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("wb-drag-x11".into())
        .spawn(move || drag_watcher_loop(rt));
}

/// Per-window X11 drag tracker so an unrelated window's `ConfigureNotify` mid-drag cannot
/// clobber the dragged window's pre-drag `old_rect` or hijack drag completion.
struct DragTracker {
    resting: std::collections::HashMap<u32, [i32; 4]>,
    pending: std::collections::HashMap<u32, ([i32; 4], [i32; 4], std::time::Instant)>,
}

impl DragTracker {
    const SETTLE: Duration = Duration::from_millis(60);

    fn new() -> Self {
        Self {
            resting: std::collections::HashMap::new(),
            pending: std::collections::HashMap::new(),
        }
    }

    fn timeout_ms(&self, now: std::time::Instant) -> i32 {
        let Some(min_left) = self
            .pending
            .values()
            .map(|(_, _, t)| Self::SETTLE.saturating_sub(now.saturating_duration_since(*t)))
            .min()
        else {
            return -1;
        };
        (min_left.as_millis() as i32).max(1)
    }

    fn on_configure(&mut self, xid: u32, cur: [i32; 4], now: std::time::Instant) {
        let old = self.resting.get(&xid).copied().unwrap_or(cur);
        if cur != old {
            if let Some(entry) = self.pending.get_mut(&xid) {
                entry.1 = cur;
                entry.2 = now;
            } else {
                if self.pending.len() >= 32
                    && let Some(&oldest) = self
                        .pending
                        .iter()
                        .min_by_key(|(_, (_, _, t))| *t)
                        .map(|(k, _)| k)
                {
                    self.pending.remove(&oldest);
                }
                self.pending.insert(xid, (old, cur, now));
            }
        }
        if self.resting.len() > 512 {
            let keep: Vec<(u32, [i32; 4])> = self
                .pending
                .iter()
                .map(|(&k, &(_, new_r, _))| (k, new_r))
                .collect();
            self.resting.clear();
            for (k, r) in keep {
                self.resting.insert(k, r);
            }
        }
        self.resting.insert(xid, cur);
    }

    fn on_destroy(&mut self, xid: u32) {
        self.resting.remove(&xid);
        self.pending.remove(&xid);
    }

    fn has_due(&self, now: std::time::Instant) -> bool {
        self.pending
            .values()
            .any(|(_, _, t)| now.saturating_duration_since(*t) >= Self::SETTLE)
    }

    fn hold_all(&mut self, now: std::time::Instant) {
        for entry in self.pending.values_mut() {
            entry.2 = now;
        }
    }

    fn take_settled(&mut self, now: std::time::Instant) -> Vec<(u32, [i32; 4], [i32; 4])> {
        let ready: Vec<u32> = self
            .pending
            .iter()
            .filter(|(_, (_, _, t))| now.saturating_duration_since(*t) >= Self::SETTLE)
            .map(|(&k, _)| k)
            .collect();
        let mut out = Vec::with_capacity(ready.len());
        for k in ready {
            if let Some((old_r, new_r, _)) = self.pending.remove(&k) {
                out.push((k, old_r, new_r));
            }
        }
        out
    }

    fn set_resting(&mut self, xid: u32, rect: [i32; 4]) {
        self.resting.insert(xid, rect);
        self.pending.remove(&xid);
    }
}

/// EWMH `_NET_MOVERESIZE_WINDOW` flags to move a window's outer frame top-left `(x, y)` (and
/// optionally restore `(w, h)` when an OS edge-tile changed its size).
fn net_moveresize_xy_flags() -> u32 {
    1 | (0x03 << 8) | (2 << 12)
}

fn net_moveresize_xywh_flags() -> u32 {
    1 | (0x0f << 8) | (2 << 12)
}

/// Move a dragged X11 window back to its pre-drag outer-frame `[x, y, w, h]` before snapshotting
/// and parking, so returning the lease puts it back cleanly on-screen instead of half off-edge or
/// half-tiled by `xfwm4`'s `tile_on_move`.
fn restore_pre_drag_position(
    conn: &RustConnection,
    root: xproto::Window,
    frame_xid: u32,
    client_xid: u32,
    old_rect: [i32; 4],
    new_rect: [i32; 4],
) {
    let size_changed =
        (new_rect[2] - old_rect[2]).abs() > 8 || (new_rect[3] - old_rect[3]).abs() > 8;
    if size_changed
        && let (Ok(st_atom), Ok(mv_atom), Ok(mh_atom)) = (
            intern(conn, "_NET_WM_STATE"),
            intern(conn, "_NET_WM_STATE_MAXIMIZED_VERT"),
            intern(conn, "_NET_WM_STATE_MAXIMIZED_HORZ"),
        )
    {
        // _NET_WM_STATE_REMOVE = 0
        let _ =
            send_root_client_message(conn, root, client_xid, st_atom, [0, mv_atom, mh_atom, 2, 0]);
    }
    let flags = if size_changed && old_rect[2] > 0 && old_rect[3] > 0 {
        net_moveresize_xywh_flags()
    } else {
        net_moveresize_xy_flags()
    };
    let sent_ewmh = intern(conn, "_NET_MOVERESIZE_WINDOW")
        .ok()
        .is_some_and(|mr_atom| {
            send_root_client_message(
                conn,
                root,
                client_xid,
                mr_atom,
                [
                    flags,
                    old_rect[0] as u32,
                    old_rect[1] as u32,
                    if size_changed {
                        old_rect[2].max(0) as u32
                    } else {
                        0
                    },
                    if size_changed {
                        old_rect[3].max(0) as u32
                    } else {
                        0
                    },
                ],
            )
            .is_ok()
        });
    if frame_xid == client_xid || !sent_ewmh {
        let mut aux = xproto::ConfigureWindowAux::new()
            .x(old_rect[0])
            .y(old_rect[1]);
        if size_changed && old_rect[2] > 0 && old_rect[3] > 0 {
            aux = aux.width(old_rect[2] as u32).height(old_rect[3] as u32);
        }
        let _ = conn.configure_window(client_xid, &aux);
    }
    let _ = conn.flush();
    // Give a reparenting WM a brief window (up to 40 ms) to process the ClientMessage so
    // `find_x11_window` snapshots the restored on-screen coordinates.
    let deadline = std::time::Instant::now() + Duration::from_millis(40);
    loop {
        if let Ok(c) = conn.get_geometry(frame_xid)
            && let Ok(g) = c.reply()
            && (i32::from(g.x) - old_rect[0]).abs() <= 4
            && (i32::from(g.y) - old_rect[1]).abs() <= 4
        {
            break;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn drag_watcher_loop(rt: tokio::runtime::Handle) {
    use std::os::fd::AsRawFd;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{self, ConnectionExt as _, EventMask};
    let Ok((conn, screen_num)) = connect() else {
        return;
    };
    let root = conn.setup().roots[screen_num].root;
    let fallback_desktop = {
        let scr = &conn.setup().roots[screen_num];
        [
            0,
            0,
            i32::from(scr.width_in_pixels),
            i32::from(scr.height_in_pixels),
        ]
    };
    let _ = conn.change_window_attributes(
        root,
        &xproto::ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
    );
    let _ = conn.flush();
    let xfd = conn.stream().as_raw_fd();
    let my_pid = std::process::id();
    let net_wm_pid = intern(&conn, "_NET_WM_PID").ok();
    let net_client_list = intern(&conn, "_NET_CLIENT_LIST").ok();
    let wm_state = intern(&conn, "WM_STATE").ok();
    let mut tracker = DragTracker::new();
    // Seed existing top-level root children so pre-existing windows work even on single-event
    // wireframe drags (e.g. xfwm4 "Hide content of windows when moving").
    if let Ok(c) = conn.query_tree(root)
        && let Ok(tree) = c.reply()
    {
        for child in tree.children {
            if let Ok(gc) = conn.get_geometry(child)
                && let Ok(g) = gc.reply()
            {
                tracker.set_resting(
                    child,
                    [
                        i32::from(g.x),
                        i32::from(g.y),
                        i32::from(g.width),
                        i32::from(g.height),
                    ],
                );
            }
        }
    }

    loop {
        let timeout_ms = tracker.timeout_ms(std::time::Instant::now());
        poll_fds(xfd, None, timeout_ms);
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::ConfigureNotify(c) if c.window != root && !c.override_redirect => {
                    let cur = [
                        i32::from(c.x),
                        i32::from(c.y),
                        i32::from(c.width),
                        i32::from(c.height),
                    ];
                    tracker.on_configure(c.window, cur, std::time::Instant::now());
                }
                Event::DestroyNotify(d) => {
                    tracker.on_destroy(d.window);
                }
                _ => {}
            }
        }
        let now = std::time::Instant::now();
        if !tracker.has_due(now) {
            continue;
        }
        let qp = conn.query_pointer(root).ok().and_then(|c| c.reply().ok());
        let btn_down = qp.as_ref().is_some_and(|q| (q.mask.bits() & 0x100) != 0);
        if btn_down {
            tracker.hold_all(now);
            continue;
        }
        let settled = tracker.take_settled(now);
        if settled.is_empty() {
            continue;
        }
        let cursor = qp.map(|q| (i32::from(q.root_x), i32::from(q.root_y)));
        let desktop = conn
            .get_geometry(root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|g| [0, 0, i32::from(g.width), i32::from(g.height)])
            .unwrap_or(fallback_desktop);
        // Under reparenting X11 WMs (xfwm4, KWin X11, Mutter, Marco, Openbox), `xid` is the
        // WM decoration frame (direct child of root) which lacks `_NET_WM_PID`. Resolve the
        // real client window in its subtree using `_NET_CLIENT_LIST` (+ our live PiP XIDs),
        // falling back to `WM_STATE`/`_NET_WM_PID` only on non-EWMH WMs.
        let clients = net_client_list
            .and_then(|a| {
                conn.get_property(false, root, a, xproto::AtomEnum::WINDOW, 0, 1024)
                    .ok()
            })
            .and_then(|c| c.reply().ok())
            .map(|r| r.value32().map_or_else(Vec::new, Iterator::collect))
            .unwrap_or_default();
        let pip_xids = crate::linux_agent::live_pip_xids();

        for (xid, old_rect, new_rect) in settled {
            let Some(client_xid) = crate::common::resolve_x11_client_window(
                xid,
                &clients,
                &pip_xids,
                |w| {
                    conn.query_tree(w)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .map(|r| r.children)
                        .unwrap_or_default()
                },
                |w| {
                    if let Some(a) = wm_state
                        && conn
                            .get_property(false, w, a, xproto::AtomEnum::ANY, 0, 2)
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .is_some_and(|r| !r.value.is_empty())
                    {
                        return true;
                    }
                    net_wm_pid
                        .and_then(|a| read_u32_prop(&conn, w, a))
                        .is_some_and(|p| p != 0)
                },
            ) else {
                continue;
            };
            let wpid = net_wm_pid
                .and_then(|a| read_u32_prop(&conn, client_xid, a))
                .unwrap_or(0);
            // If the dragged window is one of our own PiP windows, dragging it back across the
            // edge facing its home PC returns the window instead of teleporting it.
            if let Some((lease_id, home_edge)) = crate::linux_agent::pip_return_info(client_xid) {
                if wb_core::map::detect_pip_drag_return(
                    desktop, old_rect, new_rect, cursor, home_edge, false,
                ) {
                    info!(
                        xid = format_args!("0x{client_xid:x}"),
                        lease_id = format_args!("{lease_id:016x}"),
                        edge = ?home_edge,
                        "PiP dragged back across home edge (X11): returning window"
                    );
                    crate::linux_agent::return_lease_by_id(lease_id);
                }
                continue;
            }
            if wpid == 0 || wpid == my_pid {
                continue;
            }
            if let Some(cross) =
                wb_core::map::detect_window_drag_seam(desktop, old_rect, new_rect, cursor, false)
                && let Some(d) = crate::desk::global()
            {
                let df = d.desk_file();
                let nodes = df.map_nodes();
                if let Some(me) = nodes.first()
                    && let Some(target) = wb_core::map::window_peer_at_edge(
                        me,
                        &nodes[1..],
                        wb_core::map::DEFAULT_GAP_TOL,
                        cross.edge,
                        cross.ortho_px,
                    )
                    && let Some(m) = df.member(&target.device_id)
                {
                    let peer_name = m.name.clone();
                    restore_pre_drag_position(&conn, root, xid, client_xid, old_rect, new_rect);
                    tracker.set_resting(xid, old_rect);
                    rt.spawn(async move {
                        let _ = crate::linux_origin::start_teleport_xid(
                            client_xid,
                            wb_core::journal::ParkStrategy::AlphaGhost,
                            Some(peer_name),
                        )
                        .await;
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_selection() {
        use Backend::*;
        assert_eq!(select_backend(Some("x11"), None, Some(":0"), true), X11);
        assert_eq!(
            select_backend(Some("X11"), Some("wayland-0"), None, true),
            X11
        );
        assert_eq!(
            select_backend(Some("wayland"), Some("wayland-0"), Some(":0"), true),
            Portal
        );
        assert_eq!(select_backend(Some("wayland"), None, None, false), Portal);
        assert_eq!(select_backend(None, None, Some(":0"), true), X11);
        assert_eq!(select_backend(None, Some(""), Some(":0"), true), X11);
        assert_eq!(
            select_backend(None, Some("wayland-0"), Some(":0"), true),
            Portal
        );
        assert_eq!(
            select_backend(Some("tty"), Some("wayland-0"), None, false),
            X11
        );
        assert_eq!(select_backend(None, None, None, true), Portal);
        assert_eq!(X11.name(), "x11");
        assert_eq!(Portal.name(), "portal");
    }

    #[test]
    fn key_and_button_mapping() {
        // HID 'a' -> evdev KEY_A (30) -> X keycode 38.
        let ev = wb_core::input_router::hid_to_evdev(0x04).unwrap();
        assert_eq!(evdev_to_keycode(u32::from(ev)), Some(38));
        assert_eq!(evdev_to_keycode(1), Some(9)); // Esc
        assert_eq!(evdev_to_keycode(248), None);
        use wb_core::input_router::button_to_evdev;
        use wb_proto::Button;
        let x = |b| evdev_to_xbutton(u32::from(button_to_evdev(b)));
        assert_eq!(x(Button::Left), Some(1));
        assert_eq!(x(Button::Middle), Some(2));
        assert_eq!(x(Button::Right), Some(3));
        assert_eq!(x(Button::X1), Some(8));
        assert_eq!(x(Button::X2), Some(9));
        assert_eq!(evdev_to_xbutton(0x200), None);
    }

    #[test]
    fn wheel_to_buttons() {
        let mut w = WheelAcc::default();
        // libei convention (already negated from the Windows wire): positive = down.
        assert_eq!(w.feed(0, 120), vec![5]);
        assert_eq!(w.feed(0, -240), vec![4, 4]);
        assert_eq!(w.feed(0, 60), Vec::<u8>::new());
        assert_eq!(w.feed(0, 60), vec![5]);
        assert_eq!(w.feed(120, 0), vec![7]);
        assert_eq!(w.feed(-120, 0), vec![6]);
        w.feed(0, 100);
        w.reset();
        assert_eq!(w.feed(0, 20), Vec::<u8>::new());
    }

    #[test]
    fn hotkey_parsing() {
        assert_eq!(
            parse_keys("Meta+Alt+Shift+Right"),
            Some((MOD4 | MOD1 | SHIFT, 0xff53))
        );
        assert_eq!(parse_keys("Ctrl+Left"), Some((CONTROL, 0xff51)));
        assert_eq!(parse_keys("Meta+Alt"), None);
        assert_eq!(parse_keys("Meta+F1"), Some((MOD4, 0xffbe)));
        assert_eq!(parse_keys("Meta+1"), Some((MOD4, u32::from(b'1'))));
        assert_eq!(parse_keys("Meta+Backspace"), Some((MOD4, 0xff08)));
        assert_eq!(parse_keys("Meta+NoSuchKey"), None);
        // keycodes_for: two keysyms per keycode starting at 8.
        let syms = [0, 0, 0xff51, 0, 0, 0xff53, 0xff53, 0];
        assert_eq!(keycodes_for(8, 2, &syms, 0xff53), vec![10, 11]);
        assert_eq!(keycodes_for(8, 2, &syms, 0xff51), vec![9]);
    }

    #[test]
    fn clamps() {
        assert_eq!(clamp_i16(40000), i16::MAX);
        assert_eq!(clamp_i16(-40000), i16::MIN);
        assert_eq!(clamp_i16(5), 5);
    }

    #[test]
    fn x11_ewmh_helpers() {
        // XFCE top panel (27 px) on a 3440x1440 monitor -> work area 0,27 3440x1413.
        let mon = Rect::new(0, 0, 3440, 1440);
        let work = parse_workarea_for_desktop(&[0, 27, 3440, 1413, 0, 27, 3440, 1413], 1).unwrap();
        assert_eq!(work, Rect::new(0, 27, 3440, 1413));
        assert_eq!(intersect_rect(mon, work), Rect::new(0, 27, 3440, 1413));
        // Non-overlapping workarea falls back to monitor geometry.
        assert_eq!(intersect_rect(mon, Rect::new(5000, 0, 100, 100)), mon);
        assert!(parse_workarea_for_desktop(&[0, 0, 0, 0], 0).is_none());

        // WM_CLASS = "instance\0general\0": general wins.
        assert_eq!(
            parse_wm_class(b"io.windowbridge.pip\0io.windowbridge.pip.lease_0000000000000001\0"),
            "io.windowbridge.pip.lease_0000000000000001"
        );
        assert_eq!(parse_wm_class(b"only_instance\0"), "only_instance");
        assert_eq!(parse_wm_class(b""), "");

        // XID uuid formatting/parsing.
        assert_eq!(parse_x11_uuid(&format_x11_uuid(0x4600003)), Some(0x4600003));
        assert_eq!(parse_x11_uuid("0x0"), None);
    }

    #[test]
    fn outbound_pointer_step_prevents_false_edge_trigger() {
        assert_eq!(
            outbound_pointer_step(true, 0, Some((100, 100)), (3439, 720), false),
            (None, false)
        );
        assert_eq!(
            outbound_pointer_step(false, 200, Some((100, 100)), (3439, 720), false),
            (None, false)
        );
        assert_eq!(
            outbound_pointer_step(false, 400, None, (3439, 720), false),
            (Some((3439, 720)), false)
        );
        assert_eq!(
            outbound_pointer_step(false, 500, Some((3439, 720)), (3439, 720), false),
            (Some((3439, 720)), false)
        );
        assert_eq!(
            outbound_pointer_step(false, 500, Some((3439, 720)), (3439, 720), true),
            (Some((3439, 720)), true)
        );
        assert_eq!(
            outbound_pointer_step(false, 500, Some((3400, 720)), (3439, 720), false),
            (Some((3439, 720)), true)
        );
    }

    #[test]
    fn clipboard_target_chain_orders_utf8_then_text_then_png() {
        assert_eq!(
            clipboard_target_chain(10, 11, 12, 31, 13),
            [10, 11, 12, 31, 13]
        );
    }

    #[test]
    fn drag_tracker_preserves_old_rect_when_another_window_configures_mid_drag() {
        let mut tr = DragTracker::new();
        let t0 = std::time::Instant::now();
        // Initial resting positions of dragged window A (0x10) and unrelated window B (0x20).
        tr.on_configure(0x10, [1000, 200, 800, 600], t0);
        tr.on_configure(0x20, [50, 50, 300, 200], t0);
        assert_eq!(tr.timeout_ms(t0), -1);

        // User starts dragging A toward the right edge.
        let t1 = t0 + Duration::from_millis(10);
        tr.on_configure(0x10, [2000, 200, 800, 600], t1);

        // Unrelated window B resizes/moves mid-drag.
        let t2 = t0 + Duration::from_millis(20);
        tr.on_configure(0x20, [60, 50, 300, 200], t2);

        // User finishes dragging A across the right edge.
        let t3 = t0 + Duration::from_millis(30);
        tr.on_configure(0x10, [2800, 200, 800, 600], t3);

        // Hold while mouse button is down, then release after settle interval.
        let t4 = t0 + Duration::from_millis(100);
        assert!(tr.has_due(t4));
        tr.hold_all(t4);
        assert!(!tr.has_due(t4 + Duration::from_millis(30)));

        let settled = tr.take_settled(t4 + Duration::from_millis(70));
        let drag_a = settled
            .iter()
            .find(|(xid, _, _)| *xid == 0x10)
            .expect("dragged window A must still be present");
        assert_eq!(
            drag_a.1,
            [1000, 200, 800, 600],
            "unrelated ConfigureNotify must not clobber A's pre-drag old_rect"
        );
        assert_eq!(drag_a.2, [2800, 200, 800, 600]);
    }

    #[test]
    fn drag_tracker_handles_seeded_wireframe_drag_destroy_and_eviction() {
        let mut tr = DragTracker::new();
        let t0 = std::time::Instant::now();
        // Pre-seeded existing window dragged in a single ConfigureNotify (wireframe move).
        tr.set_resting(0x10, [1000, 200, 800, 600]);
        tr.on_configure(0x10, [2800, 200, 800, 600], t0);
        // Destroyed window is dropped from pending/resting.
        tr.set_resting(0x20, [100, 100, 400, 300]);
        tr.on_configure(0x20, [2900, 100, 400, 300], t0);
        tr.on_destroy(0x20);
        // Trigger resting eviction (> 512 entries) while 0x10 is pending.
        for i in 0x100u32..0x320u32 {
            tr.on_configure(i, [10, 10, 100, 100], t0);
        }
        let settled = tr.take_settled(t0 + Duration::from_millis(70));
        assert_eq!(settled.len(), 1);
        assert_eq!(
            settled[0],
            (0x10, [1000, 200, 800, 600], [2800, 200, 800, 600])
        );
    }

    #[test]
    fn net_moveresize_xy_flags_uses_northwest_gravity_and_xy_only() {
        let flags = net_moveresize_xy_flags();
        assert_eq!(
            flags & 0xFF,
            1,
            "must use NorthWestGravity for outer-frame x/y"
        );
        assert_eq!(
            (flags >> 8) & 0x0F,
            0x03,
            "must set only X and Y present bits"
        );
        assert_eq!(
            (flags >> 12) & 0x0F,
            2,
            "source indication must be pager/tool (2)"
        );
    }
}
