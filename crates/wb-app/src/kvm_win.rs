//! Software KVM, Windows agent side (`--kvm`): connects the hook thread
//! ([`wb_win32::kvm_capture`]) and the incoming target injector ([`wb_win32::kvm_inject`]) with
//! up to 8 QUIC peers on the 2D screen map (Phase 3 + Phase 4).
//!
//! * Multi-peer 2D mesh (desk mode): [`set_desk_map`] builds the full [`MeshPeer`] + [`MeshHop`]
//!   graph across all connected peers that announced `Control::KvmReady` and whose `accept_input`
//!   switch is enabled, so the cursor can traverse L-shaped, grid or linear setups of up to 8 PCs.
//! * Legacy 1D layout (`testbed.toml`): preserved unchanged when not in desk mode.
//! * Two-way KVM: when `me.accept_input` is enabled, Windows also announces `Control::KvmReady`
//!   with its virtual-desktop size and applies incoming `Control::Kvm` events via `WinKvmTarget`
//!   (`SendInput`), unless this machine's cursor is currently Remote on another screen.
//! * Group clipboard: local copies go to all ready peers with `share_clipboard == true`; peer
//!   copies are applied locally and relayed to the remaining peers ("newest copy wins").

use crate::common::{Layout, PeerSide};
use crate::desk::file::DeskFile;
use crate::kvm_link::ClipStats;
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use wb_core::clipboard::{ClipSync, Local};
use wb_core::kvm::{KvmTuning, MeshHop, MeshPeer, PauseReason};
use wb_core::map::{DEFAULT_GAP_TOL, MapNode, compute_segments};
use wb_proto::{CLIPBOARD_MINOR, Capabilities, Control, Edge, KvmEvent, Mods};
use wb_win32::clipboard::{ClipEvent, ClipboardWatcher};
use wb_win32::kvm_capture::{KvmCapture, KvmCmd, TargetedKvmSink};
use wb_win32::kvm_inject::{WinKvmTarget, virtual_desktop_size};

struct PeerKvm {
    device_id: String,
    name: String,
    width: u32,
    height: u32,
    absolute: bool,
    proto_minor: u16,
    caps: Capabilities,
    tx: mpsc::UnboundedSender<Control>,
}

#[derive(Default)]
struct State {
    peers: BTreeMap<u64, PeerKvm>,
    /// Legacy 1D active peer (`testbed.toml` mode).
    active: Option<u64>,
    /// Peer connection currently controlling *this* Windows PC (`Control::Kvm` inbound).
    inbound_owner: Option<u64>,
    /// Last mesh peer jumped to (`NextComputer` / `PrevComputer` cycle).
    cycle_idx: usize,
}

/// What the last process scan found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Scan {
    /// Exe name of another KVM's client or active peer (pauses the KVM).
    client: Option<String>,
    /// "Barrier server is running" (informational only).
    warning: Option<String>,
}

/// Classify a process list: the first client program found, and a warning for a server one.
#[cfg(test)]
fn classify(names: &[String]) -> Scan {
    let mut scan = Scan::default();
    for n in names {
        if scan.client.is_none() && wb_core::kvm_peers::windows_client(n).is_some() {
            scan.client = Some(n.clone());
        }
        if scan.warning.is_none()
            && let Some(f) = wb_core::kvm_peers::windows_server(n)
        {
            scan.warning = Some(format!("{f} server is running"));
        }
    }
    scan
}

const SCAN_EVERY: std::time::Duration = std::time::Duration::from_secs(3);

struct Hub {
    clip: Arc<ClipStats>,
    clip_sync: Mutex<ClipSync>,
    clip_seq: AtomicU32,
    last_clip_text: Mutex<Option<String>>,
    watcher: Mutex<Option<ClipboardWatcher>>,
    scan: Mutex<Scan>,
    capture: Mutex<Option<KvmCapture>>,
    target: Mutex<Option<WinKvmTarget>>,
    locked: AtomicBool,
    user_paused: AtomicBool,
    layout: Mutex<Layout>,
    desk: Mutex<Option<DeskFile>>,
    st: Mutex<State>,
}

static HUB: OnceLock<Arc<Hub>> = OnceLock::new();

fn mono_ms() -> u64 {
    static T0: OnceLock<std::time::Instant> = OnceLock::new();
    T0.get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn edge_of(side: PeerSide) -> Edge {
    match side {
        PeerSide::Left => Edge::Left,
        PeerSide::Right => Edge::Right,
    }
}

/// Install the hooks + target injector and start forwarding.
pub fn start(
    rt: &tokio::runtime::Handle,
    layout: Layout,
    release_mods: Mods,
    clipboard: bool,
) -> Result<()> {
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<(Option<u64>, KvmEvent)>();
    let sink: TargetedKvmSink = Arc::new(move |peer, ev| {
        let _ = ev_tx.send((peer, ev));
    });
    let capture = KvmCapture::start_targeted(release_mods, sink)
        .map_err(|e| anyhow!("software KVM: could not install the mouse/keyboard hooks: {e}"))?;
    let target = match WinKvmTarget::start() {
        Ok(t) => Some(t),
        Err(e) => {
            warn!("software KVM: incoming target injector unavailable: {e}");
            None
        }
    };
    let hub = Arc::new(Hub {
        clip: Arc::new(ClipStats::default()),
        clip_sync: Mutex::new(ClipSync::default()),
        clip_seq: AtomicU32::new(0),
        last_clip_text: Mutex::new(None),
        watcher: Mutex::new(None),
        scan: Mutex::new(Scan::default()),
        capture: Mutex::new(Some(capture)),
        target: Mutex::new(target),
        locked: AtomicBool::new(false),
        user_paused: AtomicBool::new(false),
        layout: Mutex::new(layout),
        desk: Mutex::new(None),
        st: Mutex::new(State::default()),
    });
    let _ = HUB.set(hub.clone());
    if clipboard {
        let (cl_tx, mut cl_rx) = mpsc::unbounded_channel::<ClipEvent>();
        match ClipboardWatcher::start(Arc::new(move |ev| {
            let _ = cl_tx.send(ev);
        })) {
            Ok(w) => {
                *lock(&hub.watcher) = Some(w);
                hub.clip.enabled.store(true, Ordering::Relaxed);
                info!("shared clipboard: on (text + PNG)");
                let h = hub.clone();
                rt.spawn(async move {
                    while let Some(ev) = cl_rx.recv().await {
                        h.clip_local(ev);
                    }
                });
            }
            Err(e) => tracing::warn!("shared clipboard unavailable: {e}"),
        }
    }
    let fwd = hub.clone();
    rt.spawn(async move {
        while let Some((peer, ev)) = ev_rx.recv().await {
            fwd.forward(peer, ev);
        }
    });
    rt.spawn(async move {
        loop {
            let paused_now = !lock(&hub.scan).client.is_none();
            tokio::time::sleep(if paused_now {
                SCAN_EVERY
            } else {
                std::time::Duration::from_secs(10)
            })
            .await;
            let Ok((client, server)) =
                tokio::task::spawn_blocking(wb_win32::kvm_capture::scan_kvm_peers).await
            else {
                continue;
            };
            hub.apply_scan(Scan {
                client,
                warning: server.map(|f| format!("{f} server is running")),
            });
        }
    });
    Ok(())
}

/// Desk mode: update the 2D screen map, switches and edge-crossing tuning live.
pub fn set_desk_map(desk: DeskFile) {
    if let Some(h) = HUB.get() {
        *lock(&h.layout) = desk.layout();
        let tuning = KvmTuning {
            dead_corners_px: desk.me.dead_corners_px as i32,
            crossing_delay_ms: u64::from(desk.me.crossing_delay_ms),
        };
        let accept_in = desk.me.accept_input;
        *lock(&h.desk) = Some(desk);
        if let Some(cap) = lock(&h.capture).as_ref() {
            cap.send(KvmCmd::SetTuning(tuning));
        }
        if !accept_in {
            if let Some(t) = lock(&h.target).as_ref() {
                t.release_all();
            }
            lock(&h.st).inbound_owner = None;
        }
        h.broadcast_our_ready();
        h.reconcile(None);
    }
}

/// `Control::KvmReady` for a newly connected peer when `--kvm` is running on Windows.
pub fn current_ready_msg() -> Option<Control> {
    let h = HUB.get()?;
    Some(h.our_ready_msg())
}

pub fn shutdown() {
    if let Some(h) = HUB.get() {
        let cap = lock(&h.capture).take();
        drop(cap);
        let tgt = lock(&h.target).take();
        drop(tgt);
        let w = lock(&h.watcher).take();
        drop(w);
    }
}

/// A peer connection announced (or withdrew) its input devices.
#[allow(clippy::too_many_arguments)]
pub fn on_ready(
    peer_id: u64,
    device_id: &str,
    name: &str,
    tx: &mpsc::UnboundedSender<Control>,
    width: u32,
    height: u32,
    absolute: bool,
    proto_minor: u16,
    caps: Capabilities,
) {
    if width > 0 && height > 0 {
        crate::desk::note_peer_display_size(device_id, width, height);
    }
    let Some(h) = HUB.get() else {
        return;
    };
    {
        let mut st = lock(&h.st);
        if width == 0 || height == 0 {
            st.peers.remove(&peer_id);
        } else {
            // Keep at most one active KVM entry per remote `device_id` (newest connection wins if reconnected).
            st.peers.insert(
                peer_id,
                PeerKvm {
                    device_id: device_id.to_owned(),
                    name: name.to_owned(),
                    width,
                    height,
                    absolute,
                    proto_minor,
                    caps,
                    tx: tx.clone(),
                },
            );
        }
    }
    h.reconcile(Some(peer_id));
}

/// Refresh local display dimensions and broadcast updated `KvmReady` + 2D mesh on display/DPI change.
pub fn on_display_change() {
    let (w, h) = virtual_desktop_size();
    crate::desk::set_local_display_size(w, h);
    if let Some(hub) = HUB.get() {
        hub.broadcast_our_ready();
        hub.reconcile(None);
    }
}

/// Incoming `Control::Kvm` from another computer controlling *this* Windows desktop.
pub fn on_inbound_kvm(peer_id: u64, ev: KvmEvent) {
    let Some(h) = HUB.get() else {
        return;
    };
    let accept = lock(&h.desk).as_ref().is_none_or(|d| d.me.accept_input)
        && !h.user_paused.load(Ordering::Relaxed)
        && lock(&h.scan).client.is_none();
    if !accept {
        return;
    }
    // Two people using two machines at once: do not accept inbound crossing while we own Remote.
    if lock(&h.capture).as_ref().is_some_and(|c| c.is_remote()) {
        return;
    }
    let allowed = {
        let mut st = lock(&h.st);
        match (st.inbound_owner, ev) {
            (None, KvmEvent::Enter { .. }) => {
                st.inbound_owner = Some(peer_id);
                true
            }
            (Some(cur), KvmEvent::Leave) if cur == peer_id => {
                st.inbound_owner = None;
                true
            }
            (Some(cur), _) if cur == peer_id => true,
            _ => false,
        }
    };
    if allowed && let Some(t) = lock(&h.target).as_ref() {
        t.inject(ev);
    }
}

/// A peer sent clipboard text: apply locally and relay to the other ready peers in the group.
pub fn on_clipboard(peer_id: u64, text: &str) {
    let Some(h) = HUB.get() else {
        return;
    };
    if !h.clip.active() || h.user_paused.load(Ordering::Relaxed) {
        return;
    }
    let desk_allows = {
        let d = lock(&h.desk);
        let st = lock(&h.st);
        let Some(sender) = st.peers.get(&peer_id) else {
            return;
        };
        match d.as_ref() {
            Some(df) => {
                df.me.share_clipboard
                    && df
                        .member(&sender.device_id)
                        .is_none_or(|m| m.share_clipboard)
            }
            None => st.active == Some(peer_id),
        }
    };
    if !desk_allows {
        return;
    }
    if lock(&h.clip_sync).on_peer(mono_ms(), text) {
        *lock(&h.last_clip_text) = Some(text.to_owned());
        if let Some(w) = lock(&h.watcher).as_ref() {
            w.set_text(text.to_owned());
            ClipStats::bump(&h.clip.received);
        }
        // Group clipboard relay to other connected peers (excluding sender).
        h.broadcast_clip_except(Some(peer_id), text);
    }
}

/// A peer sent a lossless PNG clipboard image: apply locally and relay to other capable peers.
pub fn on_clipboard_image(peer_id: u64, png: bytes::Bytes) {
    let Some(h) = HUB.get() else {
        return;
    };
    if !h.clip.active() || h.user_paused.load(Ordering::Relaxed) {
        return;
    }
    let desk_allows = {
        let d = lock(&h.desk);
        let st = lock(&h.st);
        let Some(sender) = st.peers.get(&peer_id) else {
            return;
        };
        match d.as_ref() {
            Some(df) => {
                df.me.share_clipboard
                    && df
                        .member(&sender.device_id)
                        .is_none_or(|m| m.share_clipboard)
            }
            None => st.active == Some(peer_id),
        }
    };
    if !desk_allows {
        return;
    }
    if lock(&h.clip_sync).on_peer_image(mono_ms(), &png) {
        if let Some(w) = lock(&h.watcher).as_ref() {
            w.set_image(png.to_vec());
            ClipStats::bump(&h.clip.received);
        }
        h.broadcast_clip_image_except(Some(peer_id), png);
    }
}

/// A peer connection ended.
pub fn peer_gone(peer_id: u64) {
    let Some(h) = HUB.get() else {
        return;
    };
    let (had, was_inbound) = {
        let mut st = lock(&h.st);
        let had = st.peers.remove(&peer_id).is_some();
        let was_in = st.inbound_owner == Some(peer_id);
        if was_in {
            st.inbound_owner = None;
        }
        (had, was_in)
    };
    if was_inbound && let Some(t) = lock(&h.target).as_ref() {
        t.release_all();
    }
    if had {
        h.reconcile(Some(peer_id));
    }
}

// ---- Hotkey actions ----

pub fn jump_to_slot(slot: u8) -> bool {
    let Some(h) = HUB.get() else { return false };
    if slot <= 1 {
        jump_home();
        return true;
    }
    let dev_id = {
        let d = lock(&h.desk);
        d.as_ref().and_then(|df| {
            df.map_nodes()
                .into_iter()
                .find(|n| n.slot == slot)
                .map(|n| n.device_id)
        })
    };
    let Some(dev_id) = dev_id else { return false };
    let pid = {
        let st = lock(&h.st);
        st.peers
            .iter()
            .find(|(_, p)| p.device_id.eq_ignore_ascii_case(&dev_id))
            .map(|(&id, _)| id)
    };
    let Some(peer_id) = pid else { return false };
    if let Some(cap) = lock(&h.capture).as_ref() {
        cap.send(KvmCmd::JumpToPeer { peer_id });
        return true;
    }
    false
}

pub fn jump_cycle(forward: bool) -> bool {
    let Some(h) = HUB.get() else { return false };
    let peer_id = {
        let mut st = lock(&h.st);
        if st.peers.is_empty() {
            return false;
        }
        let ids: Vec<u64> = st.peers.keys().copied().collect();
        st.cycle_idx = if forward {
            (st.cycle_idx + 1) % ids.len()
        } else {
            (st.cycle_idx + ids.len() - 1) % ids.len()
        };
        ids[st.cycle_idx]
    };
    if let Some(cap) = lock(&h.capture).as_ref() {
        cap.send(KvmCmd::JumpToPeer { peer_id });
        return true;
    }
    false
}

pub fn jump_home() {
    if let Some(h) = HUB.get()
        && let Some(cap) = lock(&h.capture).as_ref()
    {
        cap.send(KvmCmd::JumpHome);
    }
}

pub fn toggle_lock() -> bool {
    let Some(h) = HUB.get() else { return false };
    let next = !h.locked.load(Ordering::Relaxed);
    h.locked.store(next, Ordering::Relaxed);
    if let Some(cap) = lock(&h.capture).as_ref() {
        cap.send(KvmCmd::Pause {
            reason: PauseReason::Locked,
            on: next,
        });
    }
    info!(locked = next, "software KVM: cursor lock toggled");
    next
}

pub fn toggle_user_pause() -> bool {
    let Some(h) = HUB.get() else { return false };
    let next = !h.user_paused.load(Ordering::Relaxed);
    h.user_paused.store(next, Ordering::Relaxed);
    if let Some(cap) = lock(&h.capture).as_ref() {
        cap.send(KvmCmd::Pause {
            reason: PauseReason::UserPaused,
            on: next,
        });
    }
    if next && let Some(t) = lock(&h.target).as_ref() {
        t.release_all();
    }
    h.broadcast_our_ready();
    info!(paused = next, "software KVM: user pause toggled");
    next
}

pub fn send_clipboard_now() {
    let Some(h) = HUB.get() else { return };
    let txt = lock(&h.last_clip_text).clone();
    if let Some(t) = txt {
        h.broadcast_clip_except(None, &t);
    }
}

pub fn panic_release_all() {
    let Some(h) = HUB.get() else { return };
    if let Some(cap) = lock(&h.capture).as_ref() {
        cap.send(KvmCmd::Panic);
    }
    if let Some(t) = lock(&h.target).as_ref() {
        t.release_all();
    }
    lock(&h.st).inbound_owner = None;
}

/// `"kvm"` of the `status` JSON.
pub fn status() -> Value {
    let Some(h) = HUB.get() else {
        return json!({"enabled": false, "peer_ready": false, "remote": false,
            "paused": [], "warning": null, "capture_refusals": 0, "stale_keys_dropped": 0, "mods_resynced": 0,
            "clipboard": ClipStats::default().json()});
    };
    let ready = {
        let st = lock(&h.st);
        st.active.is_some() || !st.peers.is_empty()
    };
    let (remote, refusals, stale, resynced) =
        lock(&h.capture).as_ref().map_or((false, 0, 0, 0), |c| {
            (
                c.is_remote(),
                c.capture_refusals(),
                c.stale_keys_dropped(),
                c.mods_resynced(),
            )
        });
    let (inbound_remote, secure_desktop) = lock(&h.target).as_ref().map_or((false, false), |t| {
        (t.is_inbound_active(), t.is_secure_desktop())
    });
    let scan = lock(&h.scan).clone();
    let mut paused = Vec::new();
    if scan.client.is_some() {
        paused.push(PauseReason::OtherKvm.name());
    }
    if h.locked.load(Ordering::Relaxed) {
        paused.push(PauseReason::Locked.name());
    }
    if h.user_paused.load(Ordering::Relaxed) {
        paused.push(PauseReason::UserPaused.name());
    }
    let mut warning = scan.warning;
    if warning.is_none() && secure_desktop {
        warning = Some("Secure desktop (UAC) active: use the local keyboard".into());
    }
    let mut v = json!({
        "enabled": true,
        "peer_ready": ready,
        "remote": remote || inbound_remote,
        "locked": h.locked.load(Ordering::Relaxed),
        "secure_desktop": secure_desktop,
        "paused": paused,
        "warning": warning,
        "capture_refusals": refusals,
        "stale_keys_dropped": stale,
        "mods_resynced": resynced,
        "clipboard": h.clip.json(),
    });
    if let Some(c) = scan.client {
        v["other_program"] = c.into();
    }
    v
}

impl Hub {
    fn our_ready_msg(&self) -> Control {
        let accept = lock(&self.desk).as_ref().is_none_or(|d| d.me.accept_input)
            && !self.user_paused.load(Ordering::Relaxed)
            && lock(&self.scan).client.is_none()
            && lock(&self.target).is_some();
        if accept {
            let (width, height) = virtual_desktop_size();
            Control::KvmReady {
                width,
                height,
                absolute: true,
            }
        } else {
            Control::KvmReady {
                width: 0,
                height: 0,
                absolute: false,
            }
        }
    }

    fn broadcast_our_ready(&self) {
        let msg = self.our_ready_msg();
        let txs: Vec<mpsc::UnboundedSender<Control>> = lock(&self.st)
            .peers
            .values()
            .map(|p| p.tx.clone())
            .collect();
        for tx in txs {
            let _ = tx.send(msg.clone());
        }
    }

    fn broadcast_clip_except(&self, skip_peer: Option<u64>, text: &str) {
        let desk = lock(&self.desk).clone();
        if let Some(df) = &desk
            && !df.me.share_clipboard
        {
            return;
        }
        let targets: Vec<mpsc::UnboundedSender<Control>> = {
            let st = lock(&self.st);
            if let Some(df) = &desk {
                st.peers
                    .iter()
                    .filter(|(id, p)| {
                        Some(**id) != skip_peer
                            && p.proto_minor >= CLIPBOARD_MINOR
                            && df.member(&p.device_id).is_none_or(|m| m.share_clipboard)
                    })
                    .map(|(_, p)| p.tx.clone())
                    .collect()
            } else {
                st.active
                    .filter(|&id| Some(id) != skip_peer)
                    .and_then(|n| st.peers.get(&n))
                    .filter(|p| p.proto_minor >= CLIPBOARD_MINOR)
                    .map(|p| vec![p.tx.clone()])
                    .unwrap_or_default()
            }
        };
        if targets.is_empty() {
            return;
        }
        let seq = self
            .clip_seq
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        for tx in targets {
            if tx
                .send(Control::Clipboard {
                    seq,
                    text: text.to_owned(),
                })
                .is_ok()
            {
                ClipStats::bump(&self.clip.sent);
            }
        }
    }

    fn broadcast_clip_image_except(&self, skip_peer: Option<u64>, png: bytes::Bytes) {
        let desk = lock(&self.desk).clone();
        if let Some(df) = &desk
            && !df.me.share_clipboard
        {
            return;
        }
        let targets: Vec<mpsc::UnboundedSender<Control>> = {
            let st = lock(&self.st);
            if let Some(df) = &desk {
                st.peers
                    .iter()
                    .filter(|(id, p)| {
                        Some(**id) != skip_peer
                            && p.caps.contains(Capabilities::CLIPBOARD_IMAGE)
                            && df.member(&p.device_id).is_none_or(|m| m.share_clipboard)
                    })
                    .map(|(_, p)| p.tx.clone())
                    .collect()
            } else {
                st.active
                    .filter(|&id| Some(id) != skip_peer)
                    .and_then(|n| st.peers.get(&n))
                    .filter(|p| p.caps.contains(Capabilities::CLIPBOARD_IMAGE))
                    .map(|p| vec![p.tx.clone()])
                    .unwrap_or_default()
            }
        };
        if targets.is_empty() {
            return;
        }
        let seq = self
            .clip_seq
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        for tx in targets {
            if tx
                .send(Control::ClipboardImage {
                    seq,
                    png: png.clone(),
                })
                .is_ok()
            {
                ClipStats::bump(&self.clip.sent);
            }
        }
    }

    fn clip_local(&self, ev: ClipEvent) {
        if !self.clip.active() || self.user_paused.load(Ordering::Relaxed) {
            return;
        }
        match ev {
            ClipEvent::Private => ClipStats::bump(&self.clip.skipped_private),
            ClipEvent::Failed => ClipStats::bump(&self.clip.errors),
            ClipEvent::Text(text) => match lock(&self.clip_sync).on_local(mono_ms(), &text) {
                Local::Send => {
                    *lock(&self.last_clip_text) = Some(text.clone());
                    self.broadcast_clip_except(None, &text);
                }
                Local::TooBig => ClipStats::bump(&self.clip.skipped_too_big),
                Local::Ignore => {}
            },
            ClipEvent::Image(png) => match lock(&self.clip_sync).on_local_image(mono_ms(), &png) {
                Local::Send => {
                    self.broadcast_clip_image_except(None, bytes::Bytes::from(png));
                }
                Local::TooBig => ClipStats::bump(&self.clip.skipped_too_big),
                Local::Ignore => {}
            },
        }
    }

    fn apply_scan(&self, new: Scan) {
        let old = std::mem::replace(&mut *lock(&self.scan), new.clone());
        if old.client == new.client {
            return;
        }
        let on = new.client.is_some();
        self.clip.paused.store(on, Ordering::Relaxed);
        match &new.client {
            Some(exe) => info!(
                reasons = PauseReason::OtherKvm.name(),
                program = %exe,
                "software KVM: paused, another mouse-sharing program is running"
            ),
            None => info!("software KVM: no other mouse-sharing program is running; active again"),
        }
        if let Some(cap) = lock(&self.capture).as_ref() {
            cap.send(KvmCmd::Pause {
                reason: PauseReason::OtherKvm,
                on,
            });
        }
        self.broadcast_our_ready();
    }

    fn reconcile(&self, changed: Option<u64>) {
        let desk_opt = lock(&self.desk).clone();
        if let Some(df) = desk_opt {
            // Multi-peer 2D map mesh mode!
            let map_nodes = df.map_nodes();
            let (mesh_peers, mesh_hops) = {
                let active_pid = lock(&self.capture).as_ref().and_then(|c| c.active_peer());
                let mut st = lock(&self.st);
                // Map `device_id` -> newest ready `peer_id`, preserving any active Remote `peer_id`.
                let mut dev_to_pid: BTreeMap<String, u64> = BTreeMap::new();
                for (&pid, p) in &st.peers {
                    let allowed = df.member(&p.device_id).is_none_or(|m| m.accept_input);
                    if allowed {
                        dev_to_pid.insert(p.device_id.to_ascii_lowercase(), pid);
                    }
                }
                if let Some(apid) = active_pid
                    && let Some(pk) = st.peers.get(&apid)
                    && df.member(&pk.device_id).is_none_or(|m| m.accept_input)
                {
                    dev_to_pid.insert(pk.device_id.to_ascii_lowercase(), apid);
                }
                st.active = dev_to_pid.values().next().copied();
                let mut mpeers = Vec::new();
                for (&pid, dev_id) in dev_to_pid.iter().map(|(d, p)| (p, d)) {
                    if let Some(pk) = st.peers.get(&pid) {
                        let _ = dev_id;
                        mpeers.push(MeshPeer {
                            peer_id: pid,
                            width: pk.width,
                            height: pk.height,
                            absolute: pk.absolute,
                        });
                    }
                }
                let id_of = |n: &MapNode| -> Option<u64> {
                    if n.device_id.eq_ignore_ascii_case(&df.me.device_id) {
                        Some(0)
                    } else {
                        dev_to_pid.get(&n.device_id.to_ascii_lowercase()).copied()
                    }
                };
                // Active nodes = `me` (0) + connected ready peers.
                let active_nodes: Vec<MapNode> = map_nodes
                    .into_iter()
                    .filter(|n| id_of(n).is_some())
                    .collect();
                let mut hops = Vec::new();
                for src in &active_nodes {
                    let Some(from_id) = id_of(src) else { continue };
                    for seg in compute_segments(src, &active_nodes, DEFAULT_GAP_TOL) {
                        let to_id = if seg.device_id.eq_ignore_ascii_case(&df.me.device_id) {
                            Some(0)
                        } else {
                            dev_to_pid.get(&seg.device_id.to_ascii_lowercase()).copied()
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
                (mpeers, hops)
            };
            debug!(
                peers = mesh_peers.len(),
                hops = mesh_hops.len(),
                "software KVM: 2D mesh updated"
            );
            if let Some(cap) = lock(&self.capture).as_ref() {
                cap.send(KvmCmd::SetMesh {
                    peers: mesh_peers,
                    hops: mesh_hops,
                });
            }
            return;
        }

        let layout = lock(&self.layout).clone();
        let (cmd, log) = {
            let mut st = lock(&self.st);
            let new_active = st
                .peers
                .iter()
                .find(|(_, p)| layout.side_of(&p.name).is_some())
                .map(|(&id, _)| id);
            let old_active = st.active;
            st.active = new_active;
            let cmd = match (old_active, new_active) {
                (None, None) => None,
                (Some(_), None) => Some(KvmCmd::LinkDown),
                (old, Some(n)) => {
                    let p = &st.peers[&n];
                    let side = layout.side_of(&p.name).unwrap_or(PeerSide::Left);
                    let announce = old != Some(n) || changed == Some(n);
                    if old.is_some()
                        && old != Some(n)
                        && let Some(cap) = lock(&self.capture).as_ref()
                    {
                        cap.send(KvmCmd::LinkDown);
                    }
                    announce.then_some(KvmCmd::PeerReady {
                        edge: edge_of(side),
                        width: p.width,
                        height: p.height,
                        absolute: p.absolute,
                    })
                }
            };
            let log = new_active.map(|n| {
                let p = &st.peers[&n];
                (p.name.clone(), p.width, p.height, p.absolute)
            });
            (cmd, log)
        };
        match (&cmd, log) {
            (Some(KvmCmd::PeerReady { .. }), Some((name, w, h, abs))) => {
                info!(peer = %name, width = w, height = h, absolute = abs, "software KVM: peer can take input");
            }
            (Some(KvmCmd::LinkDown), _) => info!("software KVM: no peer can take input"),
            _ => {}
        }
        if let Some(cmd) = cmd
            && let Some(cap) = lock(&self.capture).as_ref()
        {
            cap.send(cmd);
        }
    }

    fn forward(&self, target_peer: Option<u64>, ev: KvmEvent) {
        let tx = {
            let st = lock(&self.st);
            let id = target_peer.or(st.active);
            id.and_then(|n| st.peers.get(&n)).map(|p| p.tx.clone())
        };
        if let Some(tx) = tx {
            let _ = tx.send(Control::Kvm(ev));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_sides_map_to_edges() {
        assert_eq!(edge_of(PeerSide::Left), Edge::Left);
        assert_eq!(edge_of(PeerSide::Right), Edge::Right);
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn scan_classification() {
        let none = classify(&names(&["explorer.exe", "Wow.exe", "windowbridge.exe"]));
        assert_eq!(none, Scan::default());
        let server = classify(&names(&["explorer.exe", "barriers.exe"]));
        assert_eq!(server.client, None);
        assert_eq!(server.warning.as_deref(), Some("Barrier server is running"));
        let both = classify(&names(&["Barrierc.EXE", "synergys.exe"]));
        assert_eq!(both.client.as_deref(), Some("Barrierc.EXE"));
        assert_eq!(both.warning.as_deref(), Some("Synergy server is running"));
    }

    #[test]
    fn status_without_a_hub_is_disabled() {
        let s = status();
        assert_eq!(s["enabled"], false);
        assert_eq!(s["peer_ready"], false);
        assert_eq!(s["remote"], false);
    }
}
