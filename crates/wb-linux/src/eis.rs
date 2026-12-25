//! Input injection for the software KVM: an XDG RemoteDesktop portal session, then libei as a
//! *sender* over the EIS socket the portal hands out (`reis` crate).
//!
//! Portal calls used (over the agent's existing zbus connection, no extra D-Bus library):
//! `org.freedesktop.portal.RemoteDesktop.CreateSession`, `SelectDevices` (keyboard | pointer,
//! `persist_mode = 2` and the saved `restore_token`), `Start` (KDE asks the user for consent here,
//! only when there is no valid restore token), `ConnectToEIS` (returns the fd). Each of the first
//! three is a portal *request*: the answer arrives as an `org.freedesktop.portal.Request.Response`
//! signal on a predictable object path, so the match rule is registered before the call.
//!
//! libei side: handshake as a sender, bind pointer / pointer-absolute / button / scroll /
//! keyboard on the seat, wait for devices to be resumed, then `start_emulating` /
//! `ei_device.frame` around every event (`last_serial` is the latest server serial,
//! timestamps are `CLOCK_MONOTONIC` microseconds). Every key and button still down is released
//! on [`EisCmd::Leave`], before `stop_emulating`.
//!
//! The libei objects of `reis` are not `Send`, so they live on one dedicated thread with a
//! current-thread runtime; the rest of the agent talks to it through channels.

use crate::types::OutputInfo;
use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use reis::ei;
use reis::event::{Device, DeviceCapability, EiEvent};
use std::collections::{HashMap, HashSet};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
/// Portal device types: keyboard = 1, pointer = 2.
const DEVICE_TYPES: u32 = 1 | 2;
/// `persist_mode`: persist until explicitly revoked.
const PERSIST_UNTIL_REVOKED: u32 = 2;
/// CreateSession / SelectDevices must answer quickly; Start may wait for the user's consent.
const QUICK_TIMEOUT: Duration = Duration::from_secs(15);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(300);

/// What the input devices can do right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EisState {
    /// Keyboard, pointer and buttons are all usable (devices resumed).
    pub ready: bool,
    /// An absolute pointer device is available.
    pub absolute: bool,
    /// Bounding width of the compositor's advertised `libei` regions (0 when unknown).
    pub width: u32,
    /// Bounding height of the compositor's advertised `libei` regions (0 when unknown).
    pub height: u32,
}

/// One input action for the compositor. Coordinates are logical desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EisCmd {
    /// The remote cursor enters at `x`,`y` (start emulating, place the pointer).
    Enter { x: i32, y: i32 },
    /// Move: absolute to `x`,`y` when an absolute pointer exists, else relative `dx`,`dy`.
    Motion { dx: i32, dy: i32, x: i32, y: i32 },
    /// Linux evdev button code (`BTN_LEFT` ...).
    Button { code: u32, pressed: bool },
    /// Discrete scroll in 1/120 notches; **positive `dy` scrolls down** (libei convention).
    Scroll { dx_v120: i32, dy_v120: i32 },
    /// Linux evdev key code.
    Key { code: u32, pressed: bool },
    /// Release everything still down and stop emulating.
    Leave,
}

/// A running input session.
pub struct Eis {
    cmd: mpsc::UnboundedSender<EisCmd>,
    state: watch::Receiver<EisState>,
    session: OwnedObjectPath,
    conn: zbus::Connection,
}

impl Eis {
    /// Queue one command (never blocks; ignored once the session is gone).
    pub fn send(&self, c: EisCmd) {
        let _ = self.cmd.send(c);
    }

    /// Watch the device state (`ready` false once the session closed).
    pub fn state(&self) -> watch::Receiver<EisState> {
        self.state.clone()
    }

    /// Close the portal session (best effort).
    pub async fn close(&self) {
        let _ = self.cmd.send(EisCmd::Leave);
        let _ = self
            .conn
            .call_method(
                Some(PORTAL),
                self.session.as_str(),
                Some("org.freedesktop.portal.Session"),
                "Close",
                &(),
            )
            .await;
    }
}

/// Bounding box of the outputs as `(width, height)` in logical pixels, origin taken as 0,0.
pub fn desktop_size(outputs: &[OutputInfo]) -> (u32, u32) {
    let right = outputs
        .iter()
        .map(|o| o.geometry.x.saturating_add(o.geometry.width))
        .max()
        .unwrap_or(0);
    let bottom = outputs
        .iter()
        .map(|o| o.geometry.y.saturating_add(o.geometry.height))
        .max()
        .unwrap_or(0);
    (right.max(0) as u32, bottom.max(0) as u32)
}

/// Object path of the `Request` that answers a portal call made with `handle_token`.
fn request_path(unique_name: &str, token: &str) -> String {
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

pub fn read_token(path: &Path) -> Option<String> {
    let t = std::fs::read_to_string(path).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

pub fn write_token(path: &Path, token: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(token.as_bytes())
}

type Results = HashMap<String, OwnedVariant>;

fn str_result(r: &Results, key: &str) -> Option<String> {
    String::try_from(r.get(key)?.try_clone().ok()?).ok()
}

fn u32_result(r: &Results, key: &str) -> Option<u32> {
    u32::try_from(r.get(key)?.try_clone().ok()?).ok()
}

/// One portal request: subscribe to its `Response` first, make the call, await the answer.
async fn portal_request<B>(
    conn: &zbus::Connection,
    method: &'static str,
    token: &str,
    body: &B,
    timeout: Duration,
) -> Result<Results>
where
    B: serde::Serialize + zbus::DynamicType,
{
    let me = conn
        .unique_name()
        .ok_or_else(|| anyhow!("no D-Bus unique name"))?;
    let path = request_path(me.as_str(), token);
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Request")
        .member("Response")
        .path(path.as_str())
        .build()?;
    let mut stream =
        zbus::MessageStream::for_match_rule(rule, conn, std::num::NonZeroUsize::new(8)).await?;
    let reply = conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            method,
            body,
        )
        .await
        .with_context(|| format!("portal {method}"))?;
    let _handle: OwnedObjectPath = reply.body().deserialize()?;
    let msg = tokio::time::timeout(timeout, stream.next())
        .await
        .map_err(|_| anyhow!("portal {method}: no answer within {timeout:?}"))?
        .ok_or_else(|| anyhow!("portal {method}: message stream ended"))??;
    let (code, results): (u32, Results) = msg
        .body()
        .deserialize()
        .with_context(|| format!("portal {method}: response"))?;
    match code {
        0 => Ok(results),
        1 => bail!("portal {method}: the request was refused or cancelled"),
        c => bail!("portal {method}: failed (response code {c})"),
    }
}

/// Open a RemoteDesktop session and its EIS socket. `token_file` holds the restore token (read
/// before, written after `Start`) so KDE asks for consent only once.
async fn open_portal(
    conn: &zbus::Connection,
    token_file: &Path,
) -> Result<(std::os::fd::OwnedFd, OwnedObjectPath)> {
    let pid = std::process::id();

    let mut o: HashMap<&str, Variant<'_>> = HashMap::new();
    let t1 = format!("wbkvm_a{pid}");
    let t_session = format!("wbkvm_s{pid}");
    o.insert("handle_token", Variant::from(t1.as_str()));
    o.insert("session_handle_token", Variant::from(t_session.as_str()));
    let r = portal_request(conn, "CreateSession", &t1, &(o,), QUICK_TIMEOUT).await?;
    let session = str_result(&r, "session_handle")
        .ok_or_else(|| anyhow!("CreateSession returned no session_handle"))?;
    let session = OwnedObjectPath::try_from(session).context("session_handle is not a path")?;

    let t2 = format!("wbkvm_b{pid}");
    let saved = read_token(token_file);
    let mut o: HashMap<&str, Variant<'_>> = HashMap::new();
    o.insert("handle_token", Variant::from(t2.as_str()));
    o.insert("types", Variant::from(DEVICE_TYPES));
    o.insert("persist_mode", Variant::from(PERSIST_UNTIL_REVOKED));
    if let Some(t) = saved.as_deref() {
        o.insert("restore_token", Variant::from(t));
    }
    portal_request(
        conn,
        "SelectDevices",
        &t2,
        &(ObjectPath::from(&session), o),
        QUICK_TIMEOUT,
    )
    .await?;

    let t3 = format!("wbkvm_c{pid}");
    let mut o: HashMap<&str, Variant<'_>> = HashMap::new();
    o.insert("handle_token", Variant::from(t3.as_str()));
    let r = portal_request(
        conn,
        "Start",
        &t3,
        &(ObjectPath::from(&session), "", o),
        CONSENT_TIMEOUT,
    )
    .await?;
    if let Some(devices) = u32_result(&r, "devices")
        && devices & DEVICE_TYPES != DEVICE_TYPES
    {
        bail!("the portal granted only device types {devices:#x} (keyboard and pointer needed)");
    }
    if let Some(t) = str_result(&r, "restore_token")
        && let Err(e) = write_token(token_file, &t)
    {
        tracing_free_warn(&format!("could not save the portal restore token: {e}"));
    }

    let opts: HashMap<&str, Variant<'_>> = HashMap::new();
    let reply = conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(REMOTE_DESKTOP),
            "ConnectToEIS",
            &(ObjectPath::from(&session), opts),
        )
        .await
        .context("portal ConnectToEIS")?;
    let fd: zbus::OwnedFd = reply.body().deserialize().context("ConnectToEIS reply")?;
    Ok((std::os::fd::OwnedFd::from(fd), session))
}

/// wb-linux has no logging dependency; the caller logs. Non-fatal notes go to stderr.
fn tracing_free_warn(msg: &str) {
    eprintln!("windowbridge: {msg}");
}

/// Open the portal session and start the libei thread. Blocks (async) until the user answered
/// the consent dialog when there is no valid restore token.
pub async fn start(conn: &zbus::Connection, token_file: PathBuf) -> Result<Eis> {
    let (fd, session) = open_portal(conn, &token_file).await?;
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(true).context("EIS socket")?;
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (st_tx, st_rx) = watch::channel(EisState::default());
    std::thread::Builder::new()
        .name("wb-eis".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    tracing_free_warn(&format!("libei runtime: {e}"));
                    return;
                }
            };
            if let Err(e) = rt.block_on(run(stream, cmd_rx, &st_tx)) {
                tracing_free_warn(&format!("libei session ended: {e:#}"));
            }
            let _ = st_tx.send(EisState::default());
        })
        .context("spawn the libei thread")?;
    Ok(Eis {
        cmd: cmd_tx,
        state: st_rx,
        session,
        conn: conn.clone(),
    })
}

struct Dev {
    dev: Device,
    resumed: bool,
    emulating: bool,
}

struct Sender {
    conn: reis::event::Connection,
    devs: Vec<Dev>,
    seq: u32,
    entered: bool,
    down_keys: HashSet<u32>,
    down_buttons: HashSet<u32>,
}

fn monotonic_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid out pointer; CLOCK_MONOTONIC always exists.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts);
    }
    (ts.tv_sec as u64) * 1_000_000 + (ts.tv_nsec as u64) / 1000
}

impl Sender {
    fn state(&self) -> EisState {
        let has = |c| {
            self.devs
                .iter()
                .any(|d| d.resumed && d.dev.has_capability(c))
        };
        let mut max_w = 0u32;
        let mut max_h = 0u32;
        for d in &self.devs {
            if !d.resumed {
                continue;
            }
            for r in d.dev.regions() {
                max_w = max_w.max(r.x.saturating_add(r.width));
                max_h = max_h.max(r.y.saturating_add(r.height));
            }
        }
        EisState {
            ready: has(DeviceCapability::Keyboard)
                && has(DeviceCapability::Button)
                && (has(DeviceCapability::Pointer) || has(DeviceCapability::PointerAbsolute)),
            absolute: has(DeviceCapability::PointerAbsolute),
            width: max_w,
            height: max_h,
        }
    }

    fn find(&self, cap: DeviceCapability) -> Option<usize> {
        self.devs
            .iter()
            .position(|d| d.resumed && d.dev.has_capability(cap))
    }

    /// The device index for `cap`, started for emulation (`entered` only).
    fn ready_dev(&mut self, cap: DeviceCapability) -> Option<usize> {
        if !self.entered {
            return None;
        }
        let i = self.find(cap)?;
        if !self.devs[i].emulating {
            self.devs[i]
                .dev
                .device()
                .start_emulating(self.conn.serial(), self.seq);
            self.seq = self.seq.wrapping_add(1);
            self.devs[i].emulating = true;
        }
        Some(i)
    }

    fn frame(&self, i: usize) {
        self.devs[i]
            .dev
            .device()
            .frame(self.conn.serial(), monotonic_us());
    }

    fn key(&mut self, code: u32, pressed: bool) {
        if let Some(i) = self.ready_dev(DeviceCapability::Keyboard)
            && let Some(k) = self.devs[i].dev.interface::<ei::Keyboard>()
        {
            k.key(
                code,
                if pressed {
                    ei::keyboard::KeyState::Press
                } else {
                    ei::keyboard::KeyState::Released
                },
            );
            self.frame(i);
            if pressed {
                self.down_keys.insert(code);
            } else {
                self.down_keys.remove(&code);
            }
        }
    }

    fn button(&mut self, code: u32, pressed: bool) {
        if let Some(i) = self.ready_dev(DeviceCapability::Button)
            && let Some(b) = self.devs[i].dev.interface::<ei::Button>()
        {
            b.button(
                code,
                if pressed {
                    ei::button::ButtonState::Press
                } else {
                    ei::button::ButtonState::Released
                },
            );
            self.frame(i);
            if pressed {
                self.down_buttons.insert(code);
            } else {
                self.down_buttons.remove(&code);
            }
        }
    }

    fn move_to(&mut self, dx: i32, dy: i32, x: i32, y: i32) {
        if let Some(i) = self.ready_dev(DeviceCapability::PointerAbsolute)
            && let Some(p) = self.devs[i].dev.interface::<ei::PointerAbsolute>()
        {
            p.motion_absolute(x as f32, y as f32);
            self.frame(i);
        } else if let Some(i) = self.ready_dev(DeviceCapability::Pointer)
            && let Some(p) = self.devs[i].dev.interface::<ei::Pointer>()
        {
            p.motion_relative(dx as f32, dy as f32);
            self.frame(i);
        }
    }

    fn apply(&mut self, cmd: EisCmd) {
        match cmd {
            EisCmd::Enter { x, y } => {
                self.entered = true;
                self.move_to(0, 0, x, y);
            }
            EisCmd::Motion { dx, dy, x, y } => self.move_to(dx, dy, x, y),
            EisCmd::Button { code, pressed } => self.button(code, pressed),
            EisCmd::Scroll { dx_v120, dy_v120 } => {
                if let Some(i) = self.ready_dev(DeviceCapability::Scroll)
                    && let Some(s) = self.devs[i].dev.interface::<ei::Scroll>()
                {
                    s.scroll_discrete(dx_v120, dy_v120);
                    self.frame(i);
                }
            }
            EisCmd::Key { code, pressed } => self.key(code, pressed),
            EisCmd::Leave => self.leave(),
        }
        let _ = self.conn.flush();
    }

    /// Release every key and button still down, then stop emulating.
    fn leave(&mut self) {
        let keys: Vec<u32> = self.down_keys.drain().collect();
        let buttons: Vec<u32> = self.down_buttons.drain().collect();
        for code in keys {
            self.key(code, false);
        }
        for code in buttons {
            self.button(code, false);
        }
        for d in &mut self.devs {
            if d.emulating {
                d.dev.device().stop_emulating(self.conn.serial());
                d.emulating = false;
            }
        }
        self.entered = false;
        self.down_keys.clear();
        self.down_buttons.clear();
    }
}

async fn run(
    stream: UnixStream,
    mut cmds: mpsc::UnboundedReceiver<EisCmd>,
    state_tx: &watch::Sender<EisState>,
) -> Result<()> {
    let ctx = ei::Context::new(stream).context("libei context")?;
    let (conn, mut events) = ctx
        .handshake_tokio("windowbridge", ei::handshake::ContextType::Sender)
        .await
        .context("libei handshake")?;
    let mut s = Sender {
        conn: conn.clone(),
        devs: Vec::new(),
        seq: 1,
        entered: false,
        down_keys: HashSet::new(),
        down_buttons: HashSet::new(),
    };
    loop {
        tokio::select! {
            ev = events.next() => {
                let Some(ev) = ev else { return Ok(()) };
                match ev.context("libei event")? {
                    EiEvent::SeatAdded(a) => {
                        a.seat.bind_capabilities(
                            DeviceCapability::Pointer
                                | DeviceCapability::PointerAbsolute
                                | DeviceCapability::Button
                                | DeviceCapability::Scroll
                                | DeviceCapability::Keyboard,
                        );
                        let _ = conn.flush();
                    }
                    EiEvent::DeviceAdded(d) => {
                        s.devs.push(Dev { dev: d.device, resumed: false, emulating: false });
                    }
                    EiEvent::DeviceRemoved(d) => {
                        s.devs.retain(|x| x.dev != d.device);
                    }
                    EiEvent::DeviceResumed(r) => {
                        if let Some(x) = s.devs.iter_mut().find(|x| x.dev == r.device) {
                            x.resumed = true;
                        }
                    }
                    EiEvent::DevicePaused(p) => {
                        if let Some(x) = s.devs.iter_mut().find(|x| x.dev == p.device) {
                            x.resumed = false;
                            x.emulating = false;
                        }
                    }
                    EiEvent::Disconnected(d) => {
                        bail!("EIS disconnected: {:?} {}", d.reason, d.explanation.unwrap_or_default());
                    }
                    _ => {}
                }
                let st = s.state();
                state_tx.send_if_modified(|cur| {
                    let changed = *cur != st;
                    *cur = st;
                    changed
                });
            }
            c = cmds.recv() => {
                let Some(c) = c else { return Ok(()) };
                s.apply(c);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Rect;

    fn out(x: i32, y: i32, w: i32, h: i32) -> OutputInfo {
        OutputInfo {
            name: "o".into(),
            geometry: Rect::new(x, y, w, h),
            work_area: Rect::new(x, y, w, h),
            scale: 1.0,
        }
    }

    #[test]
    fn desktop_size_is_the_bounding_box() {
        assert_eq!(desktop_size(&[]), (0, 0));
        assert_eq!(desktop_size(&[out(0, 0, 2560, 1440)]), (2560, 1440));
        assert_eq!(
            desktop_size(&[out(0, 0, 2560, 1440), out(2560, 0, 1920, 1080)]),
            (4480, 1440)
        );
        assert_eq!(
            desktop_size(&[out(0, 0, 1920, 1080), out(0, 1080, 1920, 1200)]),
            (1920, 2280)
        );
    }

    #[test]
    fn request_path_follows_the_portal_convention() {
        assert_eq!(
            request_path(":1.234", "wbkvm_a42"),
            "/org/freedesktop/portal/desktop/request/1_234/wbkvm_a42"
        );
    }

    #[test]
    fn token_roundtrip_and_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("wb-eis-test-{}", std::process::id()));
        let f = dir.join("sub").join("kvm-restore-token");
        assert_eq!(read_token(&f), None);
        write_token(&f, "abc-123").unwrap();
        assert_eq!(read_token(&f).as_deref(), Some("abc-123"));
        write_token(&f, "def").unwrap();
        assert_eq!(read_token(&f).as_deref(), Some("def"));
        assert_eq!(
            std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::write(&f, "  \n").unwrap();
        assert_eq!(read_token(&f), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
