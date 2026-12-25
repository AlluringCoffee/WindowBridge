//! Desk mode (P1, "dummy-proof setup"): `agent --config-dir DIR` keeps this computer's paired
//! computers in `DIR/desk.toml` ([`file`]), finds computers on the LAN ([`discovery`]) and pairs
//! them by a 6-digit PIN ([`pairing`]). Testbed mode (`--testbed`) is unchanged.
//!
//! The running agent installs one [`Desk`] ([`install`]); the session code reports its live
//! connections to it ([`track`]) so a forgotten computer can be disconnected and a side change
//! can be told to the peer ([`wb_proto::Control::DeskPlacement`]).

pub mod discovery;
pub mod file;
pub mod pairing;

use crate::common::Layout;
use crate::control::{Incoming, Request};
use anyhow::Result;
use discovery::{Event, Mdns, Outcome, Table};
use file::{DeskFile, Member, Side, clean_name, device_id_of};
use pairing::{MeInfo, PairWindow, PeerInfo};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use wb_net::{Identity, PairConn, PairGate, PinSet};
use wb_proto::{Control, DESK_MINOR, MAP_MINOR, PROTO_MAJOR, PROTO_MINOR};

/// A PIN (or other secret) in a control request: never printed by `Debug`, wiped on drop.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

/// Close code of a connection to a computer that was just forgotten.
const CLOSE_FORGOTTEN: u32 = 0x30;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Below the control endpoint's 30 s reply limit (with [`CONNECT_TIMEOUT`]).
const JOIN_TIMEOUT: Duration = Duration::from_secs(22);

pub type Sender = Arc<dyn Fn(Control) -> bool + Send + Sync>;

/// One live QUIC connection to a member.
struct Link {
    fp: String,
    conn: quinn::Connection,
    minor: Option<u16>,
    send: Option<Sender>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MdnsState {
    Off,
    Ok,
    Unavailable,
}

pub struct Desk {
    dir: PathBuf,
    file: Mutex<DeskFile>,
    pins: PinSet,
    gate: PairGate,
    window: Mutex<PairWindow>,
    table: Mutex<Table>,
    mdns: Mutex<Option<Mdns>>,
    mdns_state: Mutex<MdnsState>,
    id: Arc<Identity>,
    fp: String,
    links: Mutex<HashMap<usize, Link>>,
    changed: tokio::sync::watch::Sender<u64>,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
    joining: AtomicBool,
    /// This desk is the agent's ([`install`]): its name is the one `Hello` carries.
    global: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn ok(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.insert("ok".into(), true.into());
    }
    v
}

/// `{"ok": false, "code": ..., "error": ...}`.
pub fn err(code: &str, sentence: impl Into<String>) -> Value {
    json!({"ok": false, "code": code, "error": sentence.into()})
}

pub fn this_os() -> &'static str {
    if cfg!(windows) { "windows" } else { "linux" }
}

impl Desk {
    /// Load `dir/desk.toml`, creating it on first run (name = this computer's host name).
    pub fn open(dir: &Path, id: Arc<Identity>) -> Result<Arc<Desk>> {
        Self::open_with_clock(dir, id, Box::new(Instant::now))
    }

    pub fn open_with_clock(
        dir: &Path,
        id: Arc<Identity>,
        clock: Box<dyn Fn() -> Instant + Send + Sync>,
    ) -> Result<Arc<Desk>> {
        let fp = id.fingerprint();
        let my_id = device_id_of(&fp);
        let f = match file::load(dir)? {
            Some(mut f) => {
                if f.me.device_id != my_id {
                    warn!(
                        "desk.toml belongs to another identity; updating this computer's device id"
                    );
                    f.me.device_id = my_id.clone();
                    file::save(dir, &f)?;
                }
                f
            }
            None => {
                let mut name = clean_name(&crate::common::device_name());
                if name.is_empty() {
                    name = "computer".into();
                }
                let f = DeskFile::new(my_id.clone(), name);
                file::save(dir, &f)?;
                info!(dir = %dir.display(), "desk.toml created");
                f
            }
        };
        let pins = PinSet::new(f.pinned());
        let (changed, _) = tokio::sync::watch::channel(0u64);
        Ok(Arc::new(Desk {
            dir: dir.to_path_buf(),
            file: Mutex::new(f),
            pins,
            gate: PairGate::default(),
            window: Mutex::new(PairWindow::default()),
            table: Mutex::new(Table::new(&my_id)),
            mdns: Mutex::new(None),
            mdns_state: Mutex::new(MdnsState::Off),
            id,
            fp,
            links: Mutex::new(HashMap::new()),
            changed,
            clock,
            joining: AtomicBool::new(false),
            global: AtomicBool::new(false),
        }))
    }

    #[cfg(test)]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn pins(&self) -> PinSet {
        self.pins.clone()
    }

    pub fn gate(&self) -> PairGate {
        self.gate.clone()
    }

    #[cfg(test)]
    pub fn identity(&self) -> Arc<Identity> {
        self.id.clone()
    }

    pub fn quic_port(&self) -> u16 {
        lock(&self.file).quic_port
    }

    pub fn name(&self) -> String {
        lock(&self.file).me.name.clone()
    }

    pub fn layout(&self) -> Layout {
        lock(&self.file).layout()
    }

    pub fn members(&self) -> Vec<Member> {
        lock(&self.file).members.clone()
    }

    pub fn desk_file(&self) -> DeskFile {
        lock(&self.file).clone()
    }

    /// Bumped on every change of the member list, a side or an address.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn bump(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    /// Apply `edit` to a copy, write it atomically, then make it current.
    fn edit<R>(&self, edit: impl FnOnce(&mut DeskFile) -> R) -> Result<R> {
        let mut f = lock(&self.file);
        let mut next = f.clone();
        let r = edit(&mut next);
        file::save(&self.dir, &next)?;
        *f = next;
        Ok(r)
    }

    fn me_info(&self) -> MeInfo {
        let f = lock(&self.file);
        MeInfo {
            device_id: f.me.device_id.clone(),
            name: f.me.name.clone(),
            os: this_os().into(),
            quic_port: f.quic_port,
            fp: self.fp.clone(),
        }
    }

    fn advert(&self) -> discovery::Advert {
        let m = self.me_info();
        discovery::Advert {
            device_id: m.device_id,
            name: m.name,
            os: m.os,
            pm: format!("{PROTO_MAJOR}.{PROTO_MINOR}"),
            fp: m.fp,
            port: m.quic_port,
        }
    }

    /// Open/close the TLS gate for unpinned joiners to match the pairing window.
    pub fn refresh_gate(&self) {
        let admit = lock(&self.window).admits(self.now());
        self.gate.set(admit);
    }

    /// Background work of a running agent: the gate follows window expiry; mDNS starts.
    pub fn start_background(self: &Arc<Self>, rt: &tokio::runtime::Handle) {
        let w = Arc::downgrade(self);
        rt.spawn(async move {
            let mut t = tokio::time::interval(Duration::from_millis(500));
            loop {
                t.tick().await;
                match w.upgrade() {
                    Some(d) => d.refresh_gate(),
                    None => return,
                }
            }
        });
        self.start_mdns();
    }

    fn start_mdns(self: &Arc<Self>) {
        let w = Arc::downgrade(self);
        let res = Mdns::start(&self.advert(), move |ev| {
            if let Some(d) = w.upgrade() {
                d.on_mdns(ev);
            }
        });
        match res {
            Ok(m) => {
                *lock(&self.mdns) = Some(m);
                *lock(&self.mdns_state) = MdnsState::Ok;
                info!("discovery (mDNS) running");
            }
            Err(e) => {
                *lock(&self.mdns_state) = MdnsState::Unavailable;
                warn!(
                    "discovery (mDNS) unavailable: {e:#}; computers can still be paired by address"
                );
            }
        }
    }

    fn mdns_text(&self) -> &'static str {
        match *lock(&self.mdns_state) {
            MdnsState::Ok => "ok",
            MdnsState::Off | MdnsState::Unavailable => "unavailable",
        }
    }

    /// One discovery event (also the unit-test entry point).
    pub fn on_mdns(&self, ev: Event) {
        match ev {
            Event::Seen(s) => {
                let members = self.members();
                let id = s.device_id.to_ascii_lowercase();
                let (out, seen) = {
                    let mut t = lock(&self.table);
                    let out = t.observe(s, &members, self.now());
                    (out, t.get(&id).cloned())
                };
                if let Outcome::Refresh { device_id, addr } = &out {
                    self.refresh_addr(device_id, addr);
                }
                // A paired computer was renamed: follow it (its Hello carries the new name).
                if matches!(out, Outcome::Listed | Outcome::Refresh { .. })
                    && let Some(s) = seen
                    && !s.name.is_empty()
                    && members.iter().any(|m| {
                        m.device_id == s.device_id && m.cert_fingerprint == s.fp && m.name != s.name
                    })
                {
                    match self.edit(|f| {
                        if let Some(m) = f.member_mut(&s.device_id) {
                            m.name = s.name.clone();
                        }
                    }) {
                        Ok(()) => self.bump(),
                        Err(e) => warn!("desk.toml: {e:#}"),
                    }
                }
            }
            Event::Gone(full) => lock(&self.table).remove_fullname(&full),
        }
    }

    fn refresh_addr(&self, device_id: &str, addr: &str) {
        let r = self.edit(|f| {
            if let Some(m) = f.member_mut(device_id) {
                m.last_addr = addr.to_string();
            }
        });
        match r {
            Ok(()) => {
                info!(%device_id, %addr, "paired computer seen at a new address");
                self.bump();
            }
            Err(e) => warn!("desk.toml: {e:#}"),
        }
    }

    fn store_member(&self, p: &PeerInfo) -> Result<()> {
        let old_fp = self.edit(|f| {
            let old = f.member(&p.device_id).cloned();
            let mut m = Member::basic(
                p.device_id.clone(),
                p.name.clone(),
                p.os.clone(),
                p.fp.clone(),
                p.addr.clone(),
                Side::None,
            );
            if let Some(prev) = &old {
                m.slot = prev.slot;
                m.x = prev.x;
                m.y = prev.y;
                m.width = prev.width;
                m.height = prev.height;
                m.accept_input = prev.accept_input;
                m.accept_windows = prev.accept_windows;
                m.share_clipboard = prev.share_clipboard;
            }
            f.upsert(m);
            f.set_side(&p.device_id, p.side);
            old.map(|o| o.cert_fingerprint)
        })?;
        if let Some(o) = old_fp
            && o != p.fp
        {
            self.pins.remove(&o);
        }
        self.pins.insert(&p.fp);
        self.bump();
        Ok(())
    }

    /// Host side of an accepted `wb-pair/1` connection.
    pub async fn handle_pair_conn(self: &Arc<Self>, pc: PairConn) {
        let me = self.me_info();
        let d = self.clone();
        let clock = || self.now();
        let r = pairing::run_host(pc, &me, &self.window, &clock, |p| d.store_member(p)).await;
        self.refresh_gate();
        match r {
            Ok(p) => {
                info!(device_id = %p.device_id, name = %p.name, os = %p.os, "paired with a new computer")
            }
            Err(why) => info!("pairing attempt did not succeed: {why}"),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Live connections
    // -----------------------------------------------------------------------------------------

    fn track_link(
        self: &Arc<Self>,
        conn: &quinn::Connection,
        fp: Option<String>,
        minor: Option<u16>,
        send: Option<Sender>,
    ) -> LinkGuard {
        let key = conn.stable_id();
        let mut l = lock(&self.links);
        l.retain(|_, v| v.conn.close_reason().is_none());
        l.insert(
            key,
            Link {
                fp: fp.unwrap_or_default().to_ascii_lowercase(),
                conn: conn.clone(),
                minor,
                send,
            },
        );
        LinkGuard {
            desk: Arc::downgrade(self),
            key,
        }
    }

    fn set_link_minor(&self, conn: &quinn::Connection, minor: u16) {
        let mut send_opt = None;
        if let Some(l) = lock(&self.links).get_mut(&conn.stable_id()) {
            l.minor = Some(minor);
            if minor >= MAP_MINOR {
                send_opt = l.send.clone();
            }
        }
        if let Some(send) = send_opt {
            let (rev, nodes) = {
                let f = lock(&self.file);
                (f.map_rev, f.to_wire_map())
            };
            if rev > 0 {
                let _ = send(Control::DeskMap { rev, nodes });
            }
        }
    }

    pub fn broadcast_map(&self) -> usize {
        let (rev, nodes) = {
            let f = lock(&self.file);
            (f.map_rev, f.to_wire_map())
        };
        let mut n = 0;
        for l in lock(&self.links).values() {
            if l.conn.close_reason().is_none()
                && l.minor.is_some_and(|m| m >= MAP_MINOR)
                && let Some(s) = &l.send
                && s(Control::DeskMap {
                    rev,
                    nodes: nodes.clone(),
                })
            {
                n += 1;
            }
        }
        n
    }

    pub fn broadcast_panic(&self) -> usize {
        let mut n = 0;
        for l in lock(&self.links).values() {
            if l.conn.close_reason().is_none()
                && l.minor.is_some_and(|m| m >= MAP_MINOR)
                && let Some(s) = &l.send
                && s(Control::Panic)
            {
                n += 1;
            }
        }
        n
    }

    pub fn on_map(&self, rev: u64, nodes: &[wb_proto::DeskNodeWire]) {
        let cur_rev = lock(&self.file).map_rev;
        if rev <= cur_rev {
            return;
        }
        match self.edit(|f| f.apply_wire_map(rev, nodes)) {
            Ok(true) => {
                info!(rev, nodes = nodes.len(), "2D screen map updated from peer");
                self.bump();
                let _ = self.broadcast_map();
            }
            Ok(false) => {}
            Err(e) => warn!("desk.toml map update: {e:#}"),
        }
    }

    fn connected(&self, fp: &str) -> bool {
        lock(&self.links)
            .values()
            .any(|l| l.fp.eq_ignore_ascii_case(fp) && l.conn.close_reason().is_none())
    }

    /// Tell every live connection of `fp` (peers new enough) "you are on my `side`".
    fn tell_side(&self, fp: &str, side: Side) -> bool {
        let mut told = false;
        for l in lock(&self.links).values() {
            if l.fp.eq_ignore_ascii_case(fp)
                && l.minor.is_some_and(|m| m >= DESK_MINOR)
                && let Some(s) = &l.send
                && s(Control::DeskPlacement {
                    side: side.to_wire(),
                })
            {
                told = true;
            }
        }
        told
    }

    /// The peer on `conn` placed us: "you are on my `p`" -> it is on our mirror side.
    pub fn on_placement(&self, conn: &quinn::Connection, p: wb_proto::Placement) {
        let fp = match lock(&self.links).get(&conn.stable_id()) {
            Some(l) => l.fp.clone(),
            None => return,
        };
        let Some(m) = lock(&self.file).member_by_fp(&fp).cloned() else {
            return;
        };
        let side = Side::from_wire(p).mirror();
        if m.side == side {
            return;
        }
        match self.edit(|f| f.set_side(&m.device_id, side)) {
            Ok(_) => {
                info!(device_id = %m.device_id, side = side.as_str(), "the other computer changed where it sits");
                self.bump();
            }
            Err(e) => warn!("desk.toml: {e:#}"),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Control commands
    // -----------------------------------------------------------------------------------------

    pub async fn handle(self: &Arc<Self>, req: Request) -> Value {
        match req {
            Request::Discover => self.discover(),
            Request::PairShow => self.pair_show(),
            Request::PairStatus => ok(lock(&self.window).status(self.now())),
            Request::PairCancel => {
                lock(&self.window).cancel();
                self.refresh_gate();
                ok(json!({}))
            }
            Request::PairJoin {
                device,
                addr,
                pin,
                side,
            } => self.pair_join(device, addr, &pin.0, side).await,
            Request::Members => self.members_json(),
            Request::Forget { device } => self.forget(&device),
            Request::SetSide { device, side } => self.set_side(&device, side),
            Request::Rename { name } => self.rename(&name),
            Request::GetMap => self.get_map_json(),
            Request::SetMap {
                nodes,
                dead_corners_px,
                crossing_delay_ms,
            } => self.set_map_cmd(nodes, dead_corners_px, crossing_delay_ms),
            Request::SetHotkeys { bindings } => self.set_hotkeys_cmd(bindings),
            Request::Identify => self.identify_cmd(),
            _ => err("bad_request", "not a desk command"),
        }
    }

    fn discover(&self) -> Value {
        let members = self.members();
        let (devices, mismatches) = {
            let mut t = lock(&self.table);
            let now = self.now();
            t.expire(now);
            (t.json(&members, now), t.mismatches)
        };
        ok(json!({"devices": devices, "mdns": self.mdns_text(),
                  "fingerprint_mismatches": mismatches}))
    }

    fn pair_show(&self) -> Value {
        let pin = match pairing::new_pin() {
            Ok(p) => p,
            Err(e) => return err("internal", format!("Could not create a PIN: {e:#}")),
        };
        let shown = pin.to_string();
        let r = lock(&self.window).open(self.now(), pin);
        self.refresh_gate();
        match r {
            Ok(d) => ok(json!({"pin": shown, "expires_in_s": d.as_secs()})),
            Err(pairing::Refuse::Locked) => err(
                "locked",
                "Too many wrong PINs were typed: pairing is locked for a minute.",
            ),
            Err(_) => err(
                "busy",
                "Another computer is pairing right now. Try again in a moment.",
            ),
        }
    }

    fn member_json(&self, m: &Member) -> Value {
        let mut v = m.json();
        v["connected"] = self.connected(&m.cert_fingerprint).into();
        v
    }

    fn members_json(&self) -> Value {
        let ms: Vec<Value> = self.members().iter().map(|m| self.member_json(m)).collect();
        ok(json!({"members": ms}))
    }

    fn forget(&self, device: &str) -> Value {
        let removed = match self.edit(|f| f.remove(device)) {
            Ok(Some(m)) => m,
            Ok(None) => return err("unknown_device", "No paired computer has that id."),
            Err(e) => return err("io", format!("Could not save desk.toml: {e:#}")),
        };
        self.pins.remove(&removed.cert_fingerprint);
        // Disconnect it now; the agent's lost-connection path returns its windows.
        for l in lock(&self.links).values() {
            if l.fp.eq_ignore_ascii_case(&removed.cert_fingerprint) {
                l.conn.close(CLOSE_FORGOTTEN.into(), b"forgotten");
            }
        }
        info!(device_id = %removed.device_id, "computer forgotten");
        self.bump();
        ok(json!({"forgotten": removed.json()}))
    }

    fn set_side(&self, device: &str, side: Side) -> Value {
        let before = self.members();
        match self.edit(|f| f.set_side(device, side)) {
            Ok(true) => {}
            Ok(false) => return err("unknown_device", "No paired computer has that id."),
            Err(e) => return err("io", format!("Could not save desk.toml: {e:#}")),
        }
        let after = self.members();
        let mut told = false;
        for m in &after {
            let was = before.iter().find(|b| b.device_id == m.device_id);
            if was.is_some_and(|b| b.side != m.side) {
                let t = self.tell_side(&m.cert_fingerprint, m.side);
                if m.device_id.eq_ignore_ascii_case(device) {
                    told = t;
                }
            }
        }
        self.bump();
        let m = after
            .iter()
            .find(|m| m.device_id.eq_ignore_ascii_case(device))
            .map(|m| self.member_json(m));
        ok(json!({"member": m, "told_peer": told}))
    }

    fn rename(&self, name: &str) -> Value {
        let name = clean_name(name);
        if name.is_empty() {
            return err("bad_request", "The name cannot be empty.");
        }
        if let Err(e) = self.edit(|f| f.me.name = name.clone()) {
            return err("io", format!("Could not save desk.toml: {e:#}"));
        }
        if self.global.load(Ordering::SeqCst) {
            crate::common::set_device_name_override(Some(name.clone()));
        }
        if let Some(m) = lock(&self.mdns).as_mut()
            && let Err(e) = m.advertise(&self.advert())
        {
            warn!("discovery: re-advertising after the rename failed: {e:#}");
        }
        self.bump();
        ok(json!({"me": self.me_json()}))
    }

    fn me_json(&self) -> Value {
        let m = self.me_info();
        let f = lock(&self.file);
        json!({
            "device_id": m.device_id,
            "name": m.name,
            "os": m.os,
            "fingerprint": m.fp,
            "quic_port": m.quic_port,
            "x": f.me.x,
            "y": f.me.y,
            "width": f.me.width,
            "height": f.me.height,
            "accept_input": f.me.accept_input,
            "accept_windows": f.me.accept_windows,
            "share_clipboard": f.me.share_clipboard,
            "dead_corners_px": f.me.dead_corners_px,
            "crossing_delay_ms": f.me.crossing_delay_ms,
        })
    }

    fn get_map_json(&self) -> Value {
        let f = lock(&self.file);
        let nodes = f.map_nodes();
        ok(json!({
            "rev": f.map_rev,
            "dead_corners_px": f.me.dead_corners_px,
            "crossing_delay_ms": f.me.crossing_delay_ms,
            "hotkeys": f.me.hotkeys,
            "nodes": nodes,
        }))
    }

    fn set_map_cmd(
        &self,
        nodes: Vec<wb_proto::DeskNodeWire>,
        dead_corners_px: Option<u32>,
        crossing_delay_ms: Option<u32>,
    ) -> Value {
        if nodes.len() > wb_core::map::MAX_MACHINES {
            return err("bad_request", "A desk map holds at most 8 computers.");
        }
        let now_rev = (crate::common::now_us() / 1000).max(1);
        let rev = match self.edit(|f| {
            let next_rev = now_rev.max(f.map_rev.saturating_add(1));
            f.apply_wire_map(next_rev, &nodes);
            if let Some(dc) = dead_corners_px {
                f.me.dead_corners_px = dc.min(256);
            }
            if let Some(cd) = crossing_delay_ms {
                f.me.crossing_delay_ms = cd.min(1000);
            }
            next_rev
        }) {
            Ok(r) => r,
            Err(e) => return err("io", format!("Could not save desk.toml: {e:#}")),
        };
        let told = self.broadcast_map();
        // Also inform any 1.3-only peer of updated Left/Right placement.
        for m in self.members() {
            let _ = self.tell_side(&m.cert_fingerprint, m.side);
        }
        self.bump();
        ok(json!({"rev": rev, "replicated_to": told}))
    }

    fn set_hotkeys_cmd(&self, bindings: Vec<wb_core::hotkeys::HotkeyBinding>) -> Value {
        let conflicts = wb_core::hotkeys::detect_conflicts(&bindings);
        if !conflicts.is_empty() {
            let (_, _, ch) = conflicts[0];
            return err(
                "conflict",
                format!(
                    "Two actions use the same shortcut ({}). Give each enabled action its own keys.",
                    ch.format(cfg!(target_os = "linux"))
                ),
            );
        }
        for b in &bindings {
            if b.enabled && !b.chord.is_valid() {
                return err(
                    "bad_request",
                    "Every enabled shortcut needs at least one modifier and one key.",
                );
            }
        }
        if let Err(e) = self.edit(|f| f.me.hotkeys = bindings.clone()) {
            return err("io", format!("Could not save desk.toml: {e:#}"));
        }
        self.bump();
        ok(json!({"count": bindings.len()}))
    }

    fn identify_cmd(&self) -> Value {
        let (me_label, peer_labels) = {
            let f = lock(&self.file);
            let me_l = format!("1: {}", f.me.name);
            let mut pl = Vec::new();
            for (idx, m) in f.members.iter().enumerate() {
                let slot = if (2..=8).contains(&m.slot) {
                    m.slot
                } else {
                    u8::try_from((idx + 2).min(8)).unwrap_or(8)
                };
                pl.push((m.cert_fingerprint.clone(), format!("{slot}: {}", m.name)));
            }
            (me_l, pl)
        };
        flash_identify_banner(&me_label);
        let mut notified = 0usize;
        for l in lock(&self.links).values() {
            if l.conn.close_reason().is_none()
                && l.minor.is_some_and(|m| m >= MAP_MINOR)
                && let Some(s) = &l.send
                && let Some((_, lbl)) = peer_labels
                    .iter()
                    .find(|(fp, _)| fp.eq_ignore_ascii_case(&l.fp))
                && s(Control::Identify { label: lbl.clone() })
            {
                notified += 1;
            }
        }
        ok(json!({"label": me_label, "peers_notified": notified}))
    }

    pub fn status_json(&self) -> Value {
        let mismatches = lock(&self.table).mismatches;
        let pairing = lock(&self.window).state(self.now()).as_str();
        json!({
            "mode": "desk",
            "config_dir": self.dir.display().to_string(),
            "me": self.me_json(),
            "members": lock(&self.file).members.len(),
            "mdns": self.mdns_text(),
            "pairing": pairing,
            "fingerprint_mismatches": mismatches,
        })
    }

    async fn pair_join(
        self: &Arc<Self>,
        device: Option<String>,
        addr: Option<String>,
        pin: &str,
        side: Side,
    ) -> Value {
        if !pairing::valid_pin(pin) {
            return err(
                "bad_request",
                "The PIN must be the 6 digits shown on the other computer.",
            );
        }
        if self.joining.swap(true, Ordering::SeqCst) {
            return err(
                "busy",
                "Pairing with another computer is already in progress.",
            );
        }
        let r = self.pair_join_inner(device, addr, pin, side).await;
        self.joining.store(false, Ordering::SeqCst);
        r
    }

    async fn pair_join_inner(
        self: &Arc<Self>,
        device: Option<String>,
        addr: Option<String>,
        pin: &str,
        side: Side,
    ) -> Value {
        let targets: Vec<SocketAddr> = match (&device, &addr) {
            (Some(d), _) => {
                if lock(&self.file).member(d).is_some() {
                    return err(
                        "already_paired",
                        "This computer is already paired with that one.",
                    );
                }
                let found = {
                    let mut t = lock(&self.table);
                    t.expire(self.now());
                    t.addrs_of(d)
                };
                if found.is_empty() {
                    return err(
                        "unknown_device",
                        "That computer is not visible on the network right now. Try pairing by its address instead.",
                    );
                }
                found
            }
            (None, Some(a)) => match resolve(a).await {
                Some(a) => vec![a],
                None => {
                    return err(
                        "unreachable",
                        format!("The address {a:?} could not be found."),
                    );
                }
            },
            (None, None) => return err("bad_request", "Give --device or --addr."),
        };
        let mut connected_pair = None;
        for cand in &targets {
            let r =
                tokio::time::timeout(CONNECT_TIMEOUT, wb_net::connect_pair(*cand, &self.id)).await;
            if let Ok(Ok(pc)) = r {
                connected_pair = Some((*cand, pc));
                break;
            }
        }
        let (target, mut pc) = match connected_pair {
            Some(v) => v,
            None => {
                let first = targets[0];
                return err(
                    "unreachable",
                    format!(
                        "Could not reach the other computer at {first}. Check that WindowBridge is running there and that both computers are on the same network."
                    ),
                );
            }
        };
        let host_fp = pc.peer_fingerprint.clone();
        let refuse = |pc: &PairConn, v: Value| {
            pc.conn.close(wb_net::pair_close::DONE.into(), b"");
            v
        };
        if host_fp == self.fp {
            return refuse(&pc, err("bad_request", "That address is this computer."));
        }
        if self.pins.contains(&host_fp) || lock(&self.file).member_by_fp(&host_fp).is_some() {
            return refuse(
                &pc,
                err(
                    "already_paired",
                    "This computer is already paired with that one.",
                ),
            );
        }
        if let Some(d) = &device
            && !device_id_of(&host_fp).eq_ignore_ascii_case(d)
        {
            return refuse(
                &pc,
                err(
                    "pairing_failed",
                    "The computer at that address is not the one that was selected.",
                ),
            );
        }
        let me = self.me_info();
        let r = tokio::time::timeout(
            JOIN_TIMEOUT,
            pairing::run_joiner(&mut pc, &me, pin, side, target),
        )
        .await;
        match r {
            Err(_) => {
                pc.conn.close(wb_net::pair_close::FAILED.into(), b"");
                err("timeout", "The other computer did not answer in time.")
            }
            Ok(Err(f)) => {
                info!(code = f.code(), "pairing did not succeed");
                err(f.code(), f.sentence())
            }
            Ok(Ok(peer)) => {
                let stored = self.store_member(&peer);
                pc.conn.close(wb_net::pair_close::DONE.into(), b"");
                match stored {
                    Ok(()) => {
                        info!(device_id = %peer.device_id, name = %peer.name, "paired with a new computer");
                        let m = lock(&self.file).member(&peer.device_id).cloned();
                        ok(json!({"member": m.map(|m| self.member_json(&m))}))
                    }
                    Err(e) => err(
                        "io",
                        format!("Paired, but desk.toml could not be saved: {e:#}"),
                    ),
                }
            }
        }
    }
}

/// `HOST:PORT`, `HOST` (port 49200), `IP`, `[IPv6]:PORT`.
async fn resolve(s: &str) -> Option<SocketAddr> {
    let s = s.trim();
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Some(a);
    }
    if let Ok(ip) = s.trim_matches(['[', ']']).parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, file::DEFAULT_PORT));
    }
    let addrs: Vec<SocketAddr> = if s.contains(':') {
        tokio::net::lookup_host(s).await.ok()?.collect()
    } else {
        tokio::net::lookup_host((s, file::DEFAULT_PORT))
            .await
            .ok()?
            .collect()
    };
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or(addrs.first())
        .copied()
}

/// Removes its connection from the desk's live links when dropped.
pub struct LinkGuard {
    desk: Weak<Desk>,
    key: usize,
}

impl Drop for LinkGuard {
    fn drop(&mut self) {
        if let Some(d) = self.desk.upgrade() {
            lock(&d.links).remove(&self.key);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The agent's desk (hooks are no-ops in testbed mode)
// ---------------------------------------------------------------------------------------------

static DESK: OnceLock<Arc<Desk>> = OnceLock::new();

/// Make `d` the agent's desk: its name goes into `Hello`.
pub fn install(d: Arc<Desk>) {
    d.global.store(true, Ordering::SeqCst);
    crate::common::set_device_name_override(Some(d.name()));
    let _ = DESK.set(d);
}

pub fn global() -> Option<&'static Arc<Desk>> {
    DESK.get()
}

/// Report a live session connection (`fp` from TLS). `send` delivers a control message on it.
pub fn track(
    conn: &quinn::Connection,
    fp: Option<String>,
    minor: Option<u16>,
    send: Option<Sender>,
) -> Option<LinkGuard> {
    global().map(|d| d.track_link(conn, fp, minor, send))
}

/// The peer's `Hello.proto_minor` became known.
pub fn note_minor(conn: &quinn::Connection, minor: u16) {
    if let Some(d) = global() {
        d.set_link_minor(conn, minor);
    }
}

/// `Control::DeskPlacement` arrived on `conn`.
pub fn on_placement(conn: &quinn::Connection, p: wb_proto::Placement) {
    if let Some(d) = global() {
        d.on_placement(conn, p);
    }
}

/// `Control::DeskMap` arrived from a paired peer.
pub fn on_map(rev: u64, nodes: &[wb_proto::DeskNodeWire]) {
    if let Some(d) = global() {
        d.on_map(rev, nodes);
    }
}

/// Broadcast `Control::Panic` to all connected `>= 1.4` peers.
pub fn broadcast_panic() -> usize {
    global().map_or(0, |d| d.broadcast_panic())
}

/// Update local display dimensions in `desk.toml` and notify subscribers if changed.
pub fn set_local_display_size(width: u32, height: u32) {
    if width < 320 || height < 200 {
        return;
    }
    if let Some(d) = global()
        && let Ok(true) = d.edit(|f| f.set_me_size(width, height))
    {
        d.bump();
    }
}

/// Update a paired peer's display dimensions in `desk.toml` (from `Control::KvmReady`) if changed.
pub fn note_peer_display_size(device_id: &str, width: u32, height: u32) {
    if width < 320 || height < 200 || device_id.is_empty() {
        return;
    }
    if let Some(d) = global()
        && let Ok(true) = d.edit(|f| f.set_member_size(device_id, width, height))
    {
        d.bump();
    }
}

/// Non-blocking 2.2-second screen banner for `Identify` (never steals permanent focus).
pub fn flash_identify_banner(label: &str) {
    let text = clean_name(label);
    if text.is_empty() {
        return;
    }
    #[cfg(windows)]
    {
        let _ = std::thread::Builder::new()
            .name("wb-identify".into())
            .spawn(move || show_identify_win32(&text));
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::thread::Builder::new()
            .name("wb-identify".into())
            .spawn(move || {
                let _ = std::process::Command::new("notify-send")
                    .args([
                        "-a",
                        "WindowBridge",
                        "-t",
                        "2500",
                        "WindowBridge Screen",
                        &text,
                    ])
                    .status();
            });
    }
}

#[cfg(windows)]
fn show_identify_win32(text: &str) {
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreateSolidBrush, DT_CENTER, DT_SINGLELINE, DT_VCENTER,
        DeleteObject, DrawTextW, EndPaint, FillRect, GetStockObject, HBRUSH, PAINTSTRUCT,
        SelectObject, SetBkMode, SetTextColor, TRANSPARENT, WHITE_BRUSH,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
        GetSystemMetrics, GetWindowLongPtrW, HWND_TOPMOST, MSG, PM_REMOVE, PeekMessageW,
        RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
        SetWindowLongPtrW, SetWindowPos, ShowWindow, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
    };
    use windows::core::w;

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        const WM_PAINT: u32 = 0x000F;
        if msg == WM_PAINT {
            // SAFETY: standard BeginPaint/EndPaint on our popup window.
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT {
                    left: 0,
                    top: 0,
                    right: 520,
                    bottom: 130,
                };
                let bg = CreateSolidBrush(COLORREF(0x002A_1E16));
                let _ = FillRect(hdc, &rc, bg);
                let _ = DeleteObject(bg.into());
                let _ = SetBkMode(hdc, TRANSPARENT);
                let _ = SetTextColor(hdc, COLORREF(0x00FF_F8F0));
                let font = CreateFontW(
                    44,
                    0,
                    0,
                    0,
                    700,
                    0,
                    0,
                    0,
                    windows::Win32::Graphics::Gdi::FONT_CHARSET(1),
                    windows::Win32::Graphics::Gdi::FONT_OUTPUT_PRECISION(0),
                    windows::Win32::Graphics::Gdi::FONT_CLIP_PRECISION(0),
                    windows::Win32::Graphics::Gdi::FONT_QUALITY(5),
                    0,
                    w!("Segoe UI"),
                );
                let old = SelectObject(hdc, font.into());
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Vec<u16>;
                if !ptr.is_null() {
                    let mut wide = (*ptr).clone();
                    let _ = DrawTextW(
                        hdc,
                        &mut wide,
                        &mut rc,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                    );
                }
                let _ = SelectObject(hdc, old);
                let _ = DeleteObject(font.into());
                let _ = EndPaint(hwnd, &ps);
            }
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }

    let wide: Box<Vec<u16>> = Box::new(text.encode_utf16().collect());
    // SAFETY: local popup window created on its own short-lived thread and destroyed after 2.2 s.
    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else {
            return;
        };
        let wc = windows::Win32::UI::WindowsAndMessaging::WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hbrBackground: HBRUSH(GetStockObject(WHITE_BRUSH).0),
            lpszClassName: w!("WindowBridgeIdentifyBanner"),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let sw = GetSystemMetrics(SM_CXSCREEN).max(600);
        let sh = GetSystemMetrics(SM_CYSCREEN).max(400);
        let (w, h) = (520, 130);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("WindowBridgeIdentifyBanner"),
            w!("WindowBridge"),
            WS_POPUP,
            (sw - w) / 2,
            sh / 5,
            w,
            h,
            None,
            None,
            Some(hinst.into()),
            None,
        ) else {
            return;
        };
        let raw_ptr = Box::into_raw(wide);
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ptr as isize);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            (sw - w) / 2,
            sh / 5,
            w,
            h,
            SWP_NOACTIVATE,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let end = Instant::now() + Duration::from_millis(2200);
        let mut msg = MSG::default();
        while Instant::now() < end {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = DestroyWindow(hwnd);
        drop(Box::from_raw(raw_ptr));
    }
}

/// `status.desk`.
pub fn status_json() -> Value {
    match global() {
        Some(d) => d.status_json(),
        None => json!({"mode": "testbed"}),
    }
}

/// Answer a desk control request (async, on the runtime of the caller).
pub fn dispatch(inc: Incoming) {
    match global() {
        Some(d) => {
            let d = d.clone();
            tokio::spawn(async move {
                let v = d.handle(inc.req).await;
                let _ = inc.reply.send(v);
            });
        }
        None => {
            let _ = inc.reply.send(err(
                "not_desk_mode",
                "The engine runs with a hand-made testbed file (--testbed); pairing needs --config-dir.",
            ));
        }
    }
}

#[cfg(test)]
mod tests;
