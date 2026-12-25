//! Software KVM ("share this mouse and keyboard with the other computer"): the pure state
//! machine of the *sending* side (Windows). No OS calls, no clock of its own, no I/O: the
//! Windows hook thread feeds it raw mouse/key events and acts on the returned [`Verdict`]s and
//! [`Action`]s.
//!
//! Model: the peer's desktop sits next to ours on one edge ([`Edge`]). While the cursor is
//! **Local** every event passes untouched. When it pushes against that edge (and no mouse button
//! is down, and the peer announced it can inject input) the machine switches to **Remote**: the
//! real cursor is parked at a fixed point, every mouse/key event is swallowed and forwarded as a
//! [`KvmEvent`], and a virtual cursor (in the peer desktop's logical pixels) accumulates the
//! deltas. Pushing the virtual cursor past the peer's facing edge, the release hotkey, the link
//! going down or the peer withdrawing returns to Local.
//!
//! Safety rules encoded here (and unit-tested):
//! * Events flagged as injected are never handled: WindowBridge injects input on Windows itself
//!   for PiP interaction; handling those would form a loop.
//! * A key-up for a key that went down while Local always passes; a key-up for a key that went
//!   down in Remote is always swallowed, so neither machine is left with a stuck key. Modifiers
//!   held across a crossing are mirrored to the side the cursor arrives on (peer: `Key` after
//!   `Enter`; Windows: `Action::InjectKey`), and everything the peer still holds is released
//!   before `Leave`. A [`Probe`] of the physical keys heals stale entries at entry.
//! * Motion towards the peer is coalesced to at most one [`KvmEvent::Motion`] per
//!   [`MOTION_MIN_INTERVAL_MS`] (deltas summed, last position kept); other events flush it first
//!   so the order is preserved. [`Kvm::tick`] flushes the tail.

use wb_proto::{Button, Edge, KvmEvent, Mods};

/// HID usage of the `End` key (the release hotkey is the teleport modifiers + `End`).
pub const HID_END: u16 = 0x4D;
/// At most ~250 `Motion` events per second.
pub const MOTION_MIN_INTERVAL_MS: u64 = 4;
/// Distance from the edge of the peer desktop at which the virtual cursor appears.
pub const REMOTE_ENTRY_INSET: i32 = 2;
/// Distance from the crossing edge at which the real cursor is put back.
pub const LOCAL_RESTORE_INSET: i32 = 2;
/// After returning to Local, the cursor must move this far from the edge before it can cross
/// again (no ping-pong).
pub const REARM_MARGIN: i32 = 8;
/// A key-down later than this after the previous down of the same key is not an auto-repeat
/// (Windows: repeat delay at most 1 s, then repeats every <= ~400 ms).
pub const STALE_REPEAT_MS: u64 = 2000;

/// Integer rectangle, `right`/`bottom` exclusive (the Windows virtual desktop).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(1)
    }
    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(1)
    }
    pub fn centre(&self) -> (i32, i32) {
        (self.left + self.width() / 2, self.top + self.height() / 2)
    }
}

/// What the hook must do with the event it just handed over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Let the system (and every other hook) see it.
    Pass,
    /// Eat it.
    Swallow,
}

/// Side effects, in order. Drain with [`Kvm::take_actions`] after every call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Send this event to the peer.
    Send(KvmEvent),
    /// Move the real cursor to this point and keep it there while Remote.
    Park { x: i32, y: i32 },
    /// Put the real cursor back here (we are Local again).
    Restore { x: i32, y: i32 },
    /// Make Windows itself see this key event (a modifier still physically held that the peer
    /// owned while the cursor was away: Windows must learn it is down so the later physical
    /// key-up is meaningful).
    InjectKey { hid: u16, pressed: bool },
}

/// Optional edge-crossing tuning (Phase 3: dead corners and accidental-graze push delay).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KvmTuning {
    /// Pixels from each corner of the local screen where edge crossings are suppressed.
    pub dead_corners_px: i32,
    /// Milliseconds the pointer must push against an edge before crossing (`0` = immediate).
    pub crossing_delay_ms: u64,
}

/// One ready remote desktop in a multi-PC mesh (`peer_id != 0`; `0` is reserved for Local).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshPeer {
    pub peer_id: u64,
    pub width: u32,
    pub height: u32,
    pub absolute: bool,
}

/// One directed seam between two screens (`0` = Local, `!= 0` = `MeshPeer.peer_id`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshHop {
    pub from_id: u64,
    pub edge: Edge,
    pub from_start_bp: u32,
    pub from_end_bp: u32,
    pub to_id: u64,
    pub to_start_bp: u32,
    pub to_end_bp: u32,
}

/// Physical state, asked only at the moment of a crossing (never per event).
pub trait Probe {
    /// Has another program captured the mouse (refuse this crossing)?
    fn captured(&mut self) -> bool;
    /// Is the key with this HID usage physically down right now? `None` = unknown (the state
    /// machine keeps what it believes).
    fn key_down(&mut self, hid: u16) -> Option<bool>;
}

/// Adapter for the closure-only API ([`Kvm::mouse_checked`]): no key knowledge.
struct CaptureOnly<F: FnOnce() -> bool>(Option<F>);

impl<F: FnOnce() -> bool> Probe for CaptureOnly<F> {
    fn captured(&mut self) -> bool {
        self.0.take().is_some_and(|f| f())
    }
    fn key_down(&mut self, _hid: u16) -> Option<bool> {
        None
    }
}

fn is_modifier(hid: u16) -> bool {
    (0xE0..=0xE7).contains(&hid)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    /// `x`,`y` of the [`MouseIn`] is the new cursor position.
    Move,
    Button {
        button: Button,
        pressed: bool,
    },
    /// Windows convention: positive `dy_v120` = up, positive `dx_v120` = right.
    Wheel {
        dx_v120: i32,
        dy_v120: i32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseIn {
    pub x: i32,
    pub y: i32,
    /// `LLMHF_INJECTED`: never handled.
    pub injected: bool,
    pub kind: MouseKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyIn {
    /// USB HID usage (keyboard page); `0` = a key with no HID usage (swallowed while Remote,
    /// never forwarded).
    pub hid: u16,
    pub pressed: bool,
    /// `LLKHF_INJECTED`: never handled.
    pub injected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KvmConfig {
    /// Modifiers of the release hotkey (`<mods>+End`), as `--hotkey` configures them.
    pub release_mods: Mods,
}

/// Why the KVM is paused (a set: several may hold at once). While any holds, the cursor never
/// enters Remote and a running Remote session is ended like the release hotkey does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PauseReason {
    /// Another mouse-sharing program (client or active peer) is running.
    OtherKvm,
    /// Another program has captured the mouse (game, clipped or hidden cursor).
    CursorCaptured,
    /// User toggled "lock pointer to this screen" (for games).
    Locked,
    /// User toggled "pause sharing".
    UserPaused,
}

impl PauseReason {
    const fn bit(self) -> u8 {
        match self {
            PauseReason::OtherKvm => 1,
            PauseReason::CursorCaptured => 2,
            PauseReason::Locked => 4,
            PauseReason::UserPaused => 8,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            PauseReason::OtherKvm => "other_kvm",
            PauseReason::CursorCaptured => "cursor_captured",
            PauseReason::Locked => "locked",
            PauseReason::UserPaused => "user_paused",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Peer {
    id: u64,
    edge: Edge,
    w: i32,
    h: i32,
    absolute: bool,
    my_start_bp: u32,
    my_end_bp: u32,
    peer_start_bp: u32,
    peer_end_bp: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Local,
    Remote,
}

fn bit(b: Button) -> u8 {
    match b {
        Button::Left => 1,
        Button::Right => 2,
        Button::Middle => 4,
        Button::X1 => 8,
        Button::X2 => 16,
    }
}

fn opposite(e: Edge) -> Edge {
    match e {
        Edge::Left => Edge::Right,
        Edge::Right => Edge::Left,
        Edge::Top => Edge::Bottom,
        Edge::Bottom => Edge::Top,
    }
}

/// `v` in `[0, from-1]` mapped proportionally to `[0, to-1]`.
fn scale(v: i32, from: i32, to: i32) -> i32 {
    let from = i64::from(from.max(1));
    let to = i64::from(to.max(1));
    if from <= 1 {
        return 0;
    }
    let v = i64::from(v).clamp(0, from - 1);
    ((v * (to - 1) + (from - 1) / 2) / (from - 1)) as i32
}

/// The sending side's state machine.
#[derive(Debug)]
pub struct Kvm {
    cfg: KvmConfig,
    tuning: KvmTuning,
    desktop: Rect,
    peer: Option<Peer>,
    mesh_peers: Vec<MeshPeer>,
    mesh_hops: Vec<MeshHop>,
    push_since: Option<(u64, Edge, u64)>,
    mode: Mode,
    /// Virtual cursor in the peer desktop's logical pixels (valid while Remote).
    vx: i32,
    vy: i32,
    park: (i32, i32),
    /// May the cursor cross again (see [`REARM_MARGIN`])?
    armed: bool,
    /// Mouse buttons (bit per [`Button`]) that went down while Local / that went down in Remote
    /// and whose release is still owed to the peer (and must be swallowed).
    local_buttons: u8,
    owed_buttons: u8,
    /// Same for keys (HID usages).
    local_keys: Vec<u16>,
    owed_keys: Vec<u16>,
    /// Keys whose down was consumed locally (the release hotkey's `End`): swallow the up only.
    swallow_keys: Vec<u16>,
    /// Modifiers held since Local that were announced to the peer at entry (their physical
    /// key-up is Passed to Windows *and* forwarded to the peer).
    mirrored_keys: Vec<u16>,
    /// Modifier state from all non-injected key events: bit `hid - 0xE0`.
    mods_down: u8,
    pend_dx: i32,
    pend_dy: i32,
    pending: bool,
    last_motion_ms: u64,
    actions: Vec<(Option<u64>, Action)>,
    /// Bit set of [`PauseReason`]s.
    paused: u8,
    /// Crossings refused because the mouse was captured by another program.
    capture_refusals: u64,
    /// Stale held-key entries (key-up never seen) dropped at crossings or on a late re-press.
    stale_keys_dropped: u64,
    /// Time of the last physical key-down per HID usage (stale-entry detection).
    last_down: Vec<(u16, u64)>,
    /// Corrections of the peer's modifier view to match `mods_down`.
    mods_resynced: u64,
}

impl Kvm {
    pub fn new(cfg: KvmConfig, desktop: Rect) -> Self {
        Kvm {
            cfg,
            tuning: KvmTuning::default(),
            desktop,
            peer: None,
            mesh_peers: Vec::new(),
            mesh_hops: Vec::new(),
            push_since: None,
            mode: Mode::Local,
            vx: 0,
            vy: 0,
            park: desktop.centre(),
            armed: true,
            local_buttons: 0,
            owed_buttons: 0,
            local_keys: Vec::new(),
            owed_keys: Vec::new(),
            swallow_keys: Vec::new(),
            mirrored_keys: Vec::new(),
            mods_down: 0,
            pend_dx: 0,
            pend_dy: 0,
            pending: false,
            last_motion_ms: 0,
            actions: Vec::new(),
            paused: 0,
            capture_refusals: 0,
            stale_keys_dropped: 0,
            last_down: Vec::new(),
            mods_resynced: 0,
        }
    }

    fn push_action(&mut self, act: Action) {
        let target = match act {
            Action::Send(_) => self.peer.map(|p| p.id).filter(|&id| id != 0),
            _ => None,
        };
        self.actions.push((target, act));
    }

    pub fn set_tuning(&mut self, tuning: KvmTuning) {
        self.tuning = tuning;
    }

    pub fn tuning(&self) -> KvmTuning {
        self.tuning
    }

    /// Replace the multi-peer 2D map mesh (`mesh_peers` + `mesh_hops`). If the currently active
    /// remote peer vanished from `mesh_peers`, immediately returns to Local without sending
    /// `Leave` to the dead link.
    pub fn set_mesh(&mut self, peers: Vec<MeshPeer>, hops: Vec<MeshHop>) {
        self.mesh_peers = peers
            .into_iter()
            .filter(|p| p.peer_id != 0 && p.width > 0 && p.height > 0)
            .collect();
        self.mesh_hops = hops;
        if self.mode == Mode::Remote
            && let Some(cur) = self.peer
            && cur.id != 0
        {
            if let Some(mp) = self.mesh_peers.iter().find(|p| p.peer_id == cur.id) {
                let w = i32::try_from(mp.width).unwrap_or(i32::MAX);
                let h = i32::try_from(mp.height).unwrap_or(i32::MAX);
                self.peer = Some(Peer {
                    w,
                    h,
                    absolute: mp.absolute,
                    ..cur
                });
                self.vx = self.vx.clamp(0, w - 1);
                self.vy = self.vy.clamp(0, h - 1);
            } else {
                self.return_local(None, false);
                self.peer = None;
            }
        }
    }

    /// Currently controlled mesh peer ID (`None` when Local or using legacy single-peer `peer_ready`).
    pub fn active_peer_id(&self) -> Option<u64> {
        if self.mode == Mode::Remote {
            self.peer.map(|p| p.id).filter(|&id| id != 0)
        } else {
            None
        }
    }

    /// Jump the cursor straight to the centre of `peer_id` (`Ctrl+Alt+1..8`).
    pub fn jump_to_peer(&mut self, now_ms: u64, peer_id: u64, probe: &mut impl Probe) -> bool {
        if self.paused != 0 || self.buttons_held() {
            return false;
        }
        let Some(&mp) = self.mesh_peers.iter().find(|p| p.peer_id == peer_id) else {
            return false;
        };
        if self.mode == Mode::Local && probe.captured() {
            self.capture_refusals += 1;
            return false;
        }
        let w = i32::try_from(mp.width).unwrap_or(i32::MAX).max(1);
        let h = i32::try_from(mp.height).unwrap_or(i32::MAX).max(1);
        if self.mode == Mode::Remote {
            if self.peer.map(|p| p.id) == Some(peer_id) {
                self.vx = w / 2;
                self.vy = h / 2;
                self.push_action(Action::Send(KvmEvent::Motion {
                    dx: 0,
                    dy: 0,
                    x: self.vx,
                    y: self.vy,
                }));
                return true;
            }
            self.hop_remote_peer(
                now_ms,
                Peer {
                    id: peer_id,
                    edge: Edge::Left,
                    w,
                    h,
                    absolute: mp.absolute,
                    my_start_bp: 0,
                    my_end_bp: crate::map::BP_MAX,
                    peer_start_bp: 0,
                    peer_end_bp: crate::map::BP_MAX,
                },
                w / 2,
                h / 2,
            );
            return true;
        }
        let p = Peer {
            id: peer_id,
            edge: Edge::Left,
            w,
            h,
            absolute: mp.absolute,
            my_start_bp: 0,
            my_end_bp: crate::map::BP_MAX,
            peer_start_bp: 0,
            peer_end_bp: crate::map::BP_MAX,
        };
        self.peer = Some(p);
        self.enter_at(now_ms, p, w / 2, h / 2, probe);
        true
    }

    /// Jump the pointer back to the centre of the local screen (release hotkey / command).
    pub fn jump_home(&mut self) {
        self.push_since = None;
        if self.mode == Mode::Remote {
            self.return_local(None, true);
        }
    }

    /// Emergency panic: release every held key/button, leave Remote, clear sticky state.
    pub fn panic_release(&mut self) {
        self.push_since = None;
        if self.mode == Mode::Remote {
            self.return_local(None, true);
        }
        self.local_buttons = 0;
        self.owed_buttons = 0;
        self.local_keys.clear();
        self.owed_keys.clear();
        self.swallow_keys.clear();
        self.mirrored_keys.clear();
        self.mods_down = 0;
    }

    /// Add or remove a pause reason. Adding the first one while Remote returns to Local exactly
    /// like the release hotkey (`Leave`, cursor restored at the screen centre).
    pub fn set_pause(&mut self, reason: PauseReason, on: bool) {
        if on {
            self.paused |= reason.bit();
            if self.mode == Mode::Remote {
                self.return_local(None, true);
            }
        } else {
            self.paused &= !reason.bit();
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused != 0
    }

    pub fn pause_reasons(&self) -> Vec<PauseReason> {
        [
            PauseReason::OtherKvm,
            PauseReason::CursorCaptured,
            PauseReason::Locked,
            PauseReason::UserPaused,
        ]
        .into_iter()
        .filter(|r| self.paused & r.bit() != 0)
        .collect()
    }

    /// Crossings refused so far because another program had captured the mouse.
    pub fn capture_refusals(&self) -> u64 {
        self.capture_refusals
    }

    /// Stale held-key entries healed so far (the key-up never reached the hook).
    pub fn stale_keys_dropped(&self) -> u64 {
        self.stale_keys_dropped
    }

    /// Modifier presses/releases sent to the peer so its view matched the physical state.
    pub fn mods_resynced(&self) -> u64 {
        self.mods_resynced
    }

    /// The Windows virtual desktop changed (monitor layout).
    pub fn set_desktop(&mut self, desktop: Rect) {
        self.desktop = desktop;
    }

    pub fn is_remote(&self) -> bool {
        self.mode == Mode::Remote
    }

    pub fn has_pending_push(&self) -> bool {
        self.push_since.is_some()
    }

    /// The peer announced it can take our input.
    pub fn peer_is_ready(&self) -> bool {
        self.peer.is_some() || !self.mesh_peers.is_empty()
    }

    /// The park point (valid while Remote).
    pub fn park_point(&self) -> (i32, i32) {
        self.park
    }

    pub fn virtual_cursor(&self) -> (i32, i32) {
        (self.vx, self.vy)
    }

    /// Side effects produced since the last call, in order.
    pub fn take_actions(&mut self) -> Vec<Action> {
        self.actions.drain(..).map(|(_, a)| a).collect()
    }

    /// Side effects paired with the target mesh `peer_id` (`Some(id)` for `Action::Send` in mesh
    /// mode, `None` for local cursor/key actions or single-peer legacy mode).
    pub fn take_targeted_actions(&mut self) -> Vec<(Option<u64>, Action)> {
        std::mem::take(&mut self.actions)
    }

    /// `Control::KvmReady`: `width == 0` (or `height == 0`) withdraws the peer. `edge` is the
    /// side of *our* desktop the peer sits on.
    pub fn peer_ready(&mut self, edge: Edge, width: u32, height: u32, absolute: bool) {
        if width == 0 || height == 0 {
            self.peer_gone();
            return;
        }
        let (w, h) = (
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
        );
        self.peer = Some(Peer {
            id: 0,
            edge,
            w,
            h,
            absolute,
            my_start_bp: 0,
            my_end_bp: crate::map::BP_MAX,
            peer_start_bp: 0,
            peer_end_bp: crate::map::BP_MAX,
        });
        if self.mode == Mode::Remote {
            self.vx = self.vx.clamp(0, w - 1);
            self.vy = self.vy.clamp(0, h - 1);
        }
    }

    /// The control connection to the peer went down: back to Local at once (no `Leave`: the
    /// peer releases everything itself on link loss).
    pub fn link_down(&mut self) {
        self.peer_gone();
    }

    fn peer_gone(&mut self) {
        self.peer = None;
        if self.mode == Mode::Remote {
            self.return_local(None, false);
        }
        self.mirrored_keys.clear();
        self.pending = false;
        self.pend_dx = 0;
        self.pend_dy = 0;
    }

    /// Handle one mouse event.
    pub fn mouse(&mut self, now_ms: u64, ev: MouseIn) -> Verdict {
        self.mouse_checked(now_ms, ev, || false)
    }

    /// Like [`Kvm::mouse`]; `captured` is asked only at the moment a crossing would happen
    /// (another program owns the mouse: refuse this crossing, count it, change nothing else).
    pub fn mouse_checked(
        &mut self,
        now_ms: u64,
        ev: MouseIn,
        captured: impl FnOnce() -> bool,
    ) -> Verdict {
        self.mouse_probed(now_ms, ev, &mut CaptureOnly(Some(captured)))
    }

    /// Like [`Kvm::mouse`]; `probe` is asked (only at the moment a crossing would happen)
    /// whether the mouse is captured and which keys are physically down.
    pub fn mouse_probed(&mut self, now_ms: u64, ev: MouseIn, probe: &mut impl Probe) -> Verdict {
        if ev.injected {
            return Verdict::Pass;
        }
        match self.mode {
            Mode::Local => self.mouse_local(now_ms, ev, probe),
            Mode::Remote => self.mouse_remote(now_ms, ev),
        }
    }

    fn buttons_held(&self) -> bool {
        self.local_buttons | self.owed_buttons != 0
    }

    fn crossing(edge: Edge, d: Rect, x: i32, y: i32) -> bool {
        match edge {
            Edge::Left => x <= d.left,
            Edge::Right => x >= d.right - 1,
            Edge::Top => y <= d.top,
            Edge::Bottom => y >= d.bottom - 1,
        }
    }

    fn away_from_edge(edge: Edge, d: Rect, x: i32, y: i32) -> bool {
        match edge {
            Edge::Left => x > d.left + REARM_MARGIN,
            Edge::Right => x < d.right - 1 - REARM_MARGIN,
            Edge::Top => y > d.top + REARM_MARGIN,
            Edge::Bottom => y < d.bottom - 1 - REARM_MARGIN,
        }
    }

    fn in_dead_corner(d: Rect, x: i32, y: i32, px: i32) -> bool {
        px > 0
            && (x < d.left + px || x > d.right - 1 - px)
            && (y < d.top + px || y > d.bottom - 1 - px)
    }

    fn away_from_all_edges(d: Rect, x: i32, y: i32) -> bool {
        x > d.left + REARM_MARGIN
            && x < d.right - 1 - REARM_MARGIN
            && y > d.top + REARM_MARGIN
            && y < d.bottom - 1 - REARM_MARGIN
    }

    fn candidate_local_peer(&self, x: i32, y: i32) -> Option<Peer> {
        let d = self.desktop;
        if Self::in_dead_corner(d, x, y, self.tuning.dead_corners_px) {
            return None;
        }
        if !self.mesh_hops.is_empty() {
            for hop in &self.mesh_hops {
                if hop.from_id != 0 || hop.to_id == 0 || !Self::crossing(hop.edge, d, x, y) {
                    continue;
                }
                let (along, len) = match hop.edge {
                    Edge::Left | Edge::Right => (y - d.top, d.height()),
                    Edge::Top | Edge::Bottom => (x - d.left, d.width()),
                };
                if !crate::map::in_segment(along, len, hop.from_start_bp, hop.from_end_bp) {
                    continue;
                }
                if let Some(mp) = self.mesh_peers.iter().find(|p| p.peer_id == hop.to_id) {
                    return Some(Peer {
                        id: mp.peer_id,
                        edge: hop.edge,
                        w: i32::try_from(mp.width).unwrap_or(i32::MAX).max(1),
                        h: i32::try_from(mp.height).unwrap_or(i32::MAX).max(1),
                        absolute: mp.absolute,
                        my_start_bp: hop.from_start_bp,
                        my_end_bp: hop.from_end_bp,
                        peer_start_bp: hop.to_start_bp,
                        peer_end_bp: hop.to_end_bp,
                    });
                }
            }
            return None;
        }
        let p = self.peer?;
        Self::crossing(p.edge, d, x, y).then_some(p)
    }

    fn mouse_local(&mut self, now: u64, ev: MouseIn, probe: &mut impl Probe) -> Verdict {
        match ev.kind {
            MouseKind::Move => {
                if !self.armed {
                    let rearm = if !self.mesh_hops.is_empty() {
                        Self::away_from_all_edges(self.desktop, ev.x, ev.y)
                    } else if let Some(p) = self.peer {
                        Self::away_from_edge(p.edge, self.desktop, ev.x, ev.y)
                    } else {
                        false
                    };
                    if rearm {
                        self.armed = true;
                    }
                }
                if self.armed
                    && !self.buttons_held()
                    && self.paused == 0
                    && let Some(p) = self.candidate_local_peer(ev.x, ev.y)
                {
                    if self.tuning.crossing_delay_ms > 0 {
                        match self.push_since {
                            Some((pid, ed, t0)) if pid == p.id && ed == p.edge => {
                                if now.saturating_sub(t0) < self.tuning.crossing_delay_ms {
                                    return Verdict::Pass;
                                }
                            }
                            _ => {
                                self.push_since = Some((p.id, p.edge, now));
                                return Verdict::Pass;
                            }
                        }
                    }
                    self.push_since = None;
                    if probe.captured() {
                        self.capture_refusals += 1;
                        return Verdict::Pass;
                    }
                    self.peer = Some(p);
                    self.enter(now, p, ev.x, ev.y, probe);
                    return Verdict::Swallow;
                }
                self.push_since = None;
                Verdict::Pass
            }
            MouseKind::Button { button, pressed } => {
                let b = bit(button);
                if pressed {
                    self.local_buttons |= b;
                    Verdict::Pass
                } else if self.owed_buttons & b != 0 {
                    // Pressed in Remote, released after we came back: the peer still owes it.
                    self.owed_buttons &= !b;
                    if self.peer.is_some() {
                        self.push_action(Action::Send(KvmEvent::Button { button, pressed }));
                    }
                    Verdict::Swallow
                } else {
                    self.local_buttons &= !b;
                    Verdict::Pass
                }
            }
            MouseKind::Wheel { .. } => Verdict::Pass,
        }
    }

    fn map_coord(v: i32, from_len: i32, f0: u32, f1: u32, to_len: i32, t0: u32, t1: u32) -> i32 {
        if f0 == 0 && f1 == crate::map::BP_MAX && t0 == 0 && t1 == crate::map::BP_MAX {
            scale(v, from_len, to_len)
        } else {
            crate::map::map_along_segment(v, from_len, f0, f1, to_len, t0, t1)
        }
    }

    fn enter(&mut self, now: u64, p: Peer, x: i32, y: i32, probe: &mut impl Probe) {
        let d = self.desktop;
        let map_y = Self::map_coord(
            y - d.top,
            d.height(),
            p.my_start_bp,
            p.my_end_bp,
            p.h,
            p.peer_start_bp,
            p.peer_end_bp,
        );
        let map_x = Self::map_coord(
            x - d.left,
            d.width(),
            p.my_start_bp,
            p.my_end_bp,
            p.w,
            p.peer_start_bp,
            p.peer_end_bp,
        );
        let (vx, vy) = match p.edge {
            Edge::Left => (p.w - REMOTE_ENTRY_INSET, map_y),
            Edge::Right => (REMOTE_ENTRY_INSET - 1, map_y),
            Edge::Top => (map_x, p.h - REMOTE_ENTRY_INSET),
            Edge::Bottom => (map_x, REMOTE_ENTRY_INSET - 1),
        };
        self.enter_at(now, p, vx, vy, probe);
    }

    fn enter_at(&mut self, now: u64, p: Peer, vx: i32, vy: i32, probe: &mut impl Probe) {
        // Heal entries whose key-up the hook never saw (lock screen, UAC, Ctrl+Alt+Del): such a
        // stale `local_keys` entry would swallow every later press of that key while Remote.
        let before = self.local_keys.len() + self.swallow_keys.len();
        self.local_keys
            .retain(|&k| probe.key_down(k) != Some(false));
        self.swallow_keys
            .retain(|&k| probe.key_down(k) != Some(false));
        self.stale_keys_dropped +=
            (before - self.local_keys.len() - self.swallow_keys.len()) as u64;
        // Modifier state as it physically is now.
        for hid in 0xE0u16..=0xE7 {
            if let Some(down) = probe.key_down(hid) {
                let b = 1u8 << (hid - 0xE0);
                if down {
                    self.mods_down |= b;
                } else {
                    self.mods_down &= !b;
                }
            }
        }
        let d = self.desktop;
        self.vx = vx.clamp(0, p.w - 1);
        self.vy = vy.clamp(0, p.h - 1);
        self.mode = Mode::Remote;
        self.park = d.centre();
        self.pending = false;
        self.pend_dx = 0;
        self.pend_dy = 0;
        self.last_motion_ms = now;
        self.push_action(Action::Send(KvmEvent::Enter {
            x: self.vx,
            y: self.vy,
        }));
        self.push_action(Action::Park {
            x: self.park.0,
            y: self.park.1,
        });
        // Modifiers still held from Local: the peer must know (Shift+@ etc.).
        self.mirrored_keys.clear();
        for i in 0..self.local_keys.len() {
            let hid = self.local_keys[i];
            if is_modifier(hid) {
                self.mirrored_keys.push(hid);
                self.push_action(Action::Send(KvmEvent::Key {
                    hid_usage: hid,
                    pressed: true,
                }));
            }
        }
    }

    /// Direct Remote(A) -> Remote(B) hand-over across an interior mesh seam (or `jump_to_peer`).
    fn hop_remote_peer(&mut self, now: u64, next: Peer, vx: i32, vy: i32) {
        self.flush(now);
        let mut carry_mods = Vec::new();
        let owed_all = std::mem::take(&mut self.owed_keys);
        let mirrored = std::mem::take(&mut self.mirrored_keys);
        for &hid in mirrored.iter().chain(owed_all.iter()) {
            self.push_action(Action::Send(KvmEvent::Key {
                hid_usage: hid,
                pressed: false,
            }));
            if is_modifier(hid) && !carry_mods.contains(&hid) {
                carry_mods.push(hid);
            }
        }
        for button in [
            Button::Left,
            Button::Right,
            Button::Middle,
            Button::X1,
            Button::X2,
        ] {
            if self.owed_buttons & bit(button) != 0 {
                self.push_action(Action::Send(KvmEvent::Button {
                    button,
                    pressed: false,
                }));
            }
        }
        self.owed_buttons = 0;
        self.push_action(Action::Send(KvmEvent::Leave));

        // Switch target to `next`.
        self.peer = Some(next);
        self.vx = vx.clamp(0, next.w - 1);
        self.vy = vy.clamp(0, next.h - 1);
        self.last_motion_ms = now;
        self.push_action(Action::Send(KvmEvent::Enter {
            x: self.vx,
            y: self.vy,
        }));
        for hid in carry_mods {
            if self.local_keys.contains(&hid) {
                self.mirrored_keys.push(hid);
            } else {
                self.owed_keys.push(hid);
            }
            self.push_action(Action::Send(KvmEvent::Key {
                hid_usage: hid,
                pressed: true,
            }));
        }
    }

    fn mouse_remote(&mut self, now: u64, ev: MouseIn) -> Verdict {
        let Some(p) = self.peer else {
            // Cannot happen (peer_gone leaves Remote), but never trap the user.
            self.return_local(None, false);
            return Verdict::Pass;
        };
        match ev.kind {
            MouseKind::Move => {
                let dx = ev.x - self.park.0;
                let dy = ev.y - self.park.1;
                if dx == 0 && dy == 0 {
                    return Verdict::Swallow;
                }
                let nx = self.vx.saturating_add(dx);
                let ny = self.vy.saturating_add(dy);
                let (cx, cy) = (nx.clamp(0, p.w - 1), ny.clamp(0, p.h - 1));
                if self.owed_buttons == 0 {
                    if p.id != 0 && !self.mesh_hops.is_empty() {
                        let mut out_edges = Vec::with_capacity(2);
                        if nx < 0 {
                            out_edges.push(Edge::Left);
                        } else if nx >= p.w {
                            out_edges.push(Edge::Right);
                        }
                        if ny < 0 {
                            out_edges.push(Edge::Top);
                        } else if ny >= p.h {
                            out_edges.push(Edge::Bottom);
                        }
                        for out_edge in out_edges {
                            let (along, len) = match out_edge {
                                Edge::Left | Edge::Right => (cy, p.h),
                                Edge::Top | Edge::Bottom => (cx, p.w),
                            };
                            if let Some(&hop) = self.mesh_hops.iter().find(|h| {
                                h.from_id == p.id
                                    && h.edge == out_edge
                                    && crate::map::in_segment(
                                        along,
                                        len,
                                        h.from_start_bp,
                                        h.from_end_bp,
                                    )
                            }) {
                                if hop.to_id == 0 {
                                    let back_peer = Peer {
                                        edge: opposite(out_edge),
                                        my_start_bp: hop.to_start_bp,
                                        my_end_bp: hop.to_end_bp,
                                        peer_start_bp: hop.from_start_bp,
                                        peer_end_bp: hop.from_end_bp,
                                        ..p
                                    };
                                    self.return_local(Some((back_peer, cx, cy)), true);
                                    return Verdict::Swallow;
                                } else if let Some(&mp) =
                                    self.mesh_peers.iter().find(|m| m.peer_id == hop.to_id)
                                {
                                    let nw = i32::try_from(mp.width).unwrap_or(i32::MAX).max(1);
                                    let nh = i32::try_from(mp.height).unwrap_or(i32::MAX).max(1);
                                    let (nvx, nvy) = match out_edge {
                                        Edge::Left => (
                                            nw - REMOTE_ENTRY_INSET,
                                            Self::map_coord(
                                                cy,
                                                p.h,
                                                hop.from_start_bp,
                                                hop.from_end_bp,
                                                nh,
                                                hop.to_start_bp,
                                                hop.to_end_bp,
                                            ),
                                        ),
                                        Edge::Right => (
                                            REMOTE_ENTRY_INSET - 1,
                                            Self::map_coord(
                                                cy,
                                                p.h,
                                                hop.from_start_bp,
                                                hop.from_end_bp,
                                                nh,
                                                hop.to_start_bp,
                                                hop.to_end_bp,
                                            ),
                                        ),
                                        Edge::Top => (
                                            Self::map_coord(
                                                cx,
                                                p.w,
                                                hop.from_start_bp,
                                                hop.from_end_bp,
                                                nw,
                                                hop.to_start_bp,
                                                hop.to_end_bp,
                                            ),
                                            nh - REMOTE_ENTRY_INSET,
                                        ),
                                        Edge::Bottom => (
                                            Self::map_coord(
                                                cx,
                                                p.w,
                                                hop.from_start_bp,
                                                hop.from_end_bp,
                                                nw,
                                                hop.to_start_bp,
                                                hop.to_end_bp,
                                            ),
                                            REMOTE_ENTRY_INSET - 1,
                                        ),
                                    };
                                    let next = Peer {
                                        id: mp.peer_id,
                                        edge: out_edge,
                                        w: nw,
                                        h: nh,
                                        absolute: mp.absolute,
                                        my_start_bp: hop.from_start_bp,
                                        my_end_bp: hop.from_end_bp,
                                        peer_start_bp: hop.to_start_bp,
                                        peer_end_bp: hop.to_end_bp,
                                    };
                                    self.hop_remote_peer(now, next, nvx, nvy);
                                    return Verdict::Swallow;
                                }
                            }
                        }
                    } else {
                        let past = match opposite(p.edge) {
                            Edge::Right => nx >= p.w,
                            Edge::Left => nx < 0,
                            Edge::Bottom => ny >= p.h,
                            Edge::Top => ny < 0,
                        };
                        if past {
                            self.return_local(Some((p, cx, cy)), true);
                            return Verdict::Swallow;
                        }
                    }
                }
                self.vx = cx;
                self.vy = cy;
                self.pend_dx = self.pend_dx.saturating_add(dx);
                self.pend_dy = self.pend_dy.saturating_add(dy);
                self.pending = true;
                if now.saturating_sub(self.last_motion_ms) >= MOTION_MIN_INTERVAL_MS {
                    self.flush(now);
                }
                Verdict::Swallow
            }
            MouseKind::Button { button, pressed } => {
                let b = bit(button);
                if !pressed && self.local_buttons & b != 0 {
                    // Went down while Local: its release belongs to Windows.
                    self.local_buttons &= !b;
                    return Verdict::Pass;
                }
                self.flush(now);
                if pressed {
                    self.owed_buttons |= b;
                } else {
                    self.owed_buttons &= !b;
                }
                self.push_action(Action::Send(KvmEvent::Button { button, pressed }));
                Verdict::Swallow
            }
            MouseKind::Wheel { dx_v120, dy_v120 } => {
                self.flush(now);
                self.push_action(Action::Send(KvmEvent::Wheel { dx_v120, dy_v120 }));
                Verdict::Swallow
            }
        }
    }

    /// Send the coalesced motion now.
    fn flush(&mut self, now: u64) {
        if !self.pending {
            return;
        }
        self.pending = false;
        let (dx, dy) = (self.pend_dx, self.pend_dy);
        self.pend_dx = 0;
        self.pend_dy = 0;
        self.last_motion_ms = now;
        if dx != 0 || dy != 0 {
            self.push_action(Action::Send(KvmEvent::Motion {
                dx,
                dy,
                x: self.vx,
                y: self.vy,
            }));
        }
    }

    /// Flush coalesced motion whose interval elapsed (call from a timer while Remote).
    pub fn tick(&mut self, now_ms: u64) {
        if self.mode == Mode::Remote
            && self.pending
            && now_ms.saturating_sub(self.last_motion_ms) >= MOTION_MIN_INTERVAL_MS
        {
            self.flush(now_ms);
        }
    }

    /// Back to Local. `crossing`: the peer and the virtual cursor at the moment of the crossing
    /// (restore just inside the crossing edge at the proportional position); `None` = restore
    /// at the centre. `send_leave`: tell the peer.
    fn return_local(&mut self, crossing: Option<(Peer, i32, i32)>, send_leave: bool) {
        // Order: pending motion, Leave, Restore.
        if self.pending && self.peer.is_some() {
            let (dx, dy) = (self.pend_dx, self.pend_dy);
            if dx != 0 || dy != 0 {
                self.push_action(Action::Send(KvmEvent::Motion {
                    dx,
                    dy,
                    x: self.vx,
                    y: self.vy,
                }));
            }
        }
        self.pending = false;
        self.pend_dx = 0;
        self.pend_dy = 0;
        let mut owed_mods = Vec::new();
        let mut owed_all = Vec::new();
        if send_leave && self.peer.is_some() {
            // Release everything the peer still holds on our behalf, before Leave.
            owed_all = std::mem::take(&mut self.owed_keys);
            let mirrored = std::mem::take(&mut self.mirrored_keys);
            for &hid in mirrored.iter().chain(owed_all.iter()) {
                self.push_action(Action::Send(KvmEvent::Key {
                    hid_usage: hid,
                    pressed: false,
                }));
            }
            for button in [
                Button::Left,
                Button::Right,
                Button::Middle,
                Button::X1,
                Button::X2,
            ] {
                if self.owed_buttons & bit(button) != 0 {
                    self.push_action(Action::Send(KvmEvent::Button {
                        button,
                        pressed: false,
                    }));
                }
            }
            self.owed_buttons = 0;
            self.push_action(Action::Send(KvmEvent::Leave));
            // Win/Meta (0xE3, 0xE7) is never injected back: a later physical release of an
            // injected Win would open the Start menu.
            owed_mods.extend(
                owed_all
                    .iter()
                    .copied()
                    .filter(|&h| is_modifier(h) && h != 0xE3 && h != 0xE7),
            );
        } else {
            self.mirrored_keys.clear();
        }
        if crossing.is_some() {
            // Edge return: Windows must learn the held modifiers so their key-up is meaningful
            // (non-modifier owed keys are dropped; their later key-up passes, harmlessly).
            for hid in owed_mods {
                self.push_action(Action::InjectKey { hid, pressed: true });
                if !self.local_keys.contains(&hid) {
                    self.local_keys.push(hid);
                }
            }
        } else {
            // Hotkey / pause return: the still-held keys must never reach Windows (Alt+Shift
            // would switch the input language).
            for hid in owed_all {
                if !self.swallow_keys.contains(&hid) {
                    self.swallow_keys.push(hid);
                }
            }
        }
        self.mode = Mode::Local;
        self.armed = false;
        self.push_since = None;
        if !self.mesh_hops.is_empty() {
            self.peer = None;
        }
        let d = self.desktop;
        let (x, y) = match crossing {
            Some((p, cx, cy)) => {
                let ry = d.top
                    + Self::map_coord(
                        cy,
                        p.h,
                        p.peer_start_bp,
                        p.peer_end_bp,
                        d.height(),
                        p.my_start_bp,
                        p.my_end_bp,
                    );
                let rx = d.left
                    + Self::map_coord(
                        cx,
                        p.w,
                        p.peer_start_bp,
                        p.peer_end_bp,
                        d.width(),
                        p.my_start_bp,
                        p.my_end_bp,
                    );
                match p.edge {
                    Edge::Left => (d.left + LOCAL_RESTORE_INSET, ry),
                    Edge::Right => (d.right - 1 - LOCAL_RESTORE_INSET, ry),
                    Edge::Top => (rx, d.top + LOCAL_RESTORE_INSET),
                    Edge::Bottom => (rx, d.bottom - 1 - LOCAL_RESTORE_INSET),
                }
            }
            None => d.centre(),
        };
        self.push_action(Action::Restore { x, y });
    }

    fn mods_satisfied(&self) -> bool {
        let m = self.cfg.release_mods;
        let ok = |flag: Mods, mask: u8| !m.contains(flag) || self.mods_down & mask != 0;
        ok(Mods::CTRL, 0x11) && ok(Mods::SHIFT, 0x22) && ok(Mods::ALT, 0x44) && ok(Mods::META, 0x88)
    }

    /// A key-down of a key some list says is still held is normally an auto-repeat. Windows
    /// repeats within ~1 s of the previous down, so a down after [`STALE_REPEAT_MS`] (or with no
    /// recorded down) means the key-up was lost: drop the entry (releasing the peer if it was
    /// told) so the press is handled as a fresh one. Records this down's time.
    fn heal_stale_press(&mut self, now: u64, hid: u16) {
        let slot = self.last_down.iter().position(|&(h, _)| h == hid);
        let prev = slot.map(|i| self.last_down[i].1);
        match slot {
            Some(i) => self.last_down[i].1 = now,
            None => self.last_down.push((hid, now)),
        }
        let listed = self.local_keys.contains(&hid)
            || self.owed_keys.contains(&hid)
            || self.swallow_keys.contains(&hid);
        let fresh = prev.is_some_and(|t| now.saturating_sub(t) <= STALE_REPEAT_MS);
        if !listed || fresh {
            return;
        }
        let peer_held = self.owed_keys.contains(&hid) || self.mirrored_keys.contains(&hid);
        self.local_keys.retain(|&k| k != hid);
        self.owed_keys.retain(|&k| k != hid);
        self.swallow_keys.retain(|&k| k != hid);
        self.mirrored_keys.retain(|&k| k != hid);
        self.stale_keys_dropped += 1;
        if peer_held && self.peer.is_some() {
            if self.mode == Mode::Remote {
                self.flush(now);
            }
            self.push_action(Action::Send(KvmEvent::Key {
                hid_usage: hid,
                pressed: false,
            }));
        }
    }

    /// Remote, before a non-modifier key-down: make the peer's held modifiers (owed + mirrored)
    /// equal the physical `mods_down`.
    fn reconcile_mods(&mut self) {
        for hid in 0xE0u16..=0xE7 {
            let down = self.mods_down & (1u8 << (hid - 0xE0)) != 0;
            let peer_has = self.owed_keys.contains(&hid) || self.mirrored_keys.contains(&hid);
            if down == peer_has {
                continue;
            }
            if down {
                // Its key-up will now release the peer once and be swallowed (owed key).
                self.local_keys.retain(|&k| k != hid);
                self.swallow_keys.retain(|&k| k != hid);
                self.owed_keys.push(hid);
            } else {
                self.owed_keys.retain(|&k| k != hid);
                // A mirrored key stays in `local_keys`: Windows saw its down, so its up Passes.
                self.mirrored_keys.retain(|&k| k != hid);
            }
            self.mods_resynced += 1;
            self.push_action(Action::Send(KvmEvent::Key {
                hid_usage: hid,
                pressed: down,
            }));
        }
    }

    /// Handle one key event.
    pub fn key(&mut self, now_ms: u64, ev: KeyIn) -> Verdict {
        if ev.injected {
            return Verdict::Pass;
        }
        if (0xE0..=0xE7).contains(&ev.hid) {
            let b = 1u8 << (ev.hid - 0xE0);
            if ev.pressed {
                self.mods_down |= b;
            } else {
                self.mods_down &= !b;
            }
        }
        let remote = self.mode == Mode::Remote;
        if ev.hid == 0 {
            return if remote {
                Verdict::Swallow
            } else {
                Verdict::Pass
            };
        }
        if ev.pressed {
            self.heal_stale_press(now_ms, ev.hid);
            if self.swallow_keys.contains(&ev.hid) {
                // Auto-repeat of End / hotkey modifiers consumed by a hotkey return.
                return Verdict::Swallow;
            }
            if !remote {
                if self.owed_keys.contains(&ev.hid) {
                    // Link-loss leftover (the peer never saw it release): never also a local key.
                    return Verdict::Swallow;
                }
                if !self.local_keys.contains(&ev.hid) {
                    self.local_keys.push(ev.hid);
                }
                return Verdict::Pass;
            }
            if ev.hid == HID_END && self.mods_satisfied() {
                if !self.swallow_keys.contains(&ev.hid) {
                    self.swallow_keys.push(ev.hid);
                }
                self.return_local(None, true);
                return Verdict::Swallow;
            }
            if self.local_keys.contains(&ev.hid) || self.owed_keys.contains(&ev.hid) {
                // Auto-repeat of a key we already know (held since Local, or already forwarded).
                return Verdict::Swallow;
            }
            self.flush(now_ms);
            if !is_modifier(ev.hid) {
                self.reconcile_mods();
            }
            self.owed_keys.push(ev.hid);
            self.push_action(Action::Send(KvmEvent::Key {
                hid_usage: ev.hid,
                pressed: true,
            }));
            return Verdict::Swallow;
        }
        // Key-up.
        if let Some(i) = self.owed_keys.iter().position(|&k| k == ev.hid) {
            self.owed_keys.remove(i);
            if self.peer.is_some() {
                if remote {
                    self.flush(now_ms);
                }
                self.push_action(Action::Send(KvmEvent::Key {
                    hid_usage: ev.hid,
                    pressed: false,
                }));
            }
            Verdict::Swallow
        } else if let Some(i) = self.swallow_keys.iter().position(|&k| k == ev.hid) {
            self.swallow_keys.remove(i);
            Verdict::Swallow
        } else if let Some(i) = self.mirrored_keys.iter().position(|&k| k == ev.hid) {
            // Held since Local, announced to the peer at entry: release both sides.
            self.mirrored_keys.remove(i);
            self.local_keys.retain(|&k| k != ev.hid);
            if self.peer.is_some() {
                self.flush(now_ms);
                self.push_action(Action::Send(KvmEvent::Key {
                    hid_usage: ev.hid,
                    pressed: false,
                }));
            }
            Verdict::Pass
        } else if let Some(i) = self.local_keys.iter().position(|&k| k == ev.hid) {
            self.local_keys.remove(i);
            Verdict::Pass
        } else if remote {
            Verdict::Swallow
        } else {
            Verdict::Pass
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: Rect = Rect {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1440,
    };

    fn kvm() -> Kvm {
        let mut k = Kvm::new(
            KvmConfig {
                release_mods: Mods::META | Mods::SHIFT | Mods::ALT,
            },
            D,
        );
        // Peer on the left, 1920x1080.
        k.peer_ready(Edge::Left, 1920, 1080, true);
        k
    }

    fn mv(x: i32, y: i32) -> MouseIn {
        MouseIn {
            x,
            y,
            injected: false,
            kind: MouseKind::Move,
        }
    }
    fn btn(b: Button, pressed: bool) -> MouseIn {
        MouseIn {
            x: 0,
            y: 0,
            injected: false,
            kind: MouseKind::Button { button: b, pressed },
        }
    }
    fn key(hid: u16, pressed: bool) -> KeyIn {
        KeyIn {
            hid,
            pressed,
            injected: false,
        }
    }

    /// Enter Remote through the left edge at y = 720.
    fn remote() -> Kvm {
        let mut k = kvm();
        assert_eq!(k.mouse(0, mv(0, 720)), Verdict::Swallow);
        assert!(k.is_remote());
        k.take_actions();
        k
    }

    /// A relative move of (dx, dy) as the hook sees it while parked.
    fn rel(k: &Kvm, dx: i32, dy: i32) -> MouseIn {
        let (px, py) = k.park_point();
        mv(px + dx, py + dy)
    }

    #[test]
    fn no_crossing_while_paused_and_resumes_after_clear() {
        let mut k = kvm();
        k.set_pause(PauseReason::OtherKvm, true);
        assert!(k.is_paused());
        assert_eq!(k.pause_reasons(), vec![PauseReason::OtherKvm]);
        assert_eq!(k.mouse(0, mv(0, 700)), Verdict::Pass);
        assert!(!k.is_remote());
        assert!(k.take_actions().is_empty());
        // Two reasons: still paused until both clear.
        k.set_pause(PauseReason::CursorCaptured, true);
        k.set_pause(PauseReason::OtherKvm, false);
        assert_eq!(k.mouse(1, mv(0, 700)), Verdict::Pass);
        assert!(!k.is_remote());
        k.set_pause(PauseReason::CursorCaptured, false);
        assert!(!k.is_paused());
        k.mouse(2, mv(100, 700));
        assert_eq!(k.mouse(3, mv(0, 700)), Verdict::Swallow);
        assert!(k.is_remote());
    }

    #[test]
    fn pause_in_remote_returns_like_the_release_hotkey() {
        let mut k = kvm();
        k.mouse(0, mv(0, 700));
        assert!(k.is_remote());
        k.take_actions();
        k.set_pause(PauseReason::OtherKvm, true);
        assert!(!k.is_remote());
        let (cx, cy) = D.centre();
        assert_eq!(
            k.take_actions(),
            vec![
                Action::Send(KvmEvent::Leave),
                Action::Restore { x: cx, y: cy }
            ]
        );
        // Clearing is silent and does not re-enter by itself.
        k.set_pause(PauseReason::OtherKvm, false);
        assert!(!k.is_remote());
        assert!(k.take_actions().is_empty());
    }

    #[test]
    fn captured_mouse_refuses_the_crossing_and_counts() {
        let mut k = kvm();
        assert_eq!(k.mouse_checked(0, mv(0, 700), || true), Verdict::Pass);
        assert!(!k.is_remote());
        assert_eq!(k.capture_refusals(), 1);
        // Not asked away from the edge.
        assert_eq!(
            k.mouse_checked(1, mv(100, 700), || panic!("not at a crossing")),
            Verdict::Pass
        );
        // Released: the next push crosses.
        assert_eq!(k.mouse_checked(2, mv(0, 700), || false), Verdict::Swallow);
        assert!(k.is_remote());
        assert_eq!(k.capture_refusals(), 1);
    }

    #[test]
    fn local_events_pass_and_nothing_is_sent() {
        let mut k = kvm();
        assert_eq!(k.mouse(0, mv(1000, 700)), Verdict::Pass);
        assert_eq!(k.key(0, key(0x04, true)), Verdict::Pass);
        assert_eq!(k.key(0, key(0x04, false)), Verdict::Pass);
        assert_eq!(k.mouse(0, btn(Button::Left, true)), Verdict::Pass);
        assert_eq!(k.mouse(0, btn(Button::Left, false)), Verdict::Pass);
        assert!(k.take_actions().is_empty());
        assert!(!k.is_remote());
    }

    #[test]
    fn pushing_through_the_peer_edge_enters_remote() {
        let mut k = kvm();
        assert_eq!(k.mouse(5, mv(0, 720)), Verdict::Swallow);
        assert!(k.is_remote());
        // y = 720 of 1440 -> proportional on 1080: about the middle; x just inside the right edge.
        let a = k.take_actions();
        assert_eq!(a.len(), 2);
        match a[0] {
            Action::Send(KvmEvent::Enter { x, y }) => {
                assert_eq!(x, 1920 - 2);
                assert!((538..=541).contains(&y), "y = {y}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(a[1], Action::Park { x: 1280, y: 720 });
    }

    #[test]
    fn entry_y_maps_proportionally_at_the_corners() {
        let mut k = kvm();
        k.mouse(0, mv(0, 0));
        match k.take_actions()[0] {
            Action::Send(KvmEvent::Enter { y, .. }) => assert_eq!(y, 0),
            other => panic!("{other:?}"),
        }
        let mut k = kvm();
        k.mouse(0, mv(0, 1439));
        match k.take_actions()[0] {
            Action::Send(KvmEvent::Enter { y, .. }) => assert_eq!(y, 1079),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn peer_on_the_right_enters_at_x_1() {
        let mut k = Kvm::new(
            KvmConfig {
                release_mods: Mods::CTRL,
            },
            D,
        );
        k.peer_ready(Edge::Right, 1920, 1080, false);
        assert_eq!(k.mouse(0, mv(2000, 100)), Verdict::Pass);
        assert_eq!(k.mouse(0, mv(2559, 100)), Verdict::Swallow);
        match k.take_actions()[0] {
            Action::Send(KvmEvent::Enter { x, .. }) => assert_eq!(x, 1),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn no_crossing_without_a_ready_peer() {
        let mut k = Kvm::new(
            KvmConfig {
                release_mods: Mods::CTRL,
            },
            D,
        );
        assert_eq!(k.mouse(0, mv(0, 100)), Verdict::Pass);
        k.peer_ready(Edge::Left, 1920, 1080, true);
        k.peer_ready(Edge::Left, 0, 0, false); // withdrawn
        assert_eq!(k.mouse(0, mv(0, 100)), Verdict::Pass);
        assert!(!k.peer_is_ready());
        assert!(k.take_actions().is_empty());
    }

    #[test]
    fn no_crossing_while_a_button_is_held() {
        let mut k = kvm();
        assert_eq!(k.mouse(0, btn(Button::Left, true)), Verdict::Pass);
        assert_eq!(k.mouse(0, mv(0, 100)), Verdict::Pass);
        assert!(!k.is_remote());
        assert_eq!(k.mouse(0, btn(Button::Left, false)), Verdict::Pass);
        assert_eq!(k.mouse(0, mv(0, 100)), Verdict::Swallow);
        assert!(k.is_remote());
    }

    #[test]
    fn crossing_against_a_wrong_edge_does_nothing() {
        let mut k = kvm();
        assert_eq!(k.mouse(0, mv(2559, 100)), Verdict::Pass);
        assert_eq!(k.mouse(0, mv(1000, 0)), Verdict::Pass);
        assert_eq!(k.mouse(0, mv(1000, 1439)), Verdict::Pass);
        assert!(!k.is_remote());
    }

    #[test]
    fn injected_events_are_never_handled() {
        let mut k = kvm();
        let mut m = mv(0, 100);
        m.injected = true;
        assert_eq!(k.mouse(0, m), Verdict::Pass);
        assert!(!k.is_remote());
        // Also in Remote: passes, produces nothing, changes nothing.
        let mut k = remote();
        let mut m = mv(5, 5);
        m.injected = true;
        assert_eq!(k.mouse(1, m), Verdict::Pass);
        let mut b = btn(Button::Left, true);
        b.injected = true;
        assert_eq!(k.mouse(1, b), Verdict::Pass);
        let ki = KeyIn {
            hid: 0x04,
            pressed: true,
            injected: true,
        };
        assert_eq!(k.key(1, ki), Verdict::Pass);
        assert!(k.take_actions().is_empty());
        assert!(k.is_remote());
        // An injected End with the hotkey held does not release.
        k.key(2, key(0xE3, true));
        k.key(2, key(0xE1, true));
        k.key(2, key(0xE2, true));
        k.take_actions();
        let ki = KeyIn {
            hid: HID_END,
            pressed: true,
            injected: true,
        };
        assert_eq!(k.key(3, ki), Verdict::Pass);
        assert!(k.is_remote());
    }

    #[test]
    fn remote_motion_accumulates_and_swallows() {
        let mut k = remote();
        let (vx0, vy0) = k.virtual_cursor();
        let m = rel(&k, -10, 5);
        assert_eq!(k.mouse(10, m), Verdict::Swallow);
        assert_eq!(k.virtual_cursor(), (vx0 - 10, vy0 + 5));
        assert_eq!(
            k.take_actions(),
            vec![Action::Send(KvmEvent::Motion {
                dx: -10,
                dy: 5,
                x: vx0 - 10,
                y: vy0 + 5
            })]
        );
        // The park-point echo itself (delta 0) is swallowed silently.
        let m = rel(&k, 0, 0);
        assert_eq!(k.mouse(20, m), Verdict::Swallow);
        assert!(k.take_actions().is_empty());
    }

    #[test]
    fn motion_is_coalesced_to_the_rate_limit() {
        let mut k = remote(); // last_motion_ms = 0
        let m = rel(&k, -1, 0);
        k.mouse(1, m);
        let m = rel(&k, -2, 1);
        k.mouse(2, m);
        let m = rel(&k, -3, 0);
        k.mouse(3, m);
        assert!(k.take_actions().is_empty(), "inside the 4 ms window");
        k.tick(3);
        assert!(k.take_actions().is_empty());
        let (vx, vy) = k.virtual_cursor();
        k.tick(4);
        assert_eq!(
            k.take_actions(),
            vec![Action::Send(KvmEvent::Motion {
                dx: -6,
                dy: 1,
                x: vx,
                y: vy
            })]
        );
        // Rate ceiling: a long burst of 1 ms events yields at most 250/s.
        let mut sent = 0;
        let mut t = 4;
        for _ in 0..1000 {
            t += 1;
            let m = rel(&k, -1, 0);
            k.mouse(t, m);
            sent += k.take_actions().len();
        }
        assert!(sent <= 1000 / 4 + 1, "sent {sent}");
        assert!(sent >= 1000 / 4 - 2, "sent {sent}");
    }

    #[test]
    fn other_events_flush_pending_motion_first() {
        let mut k = remote();
        let m = rel(&k, -4, 0);
        k.mouse(1, m); // pending
        assert_eq!(k.key(2, key(0x04, true)), Verdict::Swallow);
        let a = k.take_actions();
        assert_eq!(a.len(), 2);
        assert!(matches!(
            a[0],
            Action::Send(KvmEvent::Motion { dx: -4, .. })
        ));
        assert_eq!(
            a[1],
            Action::Send(KvmEvent::Key {
                hid_usage: 0x04,
                pressed: true
            })
        );
    }

    #[test]
    fn virtual_cursor_is_clamped_to_the_peer_bounds() {
        let mut k = remote();
        let m = rel(&k, -5000, 5000);
        k.mouse(10, m);
        assert_eq!(k.virtual_cursor(), (0, 1079));
        assert!(k.is_remote());
    }

    #[test]
    fn pushing_past_the_facing_edge_returns_return_local() {
        let mut k = remote();
        // Virtual cursor starts at x = 1918; move +5 -> 1923 >= 1920: past the right edge.
        let m = rel(&k, 5, 0);
        assert_eq!(k.mouse(10, m), Verdict::Swallow);
        assert!(!k.is_remote());
        let a = k.take_actions();
        assert_eq!(a[0], Action::Send(KvmEvent::Leave));
        match a[1] {
            Action::Restore { x, y } => {
                assert_eq!(x, 2); // just inside the left edge
                assert!((718..=722).contains(&y), "y = {y}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(a.len(), 2);
        // Subsequent events pass.
        assert_eq!(k.mouse(11, mv(10, 720)), Verdict::Pass);
    }

    #[test]
    fn leaving_flushes_pending_motion_before_leave() {
        let mut k = remote();
        let m = rel(&k, -1, 0);
        k.mouse(1, m); // pending (inside window)
        let m = rel(&k, 2000, 0);
        k.mouse(2, m);
        let a = k.take_actions();
        assert!(matches!(a[0], Action::Send(KvmEvent::Motion { .. })));
        assert_eq!(a[1], Action::Send(KvmEvent::Leave));
        assert!(matches!(a[2], Action::Restore { .. }));
    }

    #[test]
    fn no_return_while_a_remote_button_is_held() {
        let mut k = remote();
        assert_eq!(k.mouse(1, btn(Button::Left, true)), Verdict::Swallow);
        let m = rel(&k, 5000, 0);
        k.mouse(2, m);
        assert!(k.is_remote(), "button held: stays remote");
        assert_eq!(k.virtual_cursor().0, 1919);
        assert_eq!(k.mouse(3, btn(Button::Left, false)), Verdict::Swallow);
        let m = rel(&k, 5, 0);
        k.mouse(4, m);
        assert!(!k.is_remote());
    }

    #[test]
    fn no_ping_pong_after_returning() {
        let mut k = remote();
        let m = rel(&k, 5, 0);
        k.mouse(1, m);
        assert!(!k.is_remote());
        k.take_actions();
        // Still hugging the edge: does not cross again.
        assert_eq!(k.mouse(2, mv(0, 720)), Verdict::Pass);
        assert!(!k.is_remote());
        // Move away, then back: crosses.
        assert_eq!(k.mouse(3, mv(40, 720)), Verdict::Pass);
        assert_eq!(k.mouse(4, mv(0, 720)), Verdict::Swallow);
        assert!(k.is_remote());
    }

    #[test]
    fn buttons_and_wheel_are_forwarded_in_remote() {
        let mut k = remote();
        assert_eq!(k.mouse(1, btn(Button::Right, true)), Verdict::Swallow);
        assert_eq!(k.mouse(2, btn(Button::Right, false)), Verdict::Swallow);
        let w = MouseIn {
            x: 0,
            y: 0,
            injected: false,
            kind: MouseKind::Wheel {
                dx_v120: 0,
                dy_v120: 120,
            },
        };
        assert_eq!(k.mouse(3, w), Verdict::Swallow);
        assert_eq!(
            k.take_actions(),
            vec![
                Action::Send(KvmEvent::Button {
                    button: Button::Right,
                    pressed: true
                }),
                Action::Send(KvmEvent::Button {
                    button: Button::Right,
                    pressed: false
                }),
                Action::Send(KvmEvent::Wheel {
                    dx_v120: 0,
                    dy_v120: 120
                }),
            ]
        );
    }

    #[test]
    fn keys_are_forwarded_and_repeats_dropped() {
        let mut k = remote();
        assert_eq!(k.key(1, key(0x04, true)), Verdict::Swallow);
        assert_eq!(k.key(2, key(0x04, true)), Verdict::Swallow); // auto-repeat
        assert_eq!(k.key(3, key(0x04, false)), Verdict::Swallow);
        let a = k.take_actions();
        assert_eq!(a.len(), 2);
        assert_eq!(
            a[1],
            Action::Send(KvmEvent::Key {
                hid_usage: 0x04,
                pressed: false
            })
        );
    }

    #[test]
    fn unknown_keys_are_swallowed_not_forwarded_while_remote() {
        let mut k = remote();
        assert_eq!(k.key(1, key(0, true)), Verdict::Swallow);
        assert_eq!(k.key(1, key(0, false)), Verdict::Swallow);
        assert!(k.take_actions().is_empty());
        let mut k = kvm();
        assert_eq!(k.key(1, key(0, true)), Verdict::Pass);
    }

    #[test]
    fn key_up_of_a_local_key_passes_even_in_remote() {
        let mut k = kvm();
        assert_eq!(k.key(0, key(0xE0, true)), Verdict::Pass); // Ctrl down, Local
        k.mouse(1, mv(0, 720));
        assert!(k.is_remote());
        k.take_actions();
        // Auto-repeat of the held Ctrl while Remote: swallowed, not forwarded.
        assert_eq!(k.key(2, key(0xE0, true)), Verdict::Swallow);
        assert!(k.take_actions().is_empty());
        // Changed: the held Ctrl was mirrored to the peer at entry, so its release is also sent.
        assert_eq!(k.key(3, key(0xE0, false)), Verdict::Pass);
        assert_eq!(k.take_actions(), vec![kd(0xE0, false)]);
    }

    #[test]
    fn key_up_of_a_remote_key_is_released_to_the_peer_on_return_then_passes() {
        // Changed behaviour: the peer is released at the crossing (before Leave), so the later
        // physical key-up is no longer forwarded; it passes to Windows (harmless).
        let mut k = remote();
        k.key(1, key(0x05, true)); // B down in Remote
        k.take_actions();
        let m = rel(&k, 5000, 0);
        k.mouse(2, m); // back to Local
        assert!(!k.is_remote());
        let a = k.take_actions();
        assert_eq!(
            a[..2],
            [
                Action::Send(KvmEvent::Key {
                    hid_usage: 0x05,
                    pressed: false
                }),
                Action::Send(KvmEvent::Leave)
            ]
        );
        assert!(!a.iter().any(|x| matches!(x, Action::InjectKey { .. })));
        assert_eq!(k.key(3, key(0x05, false)), Verdict::Pass);
        assert!(k.take_actions().is_empty());
        // And a fresh down in Local passes again.
        assert_eq!(k.key(4, key(0x05, true)), Verdict::Pass);
        assert_eq!(k.key(5, key(0x05, false)), Verdict::Pass);
    }

    /// Physical key state for the probe.
    struct Held(Vec<u16>);
    impl Probe for Held {
        fn captured(&mut self) -> bool {
            false
        }
        fn key_down(&mut self, hid: u16) -> Option<bool> {
            Some(self.0.contains(&hid))
        }
    }

    fn kd(hid: u16, pressed: bool) -> Action {
        Action::Send(KvmEvent::Key {
            hid_usage: hid,
            pressed,
        })
    }

    #[test]
    fn stale_local_shift_is_re_pressed_to_the_peer_before_the_next_key() {
        let mut k = remote();
        k.local_keys.push(0xE1); // key-up never seen, no recorded down
        assert_eq!(k.key(3000, key(0xE1, true)), Verdict::Swallow);
        assert_eq!(k.key(3010, key(0x04, true)), Verdict::Swallow);
        assert_eq!(k.take_actions(), vec![kd(0xE1, true), kd(0x04, true)]);
        assert_eq!(k.stale_keys_dropped(), 1);
        assert!(k.local_keys.is_empty() && k.owed_keys == vec![0xE1, 0x04]);
        // Its release goes to the peer exactly once.
        assert_eq!(k.key(3020, key(0xE1, false)), Verdict::Swallow);
        assert_eq!(k.take_actions(), vec![kd(0xE1, false)]);
    }

    #[test]
    fn stale_mirrored_shift_is_released_then_re_pressed() {
        let mut k = kvm();
        assert_eq!(k.key(0, key(0xE1, true)), Verdict::Pass); // Shift held in Local
        k.mouse(1, mv(0, 720));
        assert_eq!(k.mirrored_keys, vec![0xE1]);
        k.take_actions();
        // Shift's key-up was lost; a real press 5 s later.
        assert_eq!(k.key(5000, key(0xE1, true)), Verdict::Swallow);
        assert_eq!(k.take_actions(), vec![kd(0xE1, false), kd(0xE1, true)]);
        assert!(k.mirrored_keys.is_empty() && k.local_keys.is_empty());
        assert_eq!(k.owed_keys, vec![0xE1]);
    }

    #[test]
    fn stale_swallowed_shift_is_re_pressed_to_the_peer() {
        let mut k = remote();
        k.swallow_keys.push(0xE1);
        assert_eq!(k.key(3000, key(0xE1, true)), Verdict::Swallow);
        assert_eq!(k.key(3010, key(0x04, true)), Verdict::Swallow);
        assert_eq!(k.take_actions(), vec![kd(0xE1, true), kd(0x04, true)]);
        assert_eq!(k.stale_keys_dropped(), 1);
        assert!(k.swallow_keys.is_empty());
        assert_eq!(k.key(3020, key(0xE1, false)), Verdict::Swallow);
        assert_eq!(k.take_actions(), vec![kd(0xE1, false)]);
        assert_eq!(k.key(3030, key(0xE1, false)), Verdict::Swallow);
        assert!(k.take_actions().is_empty());
    }

    #[test]
    fn stale_owed_shift_is_released_then_re_pressed() {
        let mut k = remote();
        k.key(1, key(0xE1, true));
        assert_eq!(k.take_actions(), vec![kd(0xE1, true)]);
        // Key-up lost; pressed again 3 s later, then 'a'.
        assert_eq!(k.key(3001, key(0xE1, true)), Verdict::Swallow);
        assert_eq!(k.key(3010, key(0x04, true)), Verdict::Swallow);
        assert_eq!(
            k.take_actions(),
            vec![kd(0xE1, false), kd(0xE1, true), kd(0x04, true)]
        );
        assert_eq!(k.stale_keys_dropped(), 1);
        assert_eq!(k.owed_keys, vec![0xE1, 0x04]);
        assert_eq!(k.mods_resynced(), 0);
    }

    #[test]
    fn true_auto_repeat_is_still_swallowed_without_sends() {
        let mut k = remote();
        let mut t = 100;
        k.key(t, key(0xE1, true));
        // Initial delay up to 1 s, then fast repeats for several seconds.
        t += 1000;
        while t < 6000 {
            assert_eq!(k.key(t, key(0xE1, true)), Verdict::Swallow);
            t += 30;
        }
        k.key(t, key(0x04, true));
        for _ in 0..50 {
            t += 30;
            assert_eq!(k.key(t, key(0x04, true)), Verdict::Swallow);
        }
        assert_eq!(k.take_actions(), vec![kd(0xE1, true), kd(0x04, true)]);
        assert_eq!(k.stale_keys_dropped(), 0);
        assert_eq!(k.mods_resynced(), 0);
        // Local auto-repeat is unaffected too.
        let mut l = kvm();
        for i in 0..100 {
            assert_eq!(l.key(i * 30, key(0x05, true)), Verdict::Pass);
        }
        assert_eq!(l.local_keys, vec![0x05]);
        assert_eq!(l.stale_keys_dropped(), 0);
    }

    #[test]
    fn reconcile_releases_a_modifier_the_peer_holds_but_is_up() {
        let mut k = remote();
        k.key(1, key(0xE1, true));
        k.take_actions();
        k.mods_down &= !0x02; // physically up (e.g. the key-up went elsewhere)
        assert_eq!(k.key(2, key(0x04, true)), Verdict::Swallow);
        assert_eq!(k.take_actions(), vec![kd(0xE1, false), kd(0x04, true)]);
        assert_eq!(k.owed_keys, vec![0x04]);
        assert_eq!(k.mods_resynced(), 1);
        // A late physical Shift up is just swallowed (Remote, no list holds it).
        assert_eq!(k.key(3, key(0xE1, false)), Verdict::Swallow);
        assert!(k.take_actions().is_empty());
    }

    #[test]
    fn reconcile_presses_a_held_modifier_the_peer_does_not_know() {
        let mut k = remote();
        k.mods_down |= 0x02; // Shift physically down, the peer never told
        assert_eq!(k.key(2, key(0x04, true)), Verdict::Swallow);
        assert_eq!(k.take_actions(), vec![kd(0xE1, true), kd(0x04, true)]);
        assert_eq!(k.mods_resynced(), 1);
        // A modifier key-down itself never triggers a reconcile.
        k.mods_down |= 0x01;
        k.key(3, key(0xE2, true));
        assert_eq!(k.take_actions(), vec![kd(0xE2, true)]);
        assert_eq!(k.mods_resynced(), 1);
        assert_eq!(k.key(4, key(0xE1, false)), Verdict::Swallow);
        assert_eq!(k.take_actions(), vec![kd(0xE1, false)]);
    }

    #[test]
    fn hotkey_return_works_with_stale_hotkey_entries_and_held_modifiers() {
        let mut k = remote();
        for (t, hid) in [(1, 0xE3), (2, 0xE1), (3, 0xE2)] {
            k.key(t, key(hid, true));
        }
        assert_eq!(k.key(4, key(HID_END, true)), Verdict::Swallow);
        assert!(!k.is_remote());
        // All four key-ups are lost; cross again later.
        k.mouse(100, mv(100, 720));
        k.mouse(101, mv(0, 720));
        assert!(k.is_remote());
        k.take_actions();
        for (t, hid) in [(5000, 0xE3), (5001, 0xE1), (5002, 0xE2)] {
            assert_eq!(k.key(t, key(hid, true)), Verdict::Swallow);
        }
        assert_eq!(
            k.take_actions(),
            vec![kd(0xE3, true), kd(0xE1, true), kd(0xE2, true)]
        );
        assert_eq!(k.key(5003, key(HID_END, true)), Verdict::Swallow);
        assert!(!k.is_remote());
        assert_eq!(
            k.take_actions(),
            vec![
                kd(0xE3, false),
                kd(0xE1, false),
                kd(0xE2, false),
                Action::Send(KvmEvent::Leave),
                Action::Restore { x: 1280, y: 720 }
            ]
        );
        assert_eq!(k.stale_keys_dropped(), 4);
        assert_eq!(k.mods_resynced(), 0);
        // The fresh End's repeat and release are swallowed once each.
        assert_eq!(k.key(5033, key(HID_END, true)), Verdict::Swallow);
        assert_eq!(k.key(5040, key(HID_END, false)), Verdict::Swallow);
        assert_eq!(k.key(5050, key(HID_END, false)), Verdict::Pass);
    }

    #[test]
    fn shift_held_across_an_edge_return_is_never_in_two_lists() {
        let mut k = remote();
        assert_eq!(k.key(1, key(0xE1, true)), Verdict::Swallow); // Shift down in Remote
        k.take_actions();
        let m = rel(&k, 5000, 0);
        k.mouse(2, m); // back to Local with Shift held
        assert_eq!(
            k.take_actions(),
            vec![
                kd(0xE1, false),
                Action::Send(KvmEvent::Leave),
                Action::InjectKey {
                    hid: 0xE1,
                    pressed: true
                },
                Action::Restore { x: 2, y: 720 },
            ]
        );
        // Auto-repeat down in Local passes and does not duplicate anything.
        assert_eq!(k.key(3, key(0xE1, true)), Verdict::Pass);
        assert!(k.owed_keys.is_empty());
        assert_eq!(k.local_keys, vec![0xE1]);
        // The physical release passes to Windows (it learnt the key is down via the injection).
        assert_eq!(k.key(4, key(0xE1, false)), Verdict::Pass);
        assert!(k.local_keys.is_empty());
        assert!(k.take_actions().is_empty());
        // A later Shift press in Remote is forwarded, not swallowed as a stale repeat.
        k.mouse(5, mv(40, 720));
        assert_eq!(k.mouse(6, mv(0, 720)), Verdict::Swallow);
        k.take_actions();
        assert_eq!(k.key(7, key(0xE1, true)), Verdict::Swallow);
        assert_eq!(k.take_actions(), vec![kd(0xE1, true)]);
    }

    #[test]
    fn stale_local_key_is_dropped_at_entry() {
        let mut k = kvm();
        assert_eq!(k.key(0, key(0x04, true)), Verdict::Pass); // its up is never seen
        let mut held = Held(vec![]);
        assert_eq!(k.mouse_probed(1, mv(0, 720), &mut held), Verdict::Swallow);
        assert_eq!(k.stale_keys_dropped(), 1);
        assert!(k.local_keys.is_empty());
        k.take_actions();
        // Pressing it in Remote is forwarded.
        assert_eq!(k.key(2, key(0x04, true)), Verdict::Swallow);
        assert_eq!(k.take_actions(), vec![kd(0x04, true)]);
    }

    #[test]
    fn modifier_held_at_entry_is_mirrored_and_released_on_physical_up() {
        let mut k = kvm();
        k.key(0, key(0xE1, true));
        k.key(0, key(0x04, true)); // a non-modifier is not mirrored
        let mut held = Held(vec![0xE1, 0x04]);
        k.mouse_probed(1, mv(0, 720), &mut held);
        let a = k.take_actions();
        assert!(matches!(a[0], Action::Send(KvmEvent::Enter { .. })));
        assert!(matches!(a[1], Action::Park { .. }));
        assert_eq!(a[2..], [kd(0xE1, true)]);
        assert_eq!(k.stale_keys_dropped(), 0);
        // Auto-repeat stays swallowed.
        assert_eq!(k.key(2, key(0xE1, true)), Verdict::Swallow);
        assert!(k.take_actions().is_empty());
        // Physical up: Windows and the peer both see it.
        assert_eq!(k.key(3, key(0xE1, false)), Verdict::Pass);
        assert_eq!(k.take_actions(), vec![kd(0xE1, false)]);
        assert!(k.local_keys == vec![0x04] && k.mirrored_keys.is_empty());
    }

    #[test]
    fn mods_down_is_rebuilt_from_the_probe_at_entry() {
        let mut k = kvm();
        // Win+Shift+Alt physically down although the hook never saw the downs.
        let mut held = Held(vec![0xE3, 0xE1, 0xE2]);
        k.mouse_probed(0, mv(0, 720), &mut held);
        k.take_actions();
        assert_eq!(k.key(1, key(HID_END, true)), Verdict::Swallow);
        assert!(
            !k.is_remote(),
            "hotkey recognised from the probed modifiers"
        );
    }

    #[test]
    fn mirrored_modifier_is_released_to_the_peer_on_return() {
        let mut k = kvm();
        k.key(0, key(0xE0, true));
        let mut held = Held(vec![0xE0]);
        k.mouse_probed(1, mv(0, 720), &mut held);
        k.take_actions();
        let m = rel(&k, 5000, 0);
        k.mouse(2, m);
        let a = k.take_actions();
        assert_eq!(a[..2], [kd(0xE0, false), Action::Send(KvmEvent::Leave)]);
        // Still held locally: its up passes, nothing is sent.
        assert_eq!(k.key(3, key(0xE0, false)), Verdict::Pass);
        assert!(k.take_actions().is_empty());
    }

    #[test]
    fn owed_keys_and_buttons_are_released_to_the_peer_on_return() {
        let mut k = remote();
        k.key(1, key(0xE1, true));
        k.key(2, key(0x04, true));
        k.mouse(3, btn(Button::Left, true));
        k.take_actions();
        k.set_pause(PauseReason::OtherKvm, true); // returns like the hotkey, button held
        let a = k.take_actions();
        assert_eq!(
            a[..5],
            [
                kd(0xE1, false),
                kd(0x04, false),
                Action::Send(KvmEvent::Button {
                    button: Button::Left,
                    pressed: false
                }),
                Action::Send(KvmEvent::Leave),
                Action::Restore { x: 1280, y: 720 },
            ]
        );
        assert!(k.owed_keys.is_empty() && k.owed_buttons == 0);
        // The button-up is now plain Windows business.
        assert_eq!(k.mouse(4, btn(Button::Left, false)), Verdict::Pass);
    }

    #[test]
    fn inject_key_only_for_owed_modifiers_on_an_edge_return() {
        let mut k = remote();
        k.key(1, key(0xE0, true)); // Ctrl
        k.key(2, key(0x04, true)); // A
        k.take_actions();
        let m = rel(&k, 5000, 0);
        k.mouse(3, m);
        let a = k.take_actions();
        let inj: Vec<_> = a
            .iter()
            .filter(|x| matches!(x, Action::InjectKey { .. }))
            .collect();
        assert_eq!(
            inj,
            vec![&Action::InjectKey {
                hid: 0xE0,
                pressed: true
            }]
        );
        assert_eq!(k.local_keys, vec![0xE0]);
        // The non-modifier's up passes harmlessly.
        assert_eq!(k.key(4, key(0x04, false)), Verdict::Pass);
        // Hotkey return injects nothing.
        let mut k = remote();
        k.key(1, key(0xE0, true));
        k.take_actions();
        k.set_pause(PauseReason::CursorCaptured, true);
        assert!(
            !k.take_actions()
                .iter()
                .any(|x| matches!(x, Action::InjectKey { .. }))
        );
    }

    #[test]
    fn edge_return_never_injects_win_keys() {
        let mut k = remote();
        k.key(1, key(0xE3, true)); // left Win
        k.key(2, key(0xE7, true)); // right Win
        k.key(3, key(0xE1, true)); // Shift
        k.take_actions();
        let m = rel(&k, 5000, 0);
        k.mouse(4, m);
        let a = k.take_actions();
        let inj: Vec<_> = a
            .iter()
            .filter(|x| matches!(x, Action::InjectKey { .. }))
            .collect();
        assert_eq!(
            inj,
            vec![&Action::InjectKey {
                hid: 0xE1,
                pressed: true
            }]
        );
        assert_eq!(k.local_keys, vec![0xE1]);
        // The peer is still told to release both Win keys.
        assert!(a.contains(&kd(0xE3, false)) && a.contains(&kd(0xE7, false)));
    }

    #[test]
    fn hotkey_return_swallows_repeats_of_end_and_the_modifiers() {
        let mut k = remote();
        k.key(1, key(0xE3, true));
        k.key(2, key(0xE1, true));
        k.key(3, key(0xE2, true));
        k.take_actions();
        assert_eq!(k.key(4, key(HID_END, true)), Verdict::Swallow);
        assert!(!k.is_remote());
        let a = k.take_actions();
        assert_eq!(
            a[..4],
            [
                kd(0xE3, false),
                kd(0xE1, false),
                kd(0xE2, false),
                Action::Send(KvmEvent::Leave)
            ]
        );
        assert!(!a.iter().any(|x| matches!(x, Action::InjectKey { .. })));
        // Auto-repeats in Local never reach Windows.
        for hid in [HID_END, 0xE3, 0xE1, 0xE2] {
            assert_eq!(k.key(5, key(hid, true)), Verdict::Swallow, "{hid:#x}");
        }
        assert!(k.local_keys.is_empty());
        // Each release is swallowed once, then keys behave normally.
        for hid in [HID_END, 0xE3, 0xE1, 0xE2] {
            assert_eq!(k.key(6, key(hid, false)), Verdict::Swallow);
            assert_eq!(k.key(7, key(hid, true)), Verdict::Pass);
            assert_eq!(k.key(8, key(hid, false)), Verdict::Pass);
        }
    }

    #[test]
    fn key_up_of_a_remote_key_after_link_loss_is_swallowed_only() {
        let mut k = remote();
        k.key(1, key(0x05, true));
        k.take_actions();
        k.link_down();
        k.take_actions();
        assert_eq!(k.key(3, key(0x05, false)), Verdict::Swallow);
        assert!(k.take_actions().is_empty());
        assert_eq!(k.key(4, key(0x05, false)), Verdict::Pass);
    }

    #[test]
    fn button_released_after_returning_is_forwarded() {
        let mut k = remote();
        k.mouse(1, btn(Button::Left, true));
        k.take_actions();
        // Cannot return while held; drop the link instead.
        k.peer_ready(Edge::Left, 1920, 1080, true);
        k.link_down();
        assert!(!k.is_remote());
        k.take_actions();
        k.peer_ready(Edge::Left, 1920, 1080, true);
        assert_eq!(k.mouse(5, btn(Button::Left, false)), Verdict::Swallow);
        assert_eq!(
            k.take_actions(),
            vec![Action::Send(KvmEvent::Button {
                button: Button::Left,
                pressed: false
            })]
        );
    }

    #[test]
    fn release_hotkey_returns_to_local_at_the_centre() {
        let mut k = remote();
        k.key(1, key(0xE3, true)); // Win
        k.key(2, key(0xE1, true)); // Shift
        k.key(3, key(0xE2, true)); // Alt
        k.take_actions();
        assert_eq!(k.key(4, key(HID_END, true)), Verdict::Swallow);
        assert!(!k.is_remote());
        assert_eq!(
            k.take_actions(),
            vec![
                // Changed: the peer is told to release what it still holds, before Leave.
                kd(0xE3, false),
                kd(0xE1, false),
                kd(0xE2, false),
                Action::Send(KvmEvent::Leave),
                Action::Restore { x: 1280, y: 720 }
            ]
        );
        // The End release is swallowed once; the modifiers (down in Remote) too.
        assert_eq!(k.key(5, key(HID_END, false)), Verdict::Swallow);
        assert_eq!(k.key(6, key(HID_END, false)), Verdict::Pass);
    }

    #[test]
    fn end_without_the_modifiers_is_just_a_key() {
        let mut k = remote();
        k.key(1, key(0xE1, true)); // only Shift
        k.take_actions();
        assert_eq!(k.key(2, key(HID_END, true)), Verdict::Swallow);
        assert!(k.is_remote());
        assert_eq!(
            k.take_actions(),
            vec![Action::Send(KvmEvent::Key {
                hid_usage: HID_END,
                pressed: true
            })]
        );
    }

    #[test]
    fn hotkey_accepts_either_side_modifiers() {
        let mut k = remote();
        k.key(1, key(0xE7, true)); // right Win
        k.key(2, key(0xE5, true)); // right Shift
        k.key(3, key(0xE6, true)); // right Alt
        k.take_actions();
        k.key(4, key(HID_END, true));
        assert!(!k.is_remote());
    }

    #[test]
    fn modifier_state_tracks_releases() {
        let mut k = remote();
        k.key(1, key(0xE3, true));
        k.key(2, key(0xE1, true));
        k.key(3, key(0xE2, true));
        k.key(4, key(0xE2, false)); // Alt released
        k.take_actions();
        k.key(5, key(HID_END, true));
        assert!(k.is_remote(), "Alt no longer held");
    }

    #[test]
    fn link_down_returns_immediately_without_leave() {
        let mut k = remote();
        k.link_down();
        assert!(!k.is_remote());
        assert_eq!(k.take_actions(), vec![Action::Restore { x: 1280, y: 720 }]);
        assert!(!k.peer_is_ready());
        assert_eq!(k.mouse(1, mv(0, 100)), Verdict::Pass);
    }

    #[test]
    fn peer_withdrawing_returns_return_local() {
        let mut k = remote();
        k.peer_ready(Edge::Left, 0, 0, false);
        assert!(!k.is_remote());
        assert_eq!(k.take_actions(), vec![Action::Restore { x: 1280, y: 720 }]);
    }

    #[test]
    fn peer_resize_while_remote_clamps_the_cursor() {
        let mut k = remote();
        k.peer_ready(Edge::Left, 800, 600, true);
        assert_eq!(k.virtual_cursor().0, 799);
        assert!(k.virtual_cursor().1 <= 599);
    }

    #[test]
    fn can_cross_again_after_a_link_comes_back() {
        let mut k = remote();
        k.link_down();
        k.take_actions();
        k.peer_ready(Edge::Left, 1920, 1080, true);
        assert_eq!(k.mouse(1, mv(100, 720)), Verdict::Pass); // rearms
        assert_eq!(k.mouse(2, mv(0, 720)), Verdict::Swallow);
        assert!(k.is_remote());
    }

    #[test]
    fn top_and_bottom_peers_work() {
        let mut k = Kvm::new(
            KvmConfig {
                release_mods: Mods::CTRL,
            },
            D,
        );
        k.peer_ready(Edge::Top, 1000, 500, true);
        assert_eq!(k.mouse(0, mv(1280, 0)), Verdict::Swallow);
        match k.take_actions()[0] {
            Action::Send(KvmEvent::Enter { x, y }) => {
                assert!((498..=501).contains(&x), "x = {x}");
                assert_eq!(y, 498);
            }
            other => panic!("{other:?}"),
        }
        // Push down past the peer's bottom edge: back, restored just inside the top edge.
        let m = rel(&k, 0, 100);
        assert_eq!(k.mouse(5, m), Verdict::Swallow);
        assert!(!k.is_remote());
        let a = k.take_actions();
        assert_eq!(a[0], Action::Send(KvmEvent::Leave));
        match a[1] {
            Action::Restore { y, .. } => assert_eq!(y, 2),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn scale_maps_ends_and_middle() {
        assert_eq!(scale(0, 1440, 1080), 0);
        assert_eq!(scale(1439, 1440, 1080), 1079);
        assert_eq!(scale(-5, 1440, 1080), 0);
        assert_eq!(scale(5000, 1440, 1080), 1079);
        assert_eq!(scale(10, 1, 1080), 0);
    }

    #[test]
    fn l_shape_four_machines_mesh_traversal_jump_and_unplug() {
        // 4 machines in an L-shape:
        //   [Peer 3]
        //   [Peer 2] [Peer 1] [Local (0)]
        let mut k = Kvm::new(
            KvmConfig {
                release_mods: Mods::META | Mods::SHIFT | Mods::ALT,
            },
            Rect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
        );
        let peers = vec![
            MeshPeer {
                peer_id: 1,
                width: 1920,
                height: 1080,
                absolute: true,
            },
            MeshPeer {
                peer_id: 2,
                width: 1920,
                height: 1080,
                absolute: true,
            },
            MeshPeer {
                peer_id: 3,
                width: 1920,
                height: 1080,
                absolute: true,
            },
        ];
        let full = |from_id, edge, to_id| MeshHop {
            from_id,
            edge,
            from_start_bp: 0,
            from_end_bp: 10_000,
            to_id,
            to_start_bp: 0,
            to_end_bp: 10_000,
        };
        let hops = vec![
            full(0, Edge::Left, 1),
            full(1, Edge::Right, 0),
            full(1, Edge::Left, 2),
            full(2, Edge::Right, 1),
            full(2, Edge::Top, 3),
            full(3, Edge::Bottom, 2),
        ];
        k.set_mesh(peers.clone(), hops.clone());

        // 1. Push left from Local -> enters Peer 1!
        assert_eq!(k.mouse(10, mv(0, 540)), Verdict::Swallow);
        assert_eq!(k.active_peer_id(), Some(1));
        let acts = k.take_targeted_actions();
        assert!(matches!(
            acts[0],
            (Some(1), Action::Send(KvmEvent::Enter { .. }))
        ));

        // 2. Push across Peer 1 into Peer 2!
        let m = rel(&k, -1930, 0);
        assert_eq!(k.mouse(20, m), Verdict::Swallow);
        assert_eq!(k.active_peer_id(), Some(2));
        let acts = k.take_targeted_actions();
        assert!(acts.contains(&(Some(1), Action::Send(KvmEvent::Leave))));
        assert!(
            acts.iter()
                .any(|a| matches!(a, (Some(2), Action::Send(KvmEvent::Enter { .. }))))
        );

        // 3. Push up from Peer 2 into Peer 3 (the top of the L)!
        let m = rel(&k, 0, -600);
        assert_eq!(k.mouse(30, m), Verdict::Swallow);
        assert_eq!(k.active_peer_id(), Some(3));
        k.take_targeted_actions();

        // 4. Unplugging Peer 3 mid-session never strands the pointer: returns Local cleanly!
        k.set_mesh(peers[..2].to_vec(), hops);
        assert!(!k.is_remote());
        assert_eq!(k.active_peer_id(), None);
        k.take_targeted_actions();

        // 5. Jump hotkey directly to Peer 2, then panic_release brings it straight home!
        assert!(k.jump_to_peer(40, 2, &mut CaptureOnly(Some(|| false))));
        assert_eq!(k.active_peer_id(), Some(2));
        k.take_targeted_actions();
        k.panic_release();
        assert!(!k.is_remote());
        assert_eq!(k.active_peer_id(), None);
    }

    #[test]
    fn dead_corners_and_crossing_delay_prevent_accidental_leave() {
        let mut k = kvm();
        k.set_tuning(KvmTuning {
            dead_corners_px: 32,
            crossing_delay_ms: 50,
        });
        // Corner (0, 10) is inside dead_corners_px -> never crosses.
        assert_eq!(k.mouse(0, mv(0, 10)), Verdict::Pass);
        assert!(!k.is_remote());
        // Middle (0, 720) starts push timer at t=100; t=130 (< 50 ms) still Local; t=155 crosses!
        assert_eq!(k.mouse(100, mv(0, 720)), Verdict::Pass);
        assert!(!k.is_remote());
        assert_eq!(k.mouse(130, mv(0, 720)), Verdict::Pass);
        assert!(!k.is_remote());
        assert_eq!(k.mouse(155, mv(0, 720)), Verdict::Swallow);
        assert!(k.is_remote());
    }
}
