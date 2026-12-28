//! Phase 6 (`ADR 0009`): Linux as a window sender (`teleport` + durable journal `recover`).
//!
//! * **X11 sessions (`XFCE`, `KDE X11`, `GNOME Xorg`, `i3`, ...)**:
//!   - Enumerates `_NET_CLIENT_LIST`, skipping our own PID and `io.windowbridge.pip` PiPs.
//!   - Writes a durable [`LeaseEntry::new_linux`] JSON file to `$XDG_STATE_HOME/windowbridge/leases`
//!     **before** mutating any window state.
//!   - Redirects off-screen storage via `XComposite` (`Redirect::AUTOMATIC`) and captures
//!     `CompositeNameWindowPixmap` (`ZPixmap` BGRX -> opaque BGRA), diffed into 64x64 dirty tiles
//!     via [`TileGrid`] and encoded as lossless `Lz4` / `Lz4Xor` tile batches (with [`AckWindow`]
//!     backpressure and `VerifyHashes` support) plus optional [`FfmpegEncoder`] motion video.
//!   - Parks via `_NET_WM_WINDOW_OPACITY` (`AlphaGhost`: `0x0200_0000` + empty `Shape::SK::INPUT`
//!     region so local clicks pass through to windows underneath) or position move (`EdgeSliver` /
//!     `Offscreen`), and restores exact geometry, opacity and input shape on return, disconnect,
//!     shutdown, or crash sweep (`startup_sweep` / `windowbridge recover`).
//! * **Wayland sessions**:
//!   - Probes `org.freedesktop.portal.ScreenCast` (`AvailableSourceTypes`) on the session D-Bus and
//!     reports clear, honest diagnostics about Wayland's mandatory per-window picker and
//!     compositor-specific background input restrictions (`GNOME`: view-only).

use crate::common::{
    MsgReader, check_hello, control_kind, find_testbed, hello, load_identity, load_trust,
    negotiate_video, now_us, parse_testbed_peers, read_testbed_table, write_msg,
};
use crate::kvm_x11::{Backend, WheelAcc, backend, evdev_to_keycode};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{info, warn};
use wb_codec::ffmpeg::FfmpegEncoder;
use wb_codec::video::{DEFAULT_FPS, VideoCodec, VideoParams, default_bitrate, fit_video_size};
use wb_core::ack::{MAX_PART_BYTES, MAX_UNACKED, TILE_OVERHEAD};
use wb_core::input_router::hid_to_evdev;
use wb_core::journal::{Journal, LeaseEntry, LinuxEntry, ParkStrategy};
use wb_core::{AckWindow, Action, CodecMachine, CodecState, CodecTuning, TileGrid, tile_hash};
use wb_net::{Identity, PinSet};
use wb_proto::msg::{Button, InjectOutcome, InputEvent, Mods, SpawnFlags};
use wb_proto::{BPP, Capabilities, Control, Edge, EndReason, Frame, FrameRef, Os, Tile, tile_grid};
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::protocol::Event;
use x11rb::protocol::composite::{self, ConnectionExt as _};
use x11rb::protocol::damage::{self, ConnectionExt as _};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, AtomEnum, ConnectionExt as _, ImageFormat, MapState};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const HEARTBEAT: Duration = Duration::from_millis(500);
const PEER_SILENCE: Duration = Duration::from_millis(1500);
const CAPTURE_TICK: Duration = Duration::from_millis(16); // ~60 Hz
/// ~0.8% opacity: invisible to the eye while keeping X11 compositors scheduling damage updates.
const GHOST_OPACITY: u32 = 0x0200_0000;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn x11_connect() -> Result<(RustConnection, usize)> {
    let disp = std::env::var("DISPLAY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| ":0".into());
    x11rb::connect(Some(&disp)).with_context(|| format!("X11 connect to {disp}"))
}

fn intern(conn: &RustConnection, name: &[u8]) -> Option<u32> {
    conn.intern_atom(false, name)
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
}

/// Every tile whose pixels differ between `a` and `b` (both tight `w` x `h` BGRA; different
/// lengths = every tile), row-major.
pub(crate) fn differing_tiles(a: &[u8], b: &[u8], w: u32, h: u32) -> Vec<(u16, u16)> {
    let (cols, rows) = tile_grid(w, h);
    let all = (0..rows).flat_map(|ty| (0..cols).map(move |tx| (tx as u16, ty as u16)));
    if a.len() != b.len() || a.len() != w as usize * h as usize * BPP {
        return all.collect();
    }
    let stride = w as usize * BPP;
    all.filter(|&(tx, ty)| {
        let r = wb_proto::tile_rect(w, h, u32::from(tx), u32::from(ty));
        let n = r.w as usize * BPP;
        (r.y..r.y + r.h).any(|y| {
            let o = y as usize * stride + r.x as usize * BPP;
            a[o..o + n] != b[o..o + n]
        })
    })
    .collect()
}

/// Convert raw X11 `ZPixmap` 32-bit BGRX/BGRA scanlines (`pad_stride >= width * 4`) into tightly
/// packed opaque `width * height * 4` BGRA (`alpha = 0xFF`), reusing `out`'s allocation.
pub fn normalize_x11_zpixmap_into(raw: &[u8], width: u32, height: u32, out: &mut Vec<u8>) -> bool {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 {
        return false;
    }
    let Some(row_bytes) = w.checked_mul(BPP) else {
        return false;
    };
    let Some(total) = row_bytes.checked_mul(h) else {
        return false;
    };
    if raw.len() < total {
        return false;
    }
    let src_stride = raw.len() / h;
    if src_stride < row_bytes {
        return false;
    }
    out.resize(total, 0);
    for y in 0..h {
        let s = &raw[y * src_stride..y * src_stride + row_bytes];
        let d = &mut out[y * row_bytes..(y + 1) * row_bytes];
        d.copy_from_slice(s);
        for px in d.as_chunks_mut::<4>().0 {
            px[3] = 0xFF;
        }
    }
    true
}

/// Convert raw X11 `ZPixmap` 32-bit BGRX/BGRA scanlines (`pad_stride >= width * 4`) into tightly
/// packed opaque `width * height * 4` BGRA (`alpha = 0xFF`).
#[cfg(test)]
pub fn normalize_x11_zpixmap(raw: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    normalize_x11_zpixmap_into(raw, width, height, &mut out).then_some(out)
}

#[derive(Debug, Clone)]
struct X11Win {
    xid: u32,
    pid: u32,
    title: String,
    class: String,
    exe: String,
    /// Root-space geometry `[x, y, w, h]`.
    geom: [i32; 4],
    opacity: f64,
    y_ratio: f32,
}

fn read_pid(conn: &RustConnection, xid: u32, net_wm_pid: Option<u32>) -> u32 {
    net_wm_pid
        .and_then(|a| {
            conn.get_property(false, xid, a, AtomEnum::CARDINAL, 0, 1)
                .ok()
        })
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().and_then(|mut it| it.next()))
        .unwrap_or(0)
}

fn read_class(conn: &RustConnection, xid: u32) -> String {
    let Ok(c) = conn.get_property(false, xid, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256) else {
        return String::new();
    };
    let Ok(r) = c.reply() else {
        return String::new();
    };
    // WM_CLASS is `instance\0class\0`: pick the class half if present.
    let parts: Vec<&[u8]> = r
        .value
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .collect();
    parts
        .get(1)
        .or_else(|| parts.first())
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default()
}

fn read_title(
    conn: &RustConnection,
    xid: u32,
    net_wm_name: Option<u32>,
    utf8_string: Option<u32>,
) -> String {
    if let (Some(na), Some(u8a)) = (net_wm_name, utf8_string)
        && let Ok(c) = conn.get_property(false, xid, na, u8a, 0, 512)
        && let Ok(r) = c.reply()
        && !r.value.is_empty()
    {
        return String::from_utf8_lossy(&r.value).trim().to_owned();
    }
    if let Ok(c) = conn.get_property(false, xid, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 512)
        && let Ok(r) = c.reply()
        && !r.value.is_empty()
    {
        return String::from_utf8_lossy(&r.value).trim().to_owned();
    }
    String::new()
}

fn root_geometry(conn: &RustConnection, root: u32, xid: u32) -> Option<[i32; 4]> {
    let g = conn.get_geometry(xid).ok()?.reply().ok()?;
    let tr = conn
        .translate_coordinates(xid, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    Some([
        i32::from(tr.dst_x),
        i32::from(tr.dst_y),
        i32::from(g.width).max(1),
        i32::from(g.height).max(1),
    ])
}

fn find_x11_window(
    xid_filter: Option<u32>,
    pid: Option<u32>,
    title: Option<&str>,
) -> Result<X11Win> {
    let (conn, screen_num) = x11_connect()?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let root_h = f32::from(screen.height_in_pixels.max(1));
    let net_wm_name = intern(&conn, b"_NET_WM_NAME");
    let utf8_string = intern(&conn, b"UTF8_STRING");
    let net_wm_pid = intern(&conn, b"_NET_WM_PID");
    let opacity_atom = intern(&conn, b"_NET_WM_WINDOW_OPACITY");

    let wins: Vec<u32> = if let Some(target_xid) = xid_filter {
        vec![target_xid]
    } else {
        let net_client_list = intern(&conn, b"_NET_CLIENT_LIST")
            .ok_or_else(|| anyhow!("X11 window manager does not expose _NET_CLIENT_LIST"))?;
        let rep = conn
            .get_property(false, root, net_client_list, AtomEnum::WINDOW, 0, 1024)?
            .reply()?;
        rep.value32().map(|it| it.collect()).unwrap_or_default()
    };
    let want_title = title.map(|t| t.to_ascii_lowercase());
    let my_pid = std::process::id();

    for xid in wins {
        let Some(attr) = conn
            .get_window_attributes(xid)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            continue;
        };
        if attr.map_state != MapState::VIEWABLE {
            continue;
        }
        let class = read_class(&conn, xid);
        let cls_lc = class.to_ascii_lowercase();
        if cls_lc.contains("io.windowbridge.pip") || cls_lc.contains("windowbridge-ui") {
            continue;
        }
        let wpid = read_pid(&conn, xid, net_wm_pid);
        if wpid == my_pid {
            continue;
        }
        if let Some(p) = pid
            && wpid != p
        {
            continue;
        }
        let wtitle = read_title(&conn, xid, net_wm_name, utf8_string);
        if let Some(ref sub) = want_title
            && !wtitle.to_ascii_lowercase().contains(sub)
        {
            continue;
        }
        let Some(geom) = root_geometry(&conn, root, xid) else {
            continue;
        };
        let opacity = opacity_atom
            .and_then(|a| {
                conn.get_property(false, xid, a, AtomEnum::CARDINAL, 0, 1)
                    .ok()
            })
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut it| it.next()))
            .map_or(1.0, |v| f64::from(v) / f64::from(u32::MAX));
        let exe = if wpid > 0 {
            std::fs::read_to_string(format!("/proc/{wpid}/comm"))
                .map(|s| s.trim().to_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let cy = geom[1] as f32 + geom[3] as f32 * 0.5;
        let y_ratio = (cy / root_h).clamp(0.05, 0.95);
        return Ok(X11Win {
            xid,
            pid: wpid,
            title: wtitle,
            class,
            exe,
            geom,
            opacity,
            y_ratio,
        });
    }
    bail!("no visible X11 window matched xid={xid_filter:?} pid={pid:?}")
}

fn parse_xid(uuid: &str) -> Option<u32> {
    let s = uuid.trim();
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    u32::from_str_radix(hex, 16).ok()
}

// ---------------------------------------------------------------------------------------------
// Parking, Unparking & Durable Crash Recovery
// ---------------------------------------------------------------------------------------------

fn park_x11_window(
    conn: &RustConnection,
    screen_num: usize,
    xid: u32,
    strategy: ParkStrategy,
) -> Result<()> {
    let screen = &conn.setup().roots[screen_num];
    let sw = i32::from(screen.width_in_pixels.max(1));
    // Redirect off-screen storage so XComposite maintains a live backing pixmap even when ghostly
    // or pushed off-screen.
    let _ = conn.composite_redirect_window(xid, composite::Redirect::AUTOMATIC);
    match strategy {
        ParkStrategy::AlphaGhost => {
            if let Some(op_atom) = intern(conn, b"_NET_WM_WINDOW_OPACITY") {
                conn.change_property32(
                    xproto::PropMode::REPLACE,
                    xid,
                    op_atom,
                    AtomEnum::CARDINAL,
                    &[GHOST_OPACITY],
                )?;
            }
            // Empty input shape so local pointer clicks fall straight through to windows below.
            let _ = conn.shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                xproto::ClipOrdering::UNSORTED,
                xid,
                0,
                0,
                &[],
            );
        }
        ParkStrategy::EdgeSliver => {
            let aux = xproto::ConfigureWindowAux::new().x(sw.saturating_sub(2));
            conn.configure_window(xid, &aux)?;
        }
        ParkStrategy::Offscreen => {
            let aux = xproto::ConfigureWindowAux::new().x(sw.saturating_add(64));
            conn.configure_window(xid, &aux)?;
        }
    }
    conn.flush()?;
    Ok(())
}

/// Restore a single `LinuxEntry` if its XID still belongs to the same `(pid, resource_class)`.
/// Returns `Ok(true)` when restored, `Ok(false)` when the original window exited (discarded safely).
pub fn restore_linux_entry_with(
    conn: &RustConnection,
    lin: &LinuxEntry,
    activate: bool,
) -> Result<bool> {
    let Some(xid) = parse_xid(&lin.kwin_uuid) else {
        return Ok(false);
    };
    if conn
        .get_window_attributes(xid)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_none()
    {
        return Ok(false);
    }
    let net_wm_pid = intern(conn, b"_NET_WM_PID");
    let cur_pid = read_pid(conn, xid, net_wm_pid);
    if lin.pid != 0 && cur_pid != lin.pid {
        info!(
            xid,
            expected_pid = lin.pid,
            cur_pid,
            "XID recycled to another PID; skipping restore"
        );
        return Ok(false);
    }
    let cur_cls = read_class(conn, xid);
    if !lin.resource_class.is_empty() && !cur_cls.eq_ignore_ascii_case(&lin.resource_class) {
        info!(xid, "XID class changed; skipping restore");
        return Ok(false);
    }
    // Reset input shape mask back to default (full window).
    let _ = conn.shape_mask(shape::SO::SET, shape::SK::INPUT, xid, 0, 0, x11rb::NONE);
    // Restore original opacity (delete property when originally >= 0.999).
    if let Some(op_atom) = intern(conn, b"_NET_WM_WINDOW_OPACITY") {
        if lin.opacity >= 0.999 {
            let _ = conn.delete_property(xid, op_atom);
        } else {
            let raw = (lin.opacity.clamp(0.05, 1.0) * f64::from(u32::MAX)).round() as u32;
            let _ = conn.change_property32(
                xproto::PropMode::REPLACE,
                xid,
                op_atom,
                AtomEnum::CARDINAL,
                &[raw],
            );
        }
    }
    let [x, y, w, h] = lin.frame_geometry;
    let mut aux = xproto::ConfigureWindowAux::new()
        .x(x)
        .y(y)
        .width(w.max(1) as u32)
        .height(h.max(1) as u32);
    if activate {
        aux = aux.stack_mode(xproto::StackMode::ABOVE);
    }
    let _ = conn.configure_window(xid, &aux);
    if activate {
        let _ = conn.set_input_focus(xproto::InputFocus::POINTER_ROOT, xid, x11rb::CURRENT_TIME);
    }
    let _ = conn.composite_unredirect_window(xid, composite::Redirect::AUTOMATIC);
    conn.flush()?;
    Ok(true)
}

/// Sweep `$XDG_STATE_HOME/windowbridge/leases` for any parked Linux windows left behind by an
/// interrupted run, restoring verified matches and deleting settled journal files.
pub fn sweep_journal(journal: &Journal, filter_lease: Option<&str>) -> Value {
    let listing = match journal.list() {
        Ok(l) => l,
        Err(e) => return json!({"ok": false, "error": format!("list journal: {e}")}),
    };
    let x11 = x11_connect().ok();
    let (mut restored, mut discarded, mut failed) = (0u32, 0u32, 0u32);
    for entry in listing.entries {
        if let Some(want) = filter_lease
            && !entry.lease_id.eq_ignore_ascii_case(want.trim())
        {
            continue;
        }
        let Some(lin) = entry.linux() else {
            continue;
        };
        match x11.as_ref() {
            Some((conn, _)) => match restore_linux_entry_with(conn, lin, false) {
                Ok(true) => {
                    let _ = journal.remove(&entry.lease_id);
                    restored += 1;
                }
                Ok(false) => {
                    let _ = journal.remove(&entry.lease_id);
                    discarded += 1;
                }
                Err(e) => {
                    warn!(lease_id = %entry.lease_id, "restore failed: {e:#}");
                    failed += 1;
                }
            },
            None => {
                // Headless / no X server: if the owning PID is no longer alive, discard stale file.
                let pid_alive =
                    lin.pid != 0 && std::path::Path::new(&format!("/proc/{}", lin.pid)).exists();
                if !pid_alive {
                    let _ = journal.remove(&entry.lease_id);
                    discarded += 1;
                } else {
                    failed += 1;
                }
            }
        }
    }
    json!({
        "ok": failed == 0,
        "restored": restored,
        "discarded": discarded,
        "failed": failed,
        "dir": journal.dir().display().to_string(),
    })
}

pub fn startup_sweep() {
    if let Ok(journal) = Journal::open_default() {
        let v = sweep_journal(&journal, None);
        info!(summary = %v, "Linux sender startup journal sweep done");
    }
}

pub fn recover_cli(lease: Option<String>) -> Result<()> {
    let journal = Journal::open_default().context("open journal")?;
    let v = sweep_journal(&journal, lease.as_deref());
    println!("{v}");
    if v.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        bail!("one or more leases could not be recovered")
    }
}

// ---------------------------------------------------------------------------------------------
// Capture & Synthetic Window Input on X11
// ---------------------------------------------------------------------------------------------

fn capture_x11_bgra_into(conn: &RustConnection, xid: u32, buf: &mut Vec<u8>) -> Result<(u32, u32)> {
    let geom = conn.get_geometry(xid)?.reply()?;
    let (w, h) = (u32::from(geom.width), u32::from(geom.height));
    if w == 0 || h == 0 {
        bail!("window has empty geometry");
    }
    // Prefer XComposite named backing pixmap so occluded/ghosted windows capture cleanly.
    if let Ok(pix) = conn.generate_id()
        && conn.composite_name_window_pixmap(xid, pix).is_ok()
    {
        let img = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                pix,
                0,
                0,
                geom.width,
                geom.height,
                !0,
            )
            .ok()
            .and_then(|c| c.reply().ok());
        let _ = conn.free_pixmap(pix);
        if let Some(rep) = img
            && normalize_x11_zpixmap_into(&rep.data, w, h, buf)
        {
            return Ok((w, h));
        }
    }
    let rep = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            xid,
            0,
            0,
            geom.width,
            geom.height,
            !0,
        )?
        .reply()?;
    if !normalize_x11_zpixmap_into(&rep.data, w, h, buf) {
        bail!("unsupported X11 ZPixmap depth/stride (depth={})", rep.depth);
    }
    Ok((w, h))
}

fn capture_x11_bgra(conn: &RustConnection, xid: u32) -> Result<(u32, u32, Vec<u8>)> {
    let mut buf = Vec::new();
    let (w, h) = capture_x11_bgra_into(conn, xid, &mut buf)?;
    Ok((w, h, buf))
}

/// SysV `MIT-SHM` shared-memory capture buffer for zero-socket-copy `XShmGetImage`.
struct X11ShmBuf<'a> {
    conn: &'a RustConnection,
    seg: u32,
    ptr: *mut u8,
    cap: usize,
}

impl<'a> Drop for X11ShmBuf<'a> {
    fn drop(&mut self) {
        let _ = self.conn.shm_detach(self.seg);
        let _ = self.conn.flush();
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was attached via `libc::shmat`.
            unsafe {
                libc::shmdt(self.ptr.cast());
            }
        }
    }
}

impl<'a> X11ShmBuf<'a> {
    fn new(conn: &'a RustConnection, need_bytes: usize) -> Option<Self> {
        let _ext = conn.extension_information(shm::X11_EXTENSION_NAME).ok()??;
        let cap = need_bytes.next_power_of_two().max(4 * 1024 * 1024);
        // SAFETY: SysV IPC_PRIVATE shared-memory segment; attached to X11 BEFORE `IPC_RMID`.
        unsafe {
            let shmid = libc::shmget(libc::IPC_PRIVATE, cap, libc::IPC_CREAT | 0o600);
            if shmid < 0 {
                return None;
            }
            let ptr = libc::shmat(shmid, std::ptr::null(), 0);
            if ptr == (-1isize) as *mut libc::c_void || ptr.is_null() {
                libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
                return None;
            }
            let Ok(seg) = conn.generate_id() else {
                libc::shmdt(ptr);
                libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
                return None;
            };
            let attached = conn
                .shm_attach(seg, shmid as u32, false)
                .ok()
                .and_then(|c| c.check().ok())
                .is_some();
            // Always mark IPC_RMID AFTER X11 attaches so the kernel reclaims it even on SIGKILL.
            libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
            if !attached {
                libc::shmdt(ptr);
                return None;
            }
            Some(Self {
                conn,
                seg,
                ptr: ptr.cast(),
                cap,
            })
        }
    }

    fn capture_into(
        shm: &mut Option<Self>,
        conn: &'a RustConnection,
        xid: u32,
        buf: &mut Vec<u8>,
    ) -> Result<(u32, u32)> {
        let geom = conn.get_geometry(xid)?.reply()?;
        let (w, h) = (u32::from(geom.width), u32::from(geom.height));
        if w == 0 || h == 0 {
            bail!("window has empty geometry");
        }
        let need = w as usize * h as usize * BPP;
        if shm.as_ref().is_none_or(|s| s.cap < need) {
            *shm = None;
            *shm = Self::new(conn, need);
        }
        if let Some(s) = shm.as_ref() {
            let drawable = if let Ok(pix) = conn.generate_id()
                && conn.composite_name_window_pixmap(xid, pix).is_ok()
            {
                Some(pix)
            } else {
                None
            };
            let target = drawable.unwrap_or(xid);
            let rep = conn
                .shm_get_image(
                    target,
                    0,
                    0,
                    geom.width,
                    geom.height,
                    !0,
                    ImageFormat::Z_PIXMAP.into(),
                    s.seg,
                    0,
                )
                .ok()
                .and_then(|c| c.reply().ok());
            if let Some(pix) = drawable {
                let _ = conn.free_pixmap(pix);
            }
            if rep.is_some() {
                // SAFETY: `shm_get_image` reply guarantees X11 wrote `need` bytes into `[ptr..ptr+need]`.
                let slice = unsafe { std::slice::from_raw_parts(s.ptr, need) };
                if normalize_x11_zpixmap_into(slice, w, h, buf) {
                    return Ok((w, h));
                }
            }
        }
        capture_x11_bgra_into(conn, xid, buf)
    }
}

/// Descend into mapped child subwindows of `top_xid` to find the deepest child at `(x, y)` and
/// return `(leaf_xid, leaf_x, leaf_y)`.
fn resolve_leaf(conn: &RustConnection, top_xid: u32, x: i16, y: i16) -> (u32, i16, i16) {
    let mut cur = top_xid;
    for _ in 0..12 {
        let Some(tr) = conn
            .translate_coordinates(top_xid, cur, x, y)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            break;
        };
        if tr.child == x11rb::NONE {
            return (cur, tr.dst_x, tr.dst_y);
        }
        cur = tr.child;
    }
    if let Some(tr) = conn
        .translate_coordinates(top_xid, cur, x, y)
        .ok()
        .and_then(|c| c.reply().ok())
    {
        (cur, tr.dst_x, tr.dst_y)
    } else {
        (top_xid, x, y)
    }
}

struct X11InputState {
    px: i16,
    py: i16,
    btn_mask: u16,
    mods: Mods,
    wheel: WheelAcc,
}

impl Default for X11InputState {
    fn default() -> Self {
        Self {
            px: 16,
            py: 16,
            btn_mask: 0,
            mods: Mods::empty(),
            wheel: WheelAcc::default(),
        }
    }
}

fn xbutton_of(b: Button) -> (u8, u16) {
    match b {
        Button::Left => (1, u16::from(xproto::KeyButMask::BUTTON1)),
        Button::Middle => (2, u16::from(xproto::KeyButMask::BUTTON2)),
        Button::Right => (3, u16::from(xproto::KeyButMask::BUTTON3)),
        Button::X1 => (8, 0),
        Button::X2 => (9, 0),
    }
}

fn mod_mask(mods: Mods) -> u16 {
    let mut m = 0u16;
    if mods.contains(Mods::SHIFT) {
        m |= u16::from(xproto::KeyButMask::SHIFT);
    }
    if mods.contains(Mods::CTRL) {
        m |= u16::from(xproto::KeyButMask::CONTROL);
    }
    if mods.contains(Mods::ALT) {
        m |= u16::from(xproto::KeyButMask::MOD1);
    }
    if mods.contains(Mods::META) {
        m |= u16::from(xproto::KeyButMask::MOD4);
    }
    m
}

#[allow(clippy::too_many_arguments)]
fn send_button(
    conn: &RustConnection,
    root: u32,
    leaf: u32,
    detail: u8,
    down: bool,
    rx: i16,
    ry: i16,
    lx: i16,
    ly: i16,
    state: u16,
) -> Result<()> {
    let ev = xproto::ButtonPressEvent {
        response_type: if down {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        },
        detail,
        sequence: 0,
        time: x11rb::CURRENT_TIME,
        root,
        event: leaf,
        child: x11rb::NONE,
        root_x: rx,
        root_y: ry,
        event_x: lx,
        event_y: ly,
        state: xproto::KeyButMask::from(state),
        same_screen: true,
    };
    let _mask = if down {
        xproto::EventMask::BUTTON_PRESS
    } else {
        xproto::EventMask::BUTTON_RELEASE
    };
    conn.send_event(false, leaf, xproto::EventMask::NO_EVENT, ev)?;
    Ok(())
}

fn send_key(
    conn: &RustConnection,
    root: u32,
    xid: u32,
    keycode: u8,
    down: bool,
    state: u16,
) -> Result<()> {
    let ev = xproto::KeyPressEvent {
        response_type: if down {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        },
        detail: keycode,
        sequence: 0,
        time: x11rb::CURRENT_TIME,
        root,
        event: xid,
        child: x11rb::NONE,
        root_x: 0,
        root_y: 0,
        event_x: 0,
        event_y: 0,
        state: xproto::KeyButMask::from(state),
        same_screen: true,
    };
    let _mask = if down {
        xproto::EventMask::KEY_PRESS
    } else {
        xproto::EventMask::KEY_RELEASE
    };
    conn.send_event(false, xid, xproto::EventMask::NO_EVENT, ev)?;
    Ok(())
}

fn uses_core_button_mask(conn: &RustConnection, leaf: u32) -> bool {
    conn.get_window_attributes(leaf)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| {
            (r.all_event_masks & xproto::EventMask::BUTTON_PRESS) != xproto::EventMask::NO_EVENT
        })
}

#[allow(clippy::too_many_arguments)]
fn with_ghost_xtest<F: FnOnce() -> Result<()>>(
    conn: &RustConnection,
    root: u32,
    xid: u32,
    rx: i16,
    ry: i16,
    focus_key: bool,
    keep_open: bool,
    f: F,
) -> Result<()> {
    let saved_ptr = conn
        .query_pointer(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| (r.root_x, r.root_y));
    let saved_focus = if focus_key {
        conn.get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| (r.focus, r.revert_to))
    } else {
        None
    };

    let _ = conn.shape_mask(shape::SO::SET, shape::SK::INPUT, xid, 0, 0, x11rb::NONE);
    let _ = conn.configure_window(
        xid,
        &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
    );
    if focus_key {
        let _ = conn.set_input_focus(xproto::InputFocus::PARENT, xid, x11rb::CURRENT_TIME);
    }
    let _ = conn.xtest_fake_input(
        xproto::MOTION_NOTIFY_EVENT,
        0,
        x11rb::CURRENT_TIME,
        root,
        rx,
        ry,
        0,
    );
    let res = f();
    let _ = conn.flush();
    // Synchronize with X server so XInput2 events dispatch while the input shape is open.
    let _ = conn.get_input_focus().ok().and_then(|c| c.reply().ok());

    if !keep_open {
        let _ = conn.shape_rectangles(
            shape::SO::SET,
            shape::SK::INPUT,
            xproto::ClipOrdering::UNSORTED,
            xid,
            0,
            0,
            &[],
        );
        let _ = conn.configure_window(
            xid,
            &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::BELOW),
        );
        if let Some((sx, sy)) = saved_ptr {
            let _ = conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, sx, sy);
        }
        if let Some((sf, rev)) = saved_focus
            && sf != xid
            && sf > 1
        {
            let _ = conn.set_input_focus(rev, sf, x11rb::CURRENT_TIME);
        }
    }
    res
}

/// Lookup `(keycode, needs_shift)` for a Unicode scalar in the X server's current keyboard mapping.
fn keycode_for_char(conn: &RustConnection, ch: char) -> Option<(u8, bool)> {
    let keysym: u32 = match ch {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        '\u{08}' => 0xff08,
        c if (' '..='~').contains(&c) => c as u32,
        c if (c as u32) <= 0xff => c as u32,
        c => 0x0100_0000 | (c as u32),
    };
    let setup = conn.setup();
    let min_kc = setup.min_keycode;
    let max_kc = setup.max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let rep = conn
        .get_keyboard_mapping(min_kc, count)
        .ok()?
        .reply()
        .ok()?;
    let per = usize::from(rep.keysyms_per_keycode.max(1));
    for (idx, chunk) in rep.keysyms.chunks(per).enumerate() {
        let kc = min_kc.checked_add(idx as u8)?;
        if chunk.first().copied() == Some(keysym) {
            return Some((kc, false));
        }
        if chunk.get(1).copied() == Some(keysym) {
            return Some((kc, true));
        }
    }
    None
}

fn inject_x11_event(
    conn: &RustConnection,
    root: u32,
    xid: u32,
    park: ParkStrategy,
    st: &mut X11InputState,
    ev: InputEvent,
) -> InjectOutcome {
    let clamp16 = |v: u32| v.min(u32::from(i16::MAX as u16)) as i16;
    let root_origin = conn
        .translate_coordinates(xid, root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .map_or((0i16, 0i16), |r| (r.dst_x, r.dst_y));

    let res: Result<()> = (|| {
        match ev {
            InputEvent::PointerMove { x, y, .. } => {
                st.px = clamp16(x);
                st.py = clamp16(y);
                let (leaf, lx, ly) = resolve_leaf(conn, xid, st.px, st.py);
                let rx = root_origin.0.saturating_add(st.px);
                let ry = root_origin.1.saturating_add(st.py);
                if !uses_core_button_mask(conn, leaf) && park == ParkStrategy::AlphaGhost {
                    if st.btn_mask != 0 {
                        conn.xtest_fake_input(
                            xproto::MOTION_NOTIFY_EVENT,
                            0,
                            x11rb::CURRENT_TIME,
                            root,
                            rx,
                            ry,
                            0,
                        )?;
                    }
                } else {
                    let motion = xproto::MotionNotifyEvent {
                        response_type: xproto::MOTION_NOTIFY_EVENT,
                        detail: xproto::Motion::NORMAL,
                        sequence: 0,
                        time: x11rb::CURRENT_TIME,
                        root,
                        event: leaf,
                        child: x11rb::NONE,
                        root_x: rx,
                        root_y: ry,
                        event_x: lx,
                        event_y: ly,
                        state: xproto::KeyButMask::from(st.btn_mask | mod_mask(st.mods)),
                        same_screen: true,
                    };
                    conn.send_event(false, leaf, xproto::EventMask::NO_EVENT, motion)?;
                }
            }
            InputEvent::PointerRelative { dx, dy, .. } => {
                st.px = st.px.saturating_add(dx.clamp(-4096, 4096) as i16).max(0);
                st.py = st.py.saturating_add(dy.clamp(-4096, 4096) as i16).max(0);
                let _ = conn.xtest_fake_input(
                    xproto::MOTION_NOTIFY_EVENT,
                    1,
                    x11rb::CURRENT_TIME,
                    root,
                    dx as i16,
                    dy as i16,
                    0,
                );
            }
            InputEvent::PointerButton {
                x,
                y,
                button,
                pressed,
                ..
            } => {
                st.px = clamp16(x);
                st.py = clamp16(y);
                let (detail, bit) = xbutton_of(button);
                let state_before = st.btn_mask | mod_mask(st.mods);
                if pressed {
                    st.btn_mask |= bit;
                } else {
                    st.btn_mask &= !bit;
                }
                let (leaf, lx, ly) = resolve_leaf(conn, xid, st.px, st.py);
                let rx = root_origin.0.saturating_add(st.px);
                let ry = root_origin.1.saturating_add(st.py);
                if !uses_core_button_mask(conn, leaf) && park == ParkStrategy::AlphaGhost {
                    let ev_type = if pressed {
                        xproto::BUTTON_PRESS_EVENT
                    } else {
                        xproto::BUTTON_RELEASE_EVENT
                    };
                    with_ghost_xtest(conn, root, xid, rx, ry, false, st.btn_mask != 0, || {
                        conn.xtest_fake_input(ev_type, detail, x11rb::CURRENT_TIME, root, 0, 0, 0)?;
                        Ok(())
                    })?;
                } else {
                    send_button(
                        conn,
                        root,
                        leaf,
                        detail,
                        pressed,
                        rx,
                        ry,
                        lx,
                        ly,
                        state_before,
                    )?;
                }
            }
            InputEvent::Wheel {
                x,
                y,
                dx_v120,
                dy_v120,
            } => {
                st.px = clamp16(x);
                st.py = clamp16(y);
                let (leaf, lx, ly) = resolve_leaf(conn, xid, st.px, st.py);
                let rx = root_origin.0.saturating_add(st.px);
                let ry = root_origin.1.saturating_add(st.py);
                let state = st.btn_mask | mod_mask(st.mods);
                // InputEvent::Wheel positive dy_v120 = scroll up; WheelAcc positive dy = down.
                let btns = st.wheel.feed(dx_v120, dy_v120.saturating_neg());
                if !uses_core_button_mask(conn, leaf) && park == ParkStrategy::AlphaGhost {
                    if !btns.is_empty() {
                        with_ghost_xtest(conn, root, xid, rx, ry, false, st.btn_mask != 0, || {
                            for b in btns {
                                conn.xtest_fake_input(
                                    xproto::BUTTON_PRESS_EVENT,
                                    b,
                                    x11rb::CURRENT_TIME,
                                    root,
                                    0,
                                    0,
                                    0,
                                )?;
                                conn.xtest_fake_input(
                                    xproto::BUTTON_RELEASE_EVENT,
                                    b,
                                    x11rb::CURRENT_TIME,
                                    root,
                                    0,
                                    0,
                                    0,
                                )?;
                            }
                            Ok(())
                        })?;
                    }
                } else {
                    for b in btns {
                        send_button(conn, root, leaf, b, true, rx, ry, lx, ly, state)?;
                        send_button(conn, root, leaf, b, false, rx, ry, lx, ly, state)?;
                    }
                }
            }
            InputEvent::Key {
                hid_usage,
                pressed,
                mods,
                ..
            } => {
                st.mods = mods;
                if let Some(evdev) = hid_to_evdev(hid_usage)
                    && let Some(kc) = evdev_to_keycode(u32::from(evdev))
                {
                    let (leaf, _, _) = resolve_leaf(conn, xid, st.px, st.py);
                    if !uses_core_button_mask(conn, leaf) && park == ParkStrategy::AlphaGhost {
                        let rx = root_origin.0.saturating_add(st.px);
                        let ry = root_origin.1.saturating_add(st.py);
                        let ev_type = if pressed {
                            xproto::KEY_PRESS_EVENT
                        } else {
                            xproto::KEY_RELEASE_EVENT
                        };
                        with_ghost_xtest(conn, root, xid, rx, ry, true, st.btn_mask != 0, || {
                            conn.xtest_fake_input(ev_type, kc, x11rb::CURRENT_TIME, root, 0, 0, 0)?;
                            Ok(())
                        })?;
                    } else {
                        send_key(conn, root, leaf, kc, pressed, st.btn_mask | mod_mask(mods))?;
                    }
                }
            }
            InputEvent::Text { utf8 } => {
                let (leaf, _, _) = resolve_leaf(conn, xid, st.px, st.py);
                if !uses_core_button_mask(conn, leaf) && park == ParkStrategy::AlphaGhost {
                    let rx = root_origin.0.saturating_add(st.px);
                    let ry = root_origin.1.saturating_add(st.py);
                    let pairs: Vec<(u8, bool)> = utf8
                        .chars()
                        .filter_map(|ch| keycode_for_char(conn, ch))
                        .collect();
                    if !pairs.is_empty() {
                        with_ghost_xtest(conn, root, xid, rx, ry, true, st.btn_mask != 0, || {
                            for (kc, shift) in pairs {
                                if shift {
                                    conn.xtest_fake_input(
                                        xproto::KEY_PRESS_EVENT,
                                        50,
                                        x11rb::CURRENT_TIME,
                                        root,
                                        0,
                                        0,
                                        0,
                                    )?;
                                }
                                conn.xtest_fake_input(
                                    xproto::KEY_PRESS_EVENT,
                                    kc,
                                    x11rb::CURRENT_TIME,
                                    root,
                                    0,
                                    0,
                                    0,
                                )?;
                                conn.xtest_fake_input(
                                    xproto::KEY_RELEASE_EVENT,
                                    kc,
                                    x11rb::CURRENT_TIME,
                                    root,
                                    0,
                                    0,
                                    0,
                                )?;
                                if shift {
                                    conn.xtest_fake_input(
                                        xproto::KEY_RELEASE_EVENT,
                                        50,
                                        x11rb::CURRENT_TIME,
                                        root,
                                        0,
                                        0,
                                        0,
                                    )?;
                                }
                            }
                            Ok(())
                        })?;
                    }
                } else {
                    for ch in utf8.chars() {
                        if let Some((kc, shift)) = keycode_for_char(conn, ch) {
                            let s = st.btn_mask
                                | mod_mask(if shift {
                                    st.mods | Mods::SHIFT
                                } else {
                                    st.mods
                                });
                            send_key(conn, root, leaf, kc, true, s)?;
                            send_key(conn, root, leaf, kc, false, s)?;
                        }
                    }
                }
            }
            InputEvent::PointerLeave => {
                if st.btn_mask != 0 && park == ParkStrategy::AlphaGhost {
                    let _ = conn.shape_rectangles(
                        shape::SO::SET,
                        shape::SK::INPUT,
                        xproto::ClipOrdering::UNSORTED,
                        xid,
                        0,
                        0,
                        &[],
                    );
                    let _ = conn.configure_window(
                        xid,
                        &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::BELOW),
                    );
                }
                st.btn_mask = 0;
            }
        }
        conn.flush()?;
        Ok(())
    })();
    match res {
        Ok(()) => InjectOutcome::Delivered,
        Err(_) => InjectOutcome::NoEffect,
    }
}

// ---------------------------------------------------------------------------------------------
// Wayland ScreenCast Portal Probe (`ADR 0009`)
// ---------------------------------------------------------------------------------------------

#[allow(dead_code)]
async fn wayland_screencast_diagnostic() -> String {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let portal_window = match zbus::Connection::session().await {
        Ok(c) => c
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.freedesktop.portal.ScreenCast", "AvailableSourceTypes"),
            )
            .await
            .ok()
            .and_then(|m| m.body().deserialize::<zbus::OwnedVariant>().ok())
            .and_then(|v| u32::try_from(v).ok())
            .is_some_and(|bits| bits & 2 != 0),
        Err(_) => false,
    };
    let view_note = if desktop.to_ascii_lowercase().contains("gnome") {
        "GNOME Wayland forbids background synthetic window input (view-only)."
    } else {
        "Wayland requires the desktop's interactive ScreenCast window picker per window."
    };
    if portal_window {
        format!(
            "target is a native Wayland surface (ScreenCast window portal detected; {view_note} Run X11 or Xwayland apps for background parking + synthetic input)"
        )
    } else {
        format!(
            "Wayland session has no X11 window match and org.freedesktop.portal.ScreenCast window source is unavailable ({view_note})"
        )
    }
}

// ---------------------------------------------------------------------------------------------
// Outbound Sender Registry & Lease Loop
// ---------------------------------------------------------------------------------------------

pub(crate) struct OutboundLease {
    pub(crate) lease_id: String,
    pub(crate) xid: u32,
    pub(crate) pid: u32,
    pub(crate) title: String,
    pub(crate) process: String,
    pub(crate) peer: String,
    pub(crate) park: ParkStrategy,
    pub(crate) stop_tx: mpsc::UnboundedSender<EndReason>,
}

pub(crate) struct SenderReg {
    pub(crate) allow: Vec<String>,
    pub(crate) verify: bool,
    pub(crate) no_video: bool,
    pub(crate) testbed: Option<std::path::PathBuf>,
    pub(crate) leases: BTreeMap<u64, OutboundLease>,
    pub(crate) in_flight_xids: HashSet<u32>,
    pub(crate) mux_peers: BTreeMap<String, MuxPeerEntry>,
    pub(crate) outbound_dgrams: BTreeMap<u64, mpsc::UnboundedSender<Control>>,
}

/// RAII reservation of an X11 window ID while an outbound teleport is being set up so concurrent
/// drag/CLI triggers for the same window cannot race and snapshot ghosted opacity into a second
/// journal entry.
struct InFlightXidGuard {
    xid: u32,
}

impl Drop for InFlightXidGuard {
    fn drop(&mut self) {
        lock(reg()).in_flight_xids.remove(&self.xid);
    }
}

fn try_reserve_xid(r: &mut SenderReg, xid: u32) -> Result<()> {
    if r.leases.values().any(|l| l.xid == xid) || r.in_flight_xids.contains(&xid) {
        bail!("window 0x{xid:x} is already teleported");
    }
    r.in_flight_xids.insert(xid);
    Ok(())
}

/// Apply the journal deletion rule for a failed post-journal teleport rollback: remove the journal
/// entry ONLY after restore succeeded (`Ok(_)`), leaving it on disk for startup sweep / `recover`
/// if restore failed.
fn settle_rollback_journal(journal: &Journal, lease_hex: &str, restore_res: Result<bool>) {
    match restore_res {
        Ok(_) => {
            let _ = journal.remove(lease_hex);
        }
        Err(e) => {
            warn!(
                lease_id = %lease_hex,
                "rollback restore failed (journal entry kept for recovery): {e:#}"
            );
        }
    }
}

async fn rollback_parked_x11(journal: Journal, lease_hex: String, lin_entry: LinuxEntry) {
    let _ = tokio::task::spawn_blocking(move || {
        let res =
            x11_connect().and_then(|(conn, _)| restore_linux_entry_with(&conn, &lin_entry, false));
        settle_rollback_journal(&journal, &lease_hex, res);
    })
    .await;
}

#[derive(Clone)]
pub(crate) struct MuxPeerEntry {
    pub(crate) device_id: String,
    pub(crate) device_name: String,
    pub(crate) caps: Capabilities,
    pub(crate) conn: quinn::Connection,
}

pub fn register_mux_peer(
    device_id: &str,
    device_name: &str,
    caps: Capabilities,
    conn: quinn::Connection,
) {
    if caps.contains(Capabilities::MUX_LEASES | Capabilities::VIEWER) {
        let id = device_id.to_ascii_lowercase();
        lock(reg()).mux_peers.insert(
            id.clone(),
            MuxPeerEntry {
                device_id: id,
                device_name: device_name.to_owned(),
                caps,
                conn,
            },
        );
    }
}

pub fn route_outbound_datagram(m: Control) {
    if let Control::Input { lease_id, .. } = &m
        && let Some(tx) = lock(reg()).outbound_dgrams.get(lease_id).cloned()
    {
        let _ = tx.send(m);
    }
}

pub(crate) fn find_mux_peer(want_peer: Option<&str>) -> Option<MuxPeerEntry> {
    let mut r = lock(reg());
    r.mux_peers.retain(|_, p| p.conn.close_reason().is_none());
    r.mux_peers
        .iter()
        .find(|(id, p)| {
            want_peer
                .is_none_or(|w| p.device_name.eq_ignore_ascii_case(w) || id.eq_ignore_ascii_case(w))
        })
        .map(|(_, p)| p.clone())
}

static SENDER: OnceLock<Mutex<SenderReg>> = OnceLock::new();

pub fn configure(
    allow: Vec<String>,
    verify: bool,
    no_video: bool,
    testbed: Option<std::path::PathBuf>,
) {
    let norm: Vec<String> = allow
        .into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let _ = SENDER.set(Mutex::new(SenderReg {
        allow: norm,
        verify,
        no_video,
        testbed,
        leases: BTreeMap::new(),
        in_flight_xids: HashSet::new(),
        mux_peers: BTreeMap::new(),
        outbound_dgrams: BTreeMap::new(),
    }));
}

pub(crate) fn reg() -> &'static Mutex<SenderReg> {
    SENDER.get_or_init(|| {
        Mutex::new(SenderReg {
            allow: Vec::new(),
            verify: false,
            no_video: false,
            testbed: None,
            leases: BTreeMap::new(),
            in_flight_xids: HashSet::new(),
            mux_peers: BTreeMap::new(),
            outbound_dgrams: BTreeMap::new(),
        })
    })
}

pub fn outbound_status_json() -> Vec<Value> {
    lock(reg())
        .leases
        .values()
        .map(|l| {
            json!({
                "lease_id": l.lease_id,
                "xid": format!("0x{:x}", l.xid),
                "pid": l.pid,
                "title": l.title,
                "process": l.process,
                "peer": l.peer,
                "park": format!("{:?}", l.park),
            })
        })
        .collect()
}

pub fn has_active_outbound_leases() -> bool {
    !lock(reg()).leases.is_empty()
}

fn return_outbound_in(
    r: &SenderReg,
    lease: Option<&str>,
    all: bool,
    reason: EndReason,
) -> Vec<String> {
    let mut out = Vec::new();
    for l in r.leases.values() {
        if !all && lease.is_some_and(|w| !l.lease_id.eq_ignore_ascii_case(w.trim())) {
            continue;
        }
        if l.stop_tx.send(reason).is_ok() {
            out.push(l.lease_id.clone());
        }
    }
    out
}

pub fn return_outbound(lease: Option<&str>, all: bool, reason: EndReason) -> Vec<String> {
    return_outbound_in(&lock(reg()), lease, all, reason)
}

pub(crate) fn resolve_target_peer(
    want_peer: Option<&str>,
    testbed: Option<&std::path::Path>,
) -> Result<(Arc<Identity>, PinSet, String, SocketAddr, Edge)> {
    if let Some(d) = crate::desk::global() {
        let id = Arc::new(load_identity(None)?);
        let pins = d.pins();
        let df = d.desk_file();
        let member = df
            .members
            .iter()
            .filter(|m| !m.last_addr.is_empty())
            .find(|m| {
                want_peer.is_none_or(|w| {
                    m.name.eq_ignore_ascii_case(w) || m.device_id.eq_ignore_ascii_case(w)
                })
            })
            .ok_or_else(|| match want_peer {
                Some(p) => anyhow!("paired computer {p:?} has no known network address"),
                None => anyhow!("no paired computer with a known address in desk.toml"),
            })?;
        let addr: SocketAddr = tokio::task::block_in_place(|| {
            use std::net::ToSocketAddrs as _;
            member
                .last_addr
                .to_socket_addrs()
                .ok()
                .and_then(|mut it| it.next())
        })
        .ok_or_else(|| anyhow!("cannot resolve peer address {:?}", member.last_addr))?;
        let edge = {
            let nodes = df.map_nodes();
            nodes
                .first()
                .and_then(|me| {
                    let target = nodes[1..]
                        .iter()
                        .find(|n| n.device_id.eq_ignore_ascii_case(&member.device_id))?;
                    wb_core::map::viewer_home_edge(me, target, wb_core::map::DEFAULT_GAP_TOL)
                })
                .unwrap_or(match member.side {
                    crate::desk::file::Side::Right => Edge::Left,
                    _ => Edge::Right,
                })
        };
        return Ok((id, pins, member.name.clone(), addr, edge));
    }
    let tb_path = find_testbed(testbed)?;
    let (id, pins) = load_trust(Some(&tb_path))?;
    let table = read_testbed_table(&tb_path)?;
    let me = crate::common::device_name();
    let peers = parse_testbed_peers(&table, &me);
    let (name, addr_str) = peers
        .into_iter()
        .find(|(n, _)| want_peer.is_none_or(|w| n.eq_ignore_ascii_case(w)))
        .ok_or_else(|| anyhow!("no matching peer in testbed.toml"))?;
    let addr: SocketAddr = addr_str
        .parse()
        .with_context(|| format!("parse peer address {addr_str:?}"))?;
    Ok((Arc::new(id), pins, name, addr, Edge::Left))
}

/// Start an outbound teleport from Linux (`Request::Teleport`).
pub async fn start_teleport(
    title: Option<String>,
    pid: Option<u32>,
    park: ParkStrategy,
    peer: Option<String>,
) -> Value {
    match start_teleport_inner(None, title, pid, park, peer).await {
        Ok(v) => v,
        Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
    }
}

/// Start an outbound teleport for a specific X11 client window ID (used by the X11 drag watcher so
/// multi-window applications always teleport the exact window that was dragged).
pub async fn start_teleport_xid(xid: u32, park: ParkStrategy, peer: Option<String>) -> Value {
    match start_teleport_inner(Some(xid), None, None, park, peer).await {
        Ok(v) => v,
        Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
    }
}

async fn start_teleport_inner(
    xid_filter: Option<u32>,
    title: Option<String>,
    pid: Option<u32>,
    park: ParkStrategy,
    peer: Option<String>,
) -> Result<Value> {
    if xid_filter.is_none() && title.is_none() && pid.is_none() {
        bail!("--title or --pid is required");
    }
    let (allow, verify, no_video, testbed) = {
        let r = lock(reg());
        (r.allow.clone(), r.verify, r.no_video, r.testbed.clone())
    };
    let win = match tokio::task::spawn_blocking({
        let t = title.clone();
        move || find_x11_window(xid_filter, pid, t.as_deref())
    })
    .await
    .context("join X11 window search")?
    {
        Ok(w) => w,
        Err(e) => {
            if xid_filter.is_none() && backend() == Backend::Portal {
                return crate::wayland_origin::start_wayland_teleport(title, park, peer).await;
            }
            return Err(e);
        }
    };
    if !allow.is_empty() && !allow.iter().any(|a| a.eq_ignore_ascii_case(&win.exe)) {
        bail!(
            "refusing to teleport {:?}: not in --teleport-allow {:?}",
            win.exe,
            allow
        );
    }
    try_reserve_xid(&mut lock(reg()), win.xid)?;
    let _xid_guard = InFlightXidGuard { xid: win.xid };

    let (id, pins, peer_name, peer_addr, edge) =
        resolve_target_peer(peer.as_deref(), testbed.as_deref())?;

    // Verify first capture frame BEFORE touching or parking the window (`01 §4`).
    let first_frame = tokio::task::spawn_blocking({
        let xid = win.xid;
        move || -> Result<(u32, u32, Vec<u8>)> {
            let (conn, _) = x11_connect()?;
            let _ = conn.composite_redirect_window(xid, composite::Redirect::AUTOMATIC);
            conn.flush()?;
            capture_x11_bgra(&conn, xid)
        }
    })
    .await
    .context("join initial X11 capture")??;

    // Dial the peer and complete Hello before parking locally — or reuse an existing MUX_LEASES
    // connection with 0 ms dial overhead.
    let mut enc_caps = Capabilities::empty();
    let mut hevc_label = None;
    let mut h264_label = None;
    let mut hevc_444_label = None;
    if !no_video {
        if let Ok(lbl) = FfmpegEncoder::probe(VideoCodec::Hevc) {
            enc_caps |= Capabilities::VIDEO_HEVC;
            hevc_label = Some(lbl);
            if crate::common::allow_chroma_444()
                && let Ok(lbl444) = FfmpegEncoder::probe_hevc_444()
            {
                enc_caps |= Capabilities::VIDEO_HEVC_444;
                hevc_444_label = Some(lbl444);
            }
        }
        if let Ok(lbl) = FfmpegEncoder::probe(VideoCodec::H264) {
            enc_caps |= Capabilities::VIDEO_H264;
            h264_label = Some(lbl);
        }
    }
    let mux_hit = find_mux_peer(peer.as_deref());
    let (
        peer_dev_id,
        peer_dev_name,
        peer_caps,
        conn,
        control_send,
        control_recv,
        close_on_end,
        pre_frames_send,
    ) = if let Some(mp) = mux_hit {
        (
            mp.device_id,
            mp.device_name,
            mp.caps,
            mp.conn,
            None,
            None,
            false,
            None,
        )
    } else {
        let mut sess = tokio::time::timeout(
            Duration::from_secs(3),
            wb_net::connect(peer_addr, &id, pins),
        )
        .await
        .with_context(|| format!("connect {peer_addr}: timed out"))?
        .with_context(|| format!("connect {peer_addr}"))?;
        write_msg(
            &mut sess.control_send,
            &hello(&id, Capabilities::ORIGIN | enc_caps),
        )
        .await?;
        let mut ctl_reader = MsgReader::<Control>::new(&mut sess.control_recv);
        let peer_hello = loop {
            match tokio::time::timeout(Duration::from_secs(5), ctl_reader.next())
                .await
                .context("timed out waiting for peer Hello")??
            {
                Some(Control::Hello(h)) => {
                    check_hello(&h)?;
                    break h;
                }
                Some(Control::KvmReady { .. } | Control::VideoCap { .. }) => continue,
                Some(other) => bail!("expected Hello, got {}", control_kind(&other)),
                None => bail!("peer closed stream before Hello"),
            }
        };
        if !peer_hello.capabilities.contains(Capabilities::VIEWER) {
            bail!(
                "peer {:?} does not accept windows (no VIEWER capability)",
                peer_hello.device_name
            );
        }
        (
            peer_hello.device_id,
            peer_hello.device_name,
            peer_hello.capabilities,
            sess.conn,
            Some(sess.control_send),
            Some(sess.control_recv),
            true,
            None::<quinn::SendStream>,
        )
    };

    // Write durable journal entry BEFORE parking (`03 §1`).
    let journal = Journal::open_default().context("open journal")?;
    let lin_entry = LinuxEntry {
        kwin_uuid: format!("0x{:x}", win.xid),
        pid: win.pid,
        resource_class: win.class.clone(),
        caption: win.title.clone(),
        frame_geometry: win.geom,
        opacity: win.opacity,
        keep_above: false,
        keep_below: false,
        skip_taskbar: false,
        skip_switcher: false,
        skip_pager: false,
        minimized: false,
    };
    let entry = LeaseEntry::new_linux(&peer_dev_id, &peer_dev_name, park, lin_entry.clone());
    let lease_hex = entry.lease_id.clone();
    let wire = u64::from_str_radix(&lease_hex, 16).context("parse lease_id")?;
    journal.write(&entry).context("write journal entry")?;

    if let Err(e) = tokio::task::spawn_blocking({
        let xid = win.xid;
        move || -> Result<()> {
            let (conn, screen_num) = x11_connect()?;
            park_x11_window(&conn, screen_num, xid, park)
        }
    })
    .await
    .context("join X11 park")
    .and_then(|r| r)
    {
        if close_on_end {
            conn.close(0u32.into(), b"X11 park failed");
        }
        rollback_parked_x11(journal, lease_hex, lin_entry).await;
        return Err(e);
    }

    let spawn = Control::WindowSpawn {
        lease_id: wire,
        origin_name: crate::common::device_name(),
        origin_os: Os::Linux,
        process_name: if win.exe.is_empty() {
            "x11-app".into()
        } else {
            win.exe.clone()
        },
        title: win.title.clone(),
        width: first_frame.0,
        height: first_frame.1,
        y_ratio: win.y_ratio,
        edge,
        flags: SpawnFlags::empty(),
    };
    let opened = match (control_send, control_recv) {
        (Some(cs), Some(cr)) => match pre_frames_send {
            Some(f) => Ok((cs, cr, f)),
            None => conn
                .open_uni()
                .await
                .context("open frame stream")
                .map(|fs| (cs, cr, fs)),
        },
        _ => wb_net::open_mux_lease(&conn, wire)
            .await
            .context("open mux lease"),
    };
    let (mut control_send, control_recv, mut frames_send) = match opened {
        Ok(streams) => streams,
        Err(e) => {
            if close_on_end {
                conn.close(0u32.into(), b"open lease stream failed");
            }
            rollback_parked_x11(journal, lease_hex, lin_entry).await;
            return Err(e);
        }
    };
    if let Err(e) = write_msg(&mut control_send, &spawn).await {
        let _ = control_send.finish();
        let _ = frames_send.finish();
        if close_on_end {
            conn.close(0u32.into(), b"send WindowSpawn failed");
        }
        rollback_parked_x11(journal, lease_hex, lin_entry).await;
        return Err(e);
    }

    let (stop_tx, stop_rx) = mpsc::unbounded_channel();
    let proc_name = if win.exe.is_empty() {
        "x11-app".to_string()
    } else {
        win.exe.clone()
    };
    lock(reg()).leases.insert(
        wire,
        OutboundLease {
            lease_id: lease_hex.clone(),
            xid: win.xid,
            pid: win.pid,
            title: win.title.clone(),
            process: proc_name,
            peer: peer_dev_name.clone(),
            park,
            stop_tx,
        },
    );

    let negotiated_video = if no_video {
        None
    } else {
        negotiate_video(enc_caps, peer_caps, VideoCodec::Hevc)
    };
    let chroma_444 = negotiated_video == Some(VideoCodec::Hevc)
        && enc_caps.contains(Capabilities::VIDEO_HEVC_444)
        && peer_caps.contains(Capabilities::VIDEO_HEVC_444);
    let video_label: Option<&'static str> = match negotiated_video {
        Some(VideoCodec::Hevc) => {
            if chroma_444 {
                hevc_444_label.or(hevc_label)
            } else {
                hevc_label
            }
        }
        Some(VideoCodec::H264) => h264_label,
        None => None,
    };
    let lease_hex_bg = lease_hex.clone();
    tokio::spawn(async move {
        run_x11_lease(
            wire,
            lease_hex_bg,
            win.xid,
            park,
            lin_entry,
            journal,
            first_frame,
            conn,
            control_send,
            control_recv,
            close_on_end,
            frames_send,
            stop_rx,
            negotiated_video,
            chroma_444,
            verify,
        )
        .await;
    });

    info!(
        lease_id = %lease_hex,
        xid = format_args!("0x{:x}", win.xid),
        pid = win.pid,
        peer = %peer_name,
        park = ?park,
        video = video_label.unwrap_or("off"),
        "Linux X11 window teleported"
    );
    Ok(json!({
        "ok": true,
        "lease_id": lease_hex,
        "xid": format!("0x{:x}", win.xid),
        "pid": win.pid,
        "peer": peer_dev_name,
        "park": format!("{park:?}"),
        "video": video_label,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn run_x11_lease(
    wire: u64,
    lease_hex: String,
    xid: u32,
    park: ParkStrategy,
    lin_entry: LinuxEntry,
    journal: Journal,
    initial: (u32, u32, Vec<u8>),
    conn: quinn::Connection,
    mut control_send: quinn::SendStream,
    mut control_recv: quinn::RecvStream,
    close_on_end: bool,
    mut frames_send: quinn::SendStream,
    mut stop_rx: mpsc::UnboundedReceiver<EndReason>,
    video_codec: Option<VideoCodec>,
    chroma_444: bool,
    verify: bool,
) {
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<(u32, InputEvent)>();
    let (rsz_tx, mut rsz_rx) = mpsc::unbounded_channel::<(u32, u32)>();
    let (fb_tx, mut fb_rx) = mpsc::unbounded_channel::<Control>();
    let (cap_tx, mut cap_rx) = mpsc::channel::<(u32, u32, Vec<u8>, u64)>(2);
    let (recycle_tx, recycle_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let _ = recycle_tx.send(Vec::new());
    let stop_cap = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_cap_th = stop_cap.clone();

    // Dedicated X11 worker thread for XDamage-driven capture + synthetic input.
    let cap_thread = std::thread::Builder::new()
        .name(format!("wb-x11-lease-{lease_hex}"))
        .spawn(move || {
            let Ok((conn, screen_num)) = x11_connect() else {
                return;
            };
            let root = conn.setup().roots[screen_num].root;
            let mut input_st = X11InputState::default();
            let mut shm_buf: Option<X11ShmBuf<'_>> = None;
            let dmg_opt = if conn
                .damage_query_version(1, 1)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some()
                && let Ok(dmg) = conn.generate_id()
                && conn
                    .damage_create(dmg, xid, damage::ReportLevel::NON_EMPTY)
                    .is_ok()
            {
                if let Some(attr) = conn
                    .get_window_attributes(xid)
                    .ok()
                    .and_then(|c| c.reply().ok())
                {
                    let mask = attr.your_event_mask | xproto::EventMask::STRUCTURE_NOTIFY;
                    let _ = conn.change_window_attributes(
                        xid,
                        &xproto::ChangeWindowAttributesAux::new().event_mask(mask),
                    );
                }
                let _ = conn.flush();
                Some(dmg)
            } else {
                None
            };
            let _ = cap_tx.blocking_send((initial.0, initial.1, initial.2, now_us()));
            let mut next_cap = Instant::now() + CAPTURE_TICK;
            let mut last_fallback = Instant::now();
            let mut dirty_x11 = false;
            while !stop_cap_th.load(std::sync::atomic::Ordering::Relaxed) {
                while let Ok((seq, ev)) = in_rx.try_recv() {
                    let out = inject_x11_event(&conn, root, xid, park, &mut input_st, ev);
                    let _ = fb_tx.send(Control::InputFeedback {
                        lease_id: wire,
                        seq,
                        outcome: out,
                    });
                }
                while let Ok((rw, rh)) = rsz_rx.try_recv() {
                    let aux = xproto::ConfigureWindowAux::new()
                        .width(rw.clamp(160, 4096))
                        .height(rh.clamp(120, 4096));
                    let _ = conn.configure_window(xid, &aux);
                    let _ = conn.flush();
                    dirty_x11 = true;
                }
                while let Ok(Some(ev)) = conn.poll_for_event() {
                    match ev {
                        Event::DamageNotify(_) => {
                            if let Some(dmg) = dmg_opt {
                                let _ = conn.damage_subtract(dmg, x11rb::NONE, x11rb::NONE);
                            }
                            dirty_x11 = true;
                        }
                        Event::ConfigureNotify(_) | Event::Expose(_) | Event::MapNotify(_) => {
                            dirty_x11 = true;
                        }
                        _ => {}
                    }
                }
                let now = Instant::now();
                let need_cap = dmg_opt.is_none()
                    || dirty_x11
                    || now.duration_since(last_fallback) >= Duration::from_millis(250);
                if need_cap && now >= next_cap {
                    next_cap = now + CAPTURE_TICK;
                    last_fallback = now;
                    dirty_x11 = false;
                    let mut buf = recycle_rx.try_recv().unwrap_or_default();
                    match X11ShmBuf::capture_into(&mut shm_buf, &conn, xid, &mut buf) {
                        Ok((w, h)) => {
                            if cap_tx.try_send((w, h, buf, now_us())).is_err() {
                                // Channel full; keep buffer for next attempt.
                            }
                        }
                        Err(_) => {
                            // Window closed or unmapped.
                            break;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            if let Some(dmg) = dmg_opt {
                let _ = conn.damage_destroy(dmg);
                let _ = conn.flush();
            }
        })
        .ok();

    let (dgram_tx, mut dgram_rx) = mpsc::unbounded_channel::<Control>();
    if !close_on_end {
        lock(reg()).outbound_dgrams.insert(wire, dgram_tx);
    }
    let mut reader = MsgReader::<Control>::new(&mut control_recv);
    let mut dgrams_ok = true;
    let mut hb = tokio::time::interval(HEARTBEAT);
    hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut hb_seq = 0u32;
    let mut last_rx = Instant::now();
    let mut acks = AckWindow::new(MAX_UNACKED);
    let mut mirror: Vec<u8> = Vec::new();
    let mut latest_data: Vec<u8> = Vec::new();
    let mut mirror_dim = (0u32, 0u32);
    let mut grid: Option<TileGrid> = None;
    let mut machine = CodecMachine::new(CodecTuning {
        motion_lossy: video_codec.is_some(),
        ..CodecTuning::default()
    });
    let mut frame_seq = 0u64;
    let mut enc: Option<FfmpegEncoder> = None;
    let mut scaled_buf: Vec<u8> = Vec::new();
    let mut view_size = (0u32, 0u32);
    let mut peer_vcap = (4096u32, 2304u32, DEFAULT_FPS);
    let mut force_idr = true;

    let (activate_on_restore, notify_peer) = loop {
        let machine_deadline = machine.next_deadline();
        tokio::select! {
            msg = reader.next() => {
                match msg {
                    Ok(Some(m)) => {
                        last_rx = Instant::now();
                        match m {
                            Control::Heartbeat { seq, sent_us } => {
                                let _ = write_msg(&mut control_send, &Control::HeartbeatAck {
                                    seq, echo_sent_us: sent_us, recv_us: now_us(),
                                }).await;
                            }
                            Control::HeartbeatAck { .. } => {}
                            Control::FrameAck { frame_seq: ack_seq, .. } => {
                                acks.on_ack(ack_seq);
                            }
                            Control::Input { seq, ev, .. } => {
                                let _ = in_tx.send((seq, ev));
                            }
                            Control::ResizeRequest { width, height, .. } => {
                                let _ = rsz_tx.send((width, height));
                            }
                            Control::VideoCap { max_width, max_height, max_fps } => {
                                if max_width > 0 && max_height > 0 {
                                    peer_vcap = (max_width, max_height, u32::from(max_fps.max(1)));
                                }
                            }
                            Control::ViewSize { width, height, .. } => {
                                view_size = (width.min(16_384), height.min(16_384));
                            }
                            Control::KeyframeRequest { .. } => {
                                force_idr = true;
                            }
                            Control::LeaseEnd { reason, .. } => {
                                break (reason == EndReason::UserReturn, None);
                            }
                            Control::Panic => {
                                break (true, Some(EndReason::UserReturn));
                            }
                            _ => {}
                        }
                    }
                    _ => break (false, None),
                }
            }
            d = dgram_rx.recv(), if !close_on_end => {
                if let Some(Control::Input { seq, ev, .. }) = d {
                    last_rx = Instant::now();
                    let _ = in_tx.send((seq, ev));
                }
            }
            d = conn.read_datagram(), if dgrams_ok && close_on_end => {
                match d {
                    Ok(b) => {
                        last_rx = Instant::now();
                        if let Some(Control::Input { seq, ev, .. }) = crate::common::decode_control_datagram(&b) {
                            let _ = in_tx.send((seq, ev));
                        }
                    }
                    Err(_) => dgrams_ok = false,
                }
            }
            Some(fb) = fb_rx.recv() => {
                let _ = write_msg(&mut control_send, &fb).await;
            }
            _ = async {
                if let Some(dl) = machine_deadline {
                    tokio::time::sleep_until(dl.into()).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Some(Action::Settle { .. }) = machine.on_timer(Instant::now()) {
                    machine.set_motion_lossy(video_codec.is_some());
                    let (w, h) = mirror_dim;
                    if w > 0 && h > 0 && latest_data.len() == mirror.len() {
                        let diff = differing_tiles(&latest_data, &mirror, w, h);
                        if !diff.is_empty()
                            && let Some(fref) = FrameRef::new(w, h, &latest_data)
                        {
                            let prev_ref = FrameRef::new(w, h, &mirror);
                            let mut tiles = Vec::with_capacity(diff.len());
                            for &(tx, ty) in &diff {
                                let t = match prev_ref {
                                    Some(pr) => wb_codec::encode_tile_delta(&fref, &pr, tx, ty),
                                    None => wb_codec::encode_tile(&fref, tx, ty),
                                };
                                tiles.push(t);
                            }
                            mirror.copy_from_slice(&latest_data);
                            frame_seq += 1;
                            acks.on_sent(frame_seq, 1);
                            let _ = write_msg(&mut frames_send, &Frame::TileBatch {
                                frame_seq,
                                capture_us: now_us(),
                                width: w,
                                height: h,
                                tiles,
                                settle: true,
                            }).await;
                        }
                    }
                }
            }
            cap = cap_rx.recv(), if acks.in_flight() < MAX_UNACKED => {
                let Some((w, h, mut data, cap_us)) = cap else {
                    break (false, Some(EndReason::AppExited));
                };
                let Some(fref) = FrameRef::new(w, h, &data) else {
                    let _ = recycle_tx.send(data);
                    continue;
                };
                let resized = mirror_dim != (w, h);
                if resized {
                    if mirror_dim != (0, 0) {
                        let _ = write_msg(&mut frames_send, &Frame::Resize { width: w, height: h }).await;
                    }
                    mirror_dim = (w, h);
                    mirror.resize(data.len(), 0);
                    mirror.fill(0);
                    latest_data.resize(data.len(), 0);
                    grid = Some(TileGrid::new(w, h));
                    enc = None;
                    force_idr = true;
                }
                let dirty = grid.as_mut().expect("set above").diff(&fref, None);
                if dirty.is_empty() && !resized {
                    let _ = recycle_tx.send(data);
                    continue;
                }
                latest_data.copy_from_slice(&data);
                let before_state = machine.state();
                let action = machine.on_frame(Instant::now(), &dirty);
                if before_state != CodecState::Motion && machine.state() == CodecState::Motion {
                    force_idr = true;
                }
                let (cols, rows) = tile_grid(w, h);
                // Hardware video when CodecMachine is in Motion and sizes match.
                if machine.state() == CodecState::Motion
                    && let Some(codec) = video_codec
                    && !resized
                {
                    let lim_w = if view_size.0 > 0 {
                        view_size.0.min(peer_vcap.0)
                    } else {
                        peer_vcap.0
                    };
                    let lim_h = if view_size.1 > 0 {
                        view_size.1.min(peer_vcap.1)
                    } else {
                        peer_vcap.1
                    };
                    let target = fit_video_size(w, h, lim_w, lim_h);
                    if target.0 >= 64 && target.1 >= 64 {
                        if enc
                            .as_ref()
                            .is_none_or(|e| (e.params().width, e.params().height) != target)
                        {
                            force_idr = true;
                            let params = VideoParams {
                                codec,
                                width: target.0,
                                height: target.1,
                                fps: peer_vcap.2,
                                bitrate_bps: default_bitrate(
                                    target.0,
                                    target.1,
                                    peer_vcap.2,
                                    80_000_000,
                                ),
                                chroma_444,
                            };
                            enc = FfmpegEncoder::new(params).ok();
                            if enc.is_none() {
                                machine.set_motion_lossy(false);
                            }
                        }
                        if let Some(e) = enc.as_mut() {
                            let enc_src: &[u8] = if target == (w, h) {
                                &data
                            } else {
                                wb_codec::video::bgra_scale_into(
                                    &data,
                                    w,
                                    h,
                                    &mut scaled_buf,
                                    target.0,
                                    target.1,
                                );
                                &scaled_buf
                            };
                            if let Ok(Some(au)) =
                                e.encode_bgra(enc_src, std::mem::take(&mut force_idr))
                            {
                                frame_seq += 1;
                                acks.on_sent(frame_seq, 1);
                                let _ = write_msg(
                                    &mut frames_send,
                                    &Frame::Video {
                                        frame_seq,
                                        capture_us: cap_us,
                                        codec,
                                        keyframe: au.keyframe,
                                        data: au.data,
                                    },
                                )
                                .await;
                                let _ = recycle_tx.send(data);
                                continue;
                            }
                        }
                    } else {
                        machine.set_motion_lossy(false);
                    }
                }
                // Lossless tile batch (full on initial/resize, Lz4Xor delta against `mirror` otherwise).
                let coords: Vec<(u16, u16)> = if resized {
                    (0..rows)
                        .flat_map(|ty| (0..cols).map(move |tx| (tx as u16, ty as u16)))
                        .collect()
                } else {
                    match action {
                        Action::SendTiles { tiles, .. } => tiles.iter().collect(),
                        _ => dirty.iter().collect(),
                    }
                };
                let mut tiles = Vec::with_capacity(coords.len());
                let prev_ref = FrameRef::new(w, h, &mirror);
                let mut batch_bytes = 0u64;
                for &(tx, ty) in &coords {
                    let t = match prev_ref.filter(|_| !resized) {
                        Some(pr) => wb_codec::encode_tile_delta(&fref, &pr, tx, ty),
                        None => wb_codec::encode_tile(&fref, tx, ty),
                    };
                    batch_bytes += t.data.len() as u64;
                    tiles.push(t);
                }
                mirror.copy_from_slice(&data);
                machine.on_bytes_sent(Instant::now(), batch_bytes);
                let _ = recycle_tx.send(std::mem::take(&mut data));
                frame_seq += 1;
                // Split into <= MAX_PART_BYTES parts sharing `frame_seq`.
                let mut parts: Vec<Vec<Tile>> = Vec::new();
                let mut cur_part: Vec<Tile> = Vec::new();
                let mut cur_bytes = 0usize;
                for t in tiles {
                    let sz = t.data.len() + TILE_OVERHEAD;
                    if !cur_part.is_empty() && cur_bytes + sz > MAX_PART_BYTES {
                        parts.push(std::mem::take(&mut cur_part));
                        cur_bytes = 0;
                    }
                    cur_bytes += sz;
                    cur_part.push(t);
                }
                if !cur_part.is_empty() {
                    parts.push(cur_part);
                }
                let part_count = parts.len().max(1);
                acks.on_sent(frame_seq, part_count as u32);
                for (idx, part) in parts.into_iter().enumerate() {
                    let is_last = idx + 1 == part_count;
                    let _ = write_msg(&mut frames_send, &Frame::TileBatch {
                        frame_seq,
                        capture_us: cap_us,
                        width: w,
                        height: h,
                        tiles: part,
                        settle: is_last,
                    }).await;
                }
                if verify {
                    let mf = FrameRef::new(w, h, &mirror).expect("mirror sized");
                    let hashes: Vec<u64> = (0..rows)
                        .flat_map(|ty| (0..cols).map(move |tx| tile_hash(&mf, tx, ty)))
                        .collect();
                    let _ = write_msg(&mut control_send, &Control::VerifyHashes {
                        lease_id: wire,
                        frame_seq,
                        tile_hashes: hashes,
                    }).await;
                }
            }
            reason = stop_rx.recv() => {
                let r = reason.unwrap_or(EndReason::UserReturn);
                break (r == EndReason::UserReturn, Some(r));
            }
            _ = hb.tick() => {
                hb_seq = hb_seq.wrapping_add(1);
                if write_msg(&mut control_send, &Control::Heartbeat { seq: hb_seq, sent_us: now_us() }).await.is_err() {
                    break (false, None);
                }
            }
            _ = tokio::time::sleep_until((last_rx + PEER_SILENCE).into()) => {
                warn!(lease_id = %lease_hex, "viewer silent for 1.5 s: restoring Linux window");
                break (false, None);
            }
        }
    };

    stop_cap.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(reason) = notify_peer {
        let _ = write_msg(
            &mut control_send,
            &Control::LeaseEnd {
                lease_id: wire,
                reason,
            },
        )
        .await;
    }
    let _ = control_send.finish();
    let _ = frames_send.finish();
    if close_on_end {
        conn.close(0u32.into(), b"lease ended");
    }
    lock(reg()).outbound_dgrams.remove(&wire);

    let _ = tokio::task::spawn_blocking(move || {
        if let Some(h) = cap_thread {
            let _ = h.join();
        }
        let res = x11_connect()
            .and_then(|(conn, _)| restore_linux_entry_with(&conn, &lin_entry, activate_on_restore));
        settle_rollback_journal(&journal, &lease_hex, res);
    })
    .await;
    // Remove from `reg().leases` only AFTER unpark completes so a rapid re-teleport cannot
    // snapshot ghosted opacity while the X11 window is still being restored.
    lock(reg()).leases.remove(&wire);
    info!(
        lease_id = format_args!("{wire:016x}"),
        "Linux outbound lease ended"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_xid_accepts_hex_prefix_only() {
        assert_eq!(parse_xid("0x04a00003"), Some(0x04a0_0003));
        assert_eq!(parse_xid("0X1f"), Some(0x1f));
        assert_eq!(parse_xid("12345"), None);
    }

    #[test]
    fn zpixmap_normalizes_padding_and_sets_opaque_alpha() {
        // 2x2 image with 12-byte padded rows (8 pixel bytes + 4 pad bytes per row).
        let raw = vec![
            10, 20, 30, 0, 40, 50, 60, 12, 99, 99, 99, 99, // row 0
            70, 80, 90, 0, 11, 22, 33, 0, 88, 88, 88, 88, // row 1
        ];
        let out = normalize_x11_zpixmap(&raw, 2, 2).expect("valid zpixmap");
        assert_eq!(
            out,
            vec![
                10, 20, 30, 255, 40, 50, 60, 255, // row 0
                70, 80, 90, 255, 11, 22, 33, 255, // row 1
            ]
        );
    }

    #[test]
    fn linux_journal_sweep_discards_exited_process_leaving_zero_files() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path().join("leases")).unwrap();
        let lin = LinuxEntry {
            kwin_uuid: "0xdeadbeef".into(),
            pid: u32::MAX - 1, // non-existent PID
            resource_class: "wb-test".into(),
            caption: "fixture".into(),
            frame_geometry: [100, 100, 640, 480],
            opacity: 1.0,
            keep_above: false,
            keep_below: false,
            skip_taskbar: false,
            skip_switcher: false,
            skip_pager: false,
            minimized: false,
        };
        let entry = LeaseEntry::new_linux("dev1", "win-desk", ParkStrategy::AlphaGhost, lin);
        journal.write(&entry).unwrap();
        assert_eq!(journal.list().unwrap().entries.len(), 1);
        let res = sweep_journal(&journal, None);
        assert_eq!(res["ok"], json!(true));
        assert_eq!(journal.list().unwrap().entries.len(), 0);
    }

    #[test]
    fn settle_differing_tiles_catches_stale_mirror_after_motion() {
        let (w, h) = (128u32, 128u32);
        let mirror = vec![10u8; (w * h) as usize * BPP];
        let mut data = mirror.clone();
        // Mutate pixel in bottom-right tile (1, 1) while mirror stays stale.
        let stride = w as usize * BPP;
        let off = 80 * stride + 80 * BPP;
        data[off..off + 4].copy_from_slice(&[255, 0, 0, 255]);
        let diff = differing_tiles(&data, &mirror, w, h);
        assert_eq!(diff, vec![(1, 1)]);
    }

    #[test]
    fn try_reserve_xid_blocks_concurrent_duplicate_teleport() {
        let mut r = SenderReg {
            allow: Vec::new(),
            verify: false,
            no_video: false,
            testbed: None,
            leases: BTreeMap::new(),
            in_flight_xids: HashSet::new(),
            mux_peers: BTreeMap::new(),
            outbound_dgrams: BTreeMap::new(),
        };
        assert!(try_reserve_xid(&mut r, 0x42).is_ok());
        assert!(
            try_reserve_xid(&mut r, 0x42).is_err(),
            "in-flight XID must reject concurrent second teleport"
        );
        r.in_flight_xids.remove(&0x42);
        assert!(try_reserve_xid(&mut r, 0x42).is_ok());
    }

    #[test]
    fn settle_rollback_journal_deletes_only_when_restore_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path().join("leases")).unwrap();
        let lin = LinuxEntry {
            kwin_uuid: "0x1234".into(),
            pid: 9999,
            resource_class: "test".into(),
            caption: "win".into(),
            frame_geometry: [10, 20, 640, 480],
            opacity: 1.0,
            keep_above: false,
            keep_below: false,
            skip_taskbar: false,
            skip_switcher: false,
            skip_pager: false,
            minimized: false,
        };
        let e1 = LeaseEntry::new_linux("dev1", "win-desk", ParkStrategy::AlphaGhost, lin.clone());
        journal.write(&e1).unwrap();
        // Failed restore MUST keep the journal entry on disk for recovery.
        settle_rollback_journal(&journal, &e1.lease_id, Err(anyhow!("X11 disconnected")));
        assert_eq!(journal.list().unwrap().entries.len(), 1);
        // Successful restore removes the journal entry cleanly.
        settle_rollback_journal(&journal, &e1.lease_id, Ok(true));
        assert_eq!(journal.list().unwrap().entries.len(), 0);
    }

    #[test]
    fn return_outbound_signals_shutdown_to_all_active_leases() {
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let mut r = SenderReg {
            allow: Vec::new(),
            verify: false,
            no_video: false,
            testbed: None,
            leases: BTreeMap::new(),
            in_flight_xids: HashSet::new(),
            mux_peers: BTreeMap::new(),
            outbound_dgrams: BTreeMap::new(),
        };
        r.leases.insert(
            1,
            OutboundLease {
                lease_id: "0000000000000001".into(),
                xid: 0x10,
                pid: 100,
                title: "a".into(),
                process: "a".into(),
                peer: "win-desk".into(),
                park: ParkStrategy::AlphaGhost,
                stop_tx: tx1,
            },
        );
        r.leases.insert(
            2,
            OutboundLease {
                lease_id: "0000000000000002".into(),
                xid: 0x20,
                pid: 200,
                title: "b".into(),
                process: "b".into(),
                peer: "win-desk".into(),
                park: ParkStrategy::AlphaGhost,
                stop_tx: tx2,
            },
        );
        let ids = return_outbound_in(&r, None, true, EndReason::Shutdown);
        assert_eq!(ids.len(), 2);
        assert_eq!(rx1.try_recv().ok(), Some(EndReason::Shutdown));
        assert_eq!(rx2.try_recv().ok(), Some(EndReason::Shutdown));
    }
}
