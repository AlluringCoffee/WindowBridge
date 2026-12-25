//! PIN pairing (desk mode): SPAKE2 (Ed25519 group) over a `wb-pair/1` QUIC connection, with
//! HMAC-SHA256 key confirmation in both directions before anything is stored.
//!
//! Roles: the **host** shows a 6-digit PIN (a pairing window, 120 s, 3 attempts, then a 60 s
//! lock); the **joiner** types it. SPAKE2 identities are the two certificate fingerprints as each
//! side captured them from TLS (joiner = A, host = B), so a man in the middle that terminates TLS
//! makes the keys differ and the confirmation fail.
//!
//! Messages (u32 BE length + JSON, at most [`MAX_MSG`] bytes):
//! ```text
//! joiner -> host   Start   {v:1, spake: msg_A, device_id, name, os, quic_port, side}
//! host   -> joiner Reply   {spake: msg_B, device_id, name, os, quic_port, confirm: mac_host}
//! joiner -> host   Confirm {confirm: mac_joiner}
//! host   -> joiner Done    (after the host stored the joiner)
//! ```
//! Failures close the connection with a [`wb_net::pair_close`] code; a wrong PIN is reported as
//! `FAILED` like any other failure. The PIN and the keys are never logged and are zeroized.

use super::file::{Side, clean_name, device_id_of};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use wb_net::{PairConn, pair_close};
use zeroize::Zeroizing;

type HmacSha256 = Hmac<Sha256>;

pub const PIN_DIGITS: usize = 6;
pub const WINDOW: Duration = Duration::from_secs(120);
pub const LOCKOUT: Duration = Duration::from_secs(60);
pub const MAX_ATTEMPTS: u32 = 3;
pub const MAX_MSG: usize = 8192;
/// One protocol step (a message from the other side) may take this long.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(10);
const PROTO_V: u32 = 1;

/// A fresh 6-digit PIN from the OS CSPRNG (rejection sampling: no modulo bias).
pub fn new_pin() -> anyhow::Result<Zeroizing<String>> {
    const LIMIT: u32 = u32::MAX - (u32::MAX % 1_000_000);
    loop {
        let mut b = Zeroizing::new([0u8; 4]);
        getrandom::fill(&mut *b).map_err(|e| anyhow::anyhow!("OS random generator: {e}"))?;
        let v = u32::from_le_bytes(*b);
        if v < LIMIT {
            return Ok(Zeroizing::new(format!("{:06}", v % 1_000_000)));
        }
    }
}

pub fn valid_pin(p: &str) -> bool {
    p.len() == PIN_DIGITS && p.bytes().all(|b| b.is_ascii_digit())
}

// ---------------------------------------------------------------------------------------------
// Crypto
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Host,
    Joiner,
}

/// Everything both sides must agree on; bound into both confirmation MACs.
pub struct Transcript<'a> {
    pub joiner_fp: &'a str,
    pub host_fp: &'a str,
    pub joiner_id: &'a str,
    pub host_id: &'a str,
    /// Where the host is relative to the joiner (as the joiner sent it).
    pub side: Side,
    pub msg_a: &'a [u8],
    pub msg_b: &'a [u8],
}

impl Transcript<'_> {
    fn bytes(&self) -> Vec<u8> {
        let mut v = b"windowbridge pairing v1".to_vec();
        for f in [
            self.joiner_fp.as_bytes(),
            self.host_fp.as_bytes(),
            self.joiner_id.as_bytes(),
            self.host_id.as_bytes(),
            self.side.as_str().as_bytes(),
            self.msg_a,
            self.msg_b,
        ] {
            v.extend_from_slice(&(f.len() as u32).to_be_bytes());
            v.extend_from_slice(f);
        }
        v
    }
}

/// The confirmation key derived from the SPAKE2 output.
pub struct ConfirmKey(Zeroizing<[u8; 32]>);

impl ConfirmKey {
    fn derive(spake_key: &[u8]) -> ConfirmKey {
        let mut m = <HmacSha256 as Mac>::new_from_slice(spake_key).expect("any key length");
        m.update(b"wb-pair/1 key confirmation");
        let out: [u8; 32] = m.finalize().into_bytes().into();
        ConfirmKey(Zeroizing::new(out))
    }

    /// The MAC `role` sends.
    pub fn mac(&self, role: Role, t: &Transcript) -> [u8; 32] {
        let mut m = <HmacSha256 as Mac>::new_from_slice(&*self.0).expect("any key length");
        m.update(match role {
            Role::Host => b"host",
            Role::Joiner => b"joiner",
        });
        m.update(&t.bytes());
        m.finalize().into_bytes().into()
    }

    /// Constant-time check of the MAC `role` sent.
    pub fn verify(&self, role: Role, t: &Transcript, got: &[u8]) -> bool {
        let want = self.mac(role, t);
        got.len() == want.len() && bool::from(want.ct_eq(got))
    }
}

/// SPAKE2 side A (joiner): `start_joiner` then `finish` with the host's message.
pub struct Spake(Spake2<Ed25519Group>);

pub fn start_joiner(pin: &str, joiner_fp: &str, host_fp: &str) -> (Spake, Vec<u8>) {
    let (s, msg) = Spake2::<Ed25519Group>::start_a(
        &Password::new(pin.as_bytes()),
        &SpakeId::new(joiner_fp.as_bytes()),
        &SpakeId::new(host_fp.as_bytes()),
    );
    (Spake(s), msg)
}

/// SPAKE2 side B (host).
pub fn start_host(pin: &str, joiner_fp: &str, host_fp: &str) -> (Spake, Vec<u8>) {
    let (s, msg) = Spake2::<Ed25519Group>::start_b(
        &Password::new(pin.as_bytes()),
        &SpakeId::new(joiner_fp.as_bytes()),
        &SpakeId::new(host_fp.as_bytes()),
    );
    (Spake(s), msg)
}

impl Spake {
    /// `None` for a malformed peer message.
    pub fn finish(self, peer_msg: &[u8]) -> Option<ConfirmKey> {
        let key = Zeroizing::new(self.0.finish(peer_msg).ok()?);
        Some(ConfirmKey::derive(&key))
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || s.len() > 512 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Pairing window (host side)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinState {
    Idle,
    Waiting,
    Paired,
    Locked,
    Expired,
}

impl WinState {
    pub fn as_str(self) -> &'static str {
        match self {
            WinState::Idle => "idle",
            WinState::Waiting => "waiting",
            WinState::Paired => "paired",
            WinState::Locked => "locked",
            WinState::Expired => "expired",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refuse {
    NotAccepting,
    Locked,
    Busy,
}

impl Refuse {
    pub fn close_code(self) -> u32 {
        match self {
            Refuse::NotAccepting => pair_close::NOT_ACCEPTING,
            Refuse::Locked => pair_close::LOCKED,
            Refuse::Busy => pair_close::BUSY,
        }
    }
}

/// One pairing window at a time. Every method takes `now` (tests inject the clock).
pub struct PairWindow {
    pin: Option<Zeroizing<String>>,
    until: Instant,
    attempts_left: u32,
    locked_until: Option<Instant>,
    busy: bool,
    last: WinState,
    paired_with: Option<serde_json::Value>,
}

impl Default for PairWindow {
    fn default() -> Self {
        PairWindow {
            pin: None,
            until: Instant::now(),
            attempts_left: 0,
            locked_until: None,
            busy: false,
            last: WinState::Idle,
            paired_with: None,
        }
    }
}

impl PairWindow {
    fn tick(&mut self, now: Instant) {
        if self.pin.is_some() && now >= self.until && !self.busy {
            self.pin = None;
            self.last = WinState::Expired;
        }
        if self.locked_until.is_some_and(|t| now >= t) {
            self.locked_until = None;
        }
    }

    /// Open a window with `pin`; returns how long it is valid.
    pub fn open(&mut self, now: Instant, pin: Zeroizing<String>) -> Result<Duration, Refuse> {
        self.tick(now);
        if self.locked_until.is_some() {
            return Err(Refuse::Locked);
        }
        if self.busy {
            return Err(Refuse::Busy);
        }
        self.pin = Some(pin);
        self.until = now + WINDOW;
        self.attempts_left = MAX_ATTEMPTS;
        self.paired_with = None;
        self.last = WinState::Waiting;
        Ok(WINDOW)
    }

    /// Close the window (an attempt in flight still finishes).
    pub fn cancel(&mut self) {
        self.pin = None;
        self.last = WinState::Idle;
    }

    pub fn state(&mut self, now: Instant) -> WinState {
        self.tick(now);
        if self.locked_until.is_some() {
            WinState::Locked
        } else if self.pin.is_some() {
            WinState::Waiting
        } else {
            self.last
        }
    }

    /// Whether the TLS layer should admit unpinned joiners (waiting, or locked so they can be told).
    pub fn admits(&mut self, now: Instant) -> bool {
        matches!(self.state(now), WinState::Waiting | WinState::Locked)
    }

    /// A joiner connected: hold the window for it (one attempt at a time).
    pub fn reserve(&mut self, now: Instant) -> Result<(), Refuse> {
        match self.state(now) {
            WinState::Locked => Err(Refuse::Locked),
            WinState::Waiting if self.busy => Err(Refuse::Busy),
            WinState::Waiting => {
                self.busy = true;
                Ok(())
            }
            _ => Err(Refuse::NotAccepting),
        }
    }

    /// The joiner sent its first message: this counts as one attempt. Returns the PIN.
    pub fn consume(&mut self) -> Option<Zeroizing<String>> {
        let pin = self.pin.clone()?;
        self.attempts_left = self.attempts_left.saturating_sub(1);
        Some(pin)
    }

    /// The joiner left before its first message (no attempt used).
    pub fn release(&mut self) {
        self.busy = false;
    }

    /// The attempt failed. The third failure ends the window and locks pairing.
    pub fn failed(&mut self, now: Instant) {
        self.busy = false;
        if self.attempts_left == 0 && self.pin.is_some() {
            self.pin = None;
            self.locked_until = Some(now + LOCKOUT);
            self.last = WinState::Idle;
        }
    }

    pub fn succeeded(&mut self, who: serde_json::Value) {
        self.busy = false;
        self.pin = None;
        self.last = WinState::Paired;
        self.paired_with = Some(who);
    }

    #[cfg(test)]
    pub fn attempts_left(&self) -> u32 {
        self.attempts_left
    }

    /// An attempt is in progress.
    #[cfg(test)]
    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn status(&mut self, now: Instant) -> serde_json::Value {
        let st = self.state(now);
        let left = match st {
            WinState::Waiting => self.until.saturating_duration_since(now),
            WinState::Locked => self
                .locked_until
                .map_or(Duration::ZERO, |t| t.saturating_duration_since(now)),
            _ => Duration::ZERO,
        };
        serde_json::json!({
            "state": st.as_str(),
            "paired_with": self.paired_with,
            "attempts_left": if st == WinState::Waiting { self.attempts_left } else { 0 },
            "seconds_left": left.as_secs_f64().ceil() as u64,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Wire
// ---------------------------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Msg {
    Start {
        v: u32,
        spake: String,
        device_id: String,
        name: String,
        os: String,
        quic_port: u16,
        side: Side,
    },
    Reply {
        spake: String,
        device_id: String,
        name: String,
        os: String,
        quic_port: u16,
        confirm: String,
    },
    Confirm {
        confirm: String,
    },
    Done,
}

async fn write(send: &mut quinn::SendStream, m: &Msg) -> anyhow::Result<()> {
    let body = serde_json::to_vec(m)?;
    let mut buf = (body.len() as u32).to_be_bytes().to_vec();
    buf.extend_from_slice(&body);
    send.write_all(&buf).await?;
    Ok(())
}

/// Why reading the next message failed.
#[derive(Debug)]
enum ReadFail {
    /// The peer closed the connection with this application code.
    Closed(u64),
    /// Closed without an application code (e.g. a TLS rejection), or a stream error.
    Gone,
    Timeout,
    Bad,
}

async fn read(pc: &mut PairConn) -> Result<Msg, ReadFail> {
    let fut = async {
        let mut len = [0u8; 4];
        pc.recv.read_exact(&mut len).await.map_err(|_| ())?;
        let n = u32::from_be_bytes(len) as usize;
        if n > MAX_MSG {
            return Err(());
        }
        let mut body = vec![0u8; n];
        pc.recv.read_exact(&mut body).await.map_err(|_| ())?;
        Ok(body)
    };
    match tokio::time::timeout(STEP_TIMEOUT, fut).await {
        Err(_) => Err(ReadFail::Timeout),
        Ok(Err(())) => Err(match pc.conn.close_reason() {
            Some(quinn::ConnectionError::ApplicationClosed(a)) => {
                ReadFail::Closed(a.error_code.into_inner())
            }
            _ => ReadFail::Gone,
        }),
        Ok(Ok(body)) => serde_json::from_slice(&body).map_err(|_| ReadFail::Bad),
    }
}

fn close(pc: &PairConn, code: u32) {
    pc.conn.close(code.into(), b"");
}

/// This computer, as told to the other side.
#[derive(Clone, Debug)]
pub struct MeInfo {
    pub device_id: String,
    pub name: String,
    pub os: String,
    pub quic_port: u16,
    pub fp: String,
}

/// The other computer after a successful pairing (fingerprint from TLS, never from a message).
#[derive(Clone, Debug, PartialEq)]
pub struct PeerInfo {
    pub device_id: String,
    pub name: String,
    pub os: String,
    pub fp: String,
    pub addr: String,
    /// Where the peer sits relative to this computer.
    pub side: Side,
}

fn clean_os(os: &str) -> String {
    let o: String = os
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(16)
        .collect();
    if o.is_empty() { "unknown".into() } else { o }
}

/// The host side of one pairing connection. `store` persists the joiner (it runs only after both
/// confirmations verified); then `Done` is sent. Every outcome updates `window`.
pub async fn run_host(
    mut pc: PairConn,
    me: &MeInfo,
    window: &Mutex<PairWindow>,
    clock: &(dyn Fn() -> Instant + Send + Sync),
    store: impl FnOnce(&PeerInfo) -> anyhow::Result<()>,
) -> Result<PeerInfo, &'static str> {
    let lockw = || window.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(r) = lockw().reserve(clock()) {
        close(&pc, r.close_code());
        return Err(match r {
            Refuse::Locked => "locked",
            Refuse::Busy => "busy",
            Refuse::NotAccepting => "not accepting",
        });
    }
    let joiner_fp = pc.peer_fingerprint.clone();
    let start = match read(&mut pc).await {
        Ok(m) => m,
        Err(_) => {
            lockw().release();
            close(&pc, pair_close::FAILED);
            return Err("joiner left before starting");
        }
    };
    // From here on, every failure uses up one attempt.
    let pin = lockw().consume();
    let Some(pin) = pin else {
        lockw().release();
        close(&pc, pair_close::NOT_ACCEPTING);
        return Err("window closed");
    };
    let fail = |pc: &PairConn, why: &'static str| {
        lockw().failed(clock());
        close(pc, pair_close::FAILED);
        Err(why)
    };
    let Msg::Start {
        v,
        spake,
        device_id,
        name,
        os,
        quic_port,
        side,
    } = start
    else {
        return fail(&pc, "unexpected message");
    };
    let Some(msg_a) = unhex(&spake) else {
        return fail(&pc, "bad message");
    };
    if v != PROTO_V || device_id != device_id_of(&joiner_fp) || joiner_fp == me.fp {
        return fail(&pc, "joiner identity does not match its certificate");
    }
    let (sp, msg_b) = start_host(&pin, &joiner_fp, &me.fp);
    drop(pin);
    let Some(key) = sp.finish(&msg_a) else {
        return fail(&pc, "bad message");
    };
    let t = Transcript {
        joiner_fp: &joiner_fp,
        host_fp: &me.fp,
        joiner_id: &device_id,
        host_id: &me.device_id,
        side,
        msg_a: &msg_a,
        msg_b: &msg_b,
    };
    let reply = Msg::Reply {
        spake: hex(&msg_b),
        device_id: me.device_id.clone(),
        name: me.name.clone(),
        os: me.os.clone(),
        quic_port: me.quic_port,
        confirm: hex(&key.mac(Role::Host, &t)),
    };
    if write(&mut pc.send, &reply).await.is_err() {
        return fail(&pc, "joiner gone");
    }
    let got = match read(&mut pc).await {
        Ok(Msg::Confirm { confirm }) => unhex(&confirm).unwrap_or_default(),
        _ => return fail(&pc, "pairing failed"),
    };
    if !key.verify(Role::Joiner, &t, &got) {
        return fail(&pc, "pairing failed");
    }
    let peer = PeerInfo {
        device_id,
        name: clean_name(&name),
        os: clean_os(&os),
        fp: joiner_fp,
        addr: SocketAddr::new(pc.conn.remote_address().ip(), quic_port).to_string(),
        side: side.mirror(),
    };
    if let Err(e) = store(&peer) {
        tracing::warn!("pairing: could not store the new member: {e:#}");
        return fail(&pc, "could not store the new member");
    }
    lockw().succeeded(serde_json::json!({
        "device_id": peer.device_id, "name": peer.name, "os": peer.os,
    }));
    let _ = write(&mut pc.send, &Msg::Done).await;
    let _ = pc.send.finish();
    // Let `Done` reach the joiner; it closes the connection.
    let _ = tokio::time::timeout(Duration::from_secs(2), pc.conn.closed()).await;
    Ok(peer)
}

/// Joiner errors (the `code` of `pair-join`).
#[derive(Debug, PartialEq, Eq)]
pub enum JoinFail {
    WrongPin,
    NotAccepting,
    Locked,
    Timeout,
    Failed(&'static str),
}

impl JoinFail {
    pub fn code(&self) -> &'static str {
        match self {
            JoinFail::WrongPin => "wrong_pin",
            JoinFail::NotAccepting => "not_accepting",
            JoinFail::Locked => "locked",
            JoinFail::Timeout => "timeout",
            JoinFail::Failed(_) => "pairing_failed",
        }
    }

    pub fn sentence(&self) -> String {
        match self {
            JoinFail::WrongPin => {
                "The PIN is not correct. Check the PIN shown on the other computer and try again."
                    .into()
            }
            JoinFail::NotAccepting => {
                "The other computer is not waiting for a PIN. Choose \"Show PIN\" on it first."
                    .into()
            }
            JoinFail::Locked => {
                "Too many wrong PINs: pairing on the other computer is locked for a minute.".into()
            }
            JoinFail::Timeout => "The other computer did not answer in time.".into(),
            JoinFail::Failed(why) => format!("Pairing failed ({why})."),
        }
    }
}

fn map_read(f: ReadFail) -> JoinFail {
    match f {
        ReadFail::Closed(c) if c == u64::from(pair_close::LOCKED) => JoinFail::Locked,
        ReadFail::Closed(c) if c == u64::from(pair_close::FAILED) => {
            JoinFail::Failed("the other computer ended pairing")
        }
        ReadFail::Closed(_) | ReadFail::Gone => JoinFail::NotAccepting,
        ReadFail::Timeout => JoinFail::Timeout,
        ReadFail::Bad => JoinFail::Failed("bad message"),
    }
}

/// The joiner side. `side` is where the host is relative to this computer. On success the caller
/// stores the host and closes the connection.
pub async fn run_joiner(
    pc: &mut PairConn,
    me: &MeInfo,
    pin: &str,
    side: Side,
    dialled: SocketAddr,
) -> Result<PeerInfo, JoinFail> {
    let host_fp = pc.peer_fingerprint.clone();
    let (sp, msg_a) = start_joiner(pin, &me.fp, &host_fp);
    let start = Msg::Start {
        v: PROTO_V,
        spake: hex(&msg_a),
        device_id: me.device_id.clone(),
        name: me.name.clone(),
        os: me.os.clone(),
        quic_port: me.quic_port,
        side,
    };
    if write(&mut pc.send, &start).await.is_err() {
        return Err(JoinFail::NotAccepting);
    }
    // The host's `quic_port` is informational: the address that just worked is stored.
    let (spake, device_id, name, os, confirm) = match read(pc).await.map_err(map_read)? {
        Msg::Reply {
            spake,
            device_id,
            name,
            os,
            quic_port: _,
            confirm,
        } => (spake, device_id, name, os, confirm),
        _ => {
            close(pc, pair_close::FAILED);
            return Err(JoinFail::Failed("unexpected message"));
        }
    };
    let bad = |pc: &PairConn, f: JoinFail| {
        close(pc, pair_close::FAILED);
        Err(f)
    };
    let (Some(msg_b), Some(mac_b)) = (unhex(&spake), unhex(&confirm)) else {
        return bad(pc, JoinFail::Failed("bad message"));
    };
    if device_id != device_id_of(&host_fp) {
        return bad(
            pc,
            JoinFail::Failed("the other computer's identity does not match its certificate"),
        );
    }
    let Some(key) = sp.finish(&msg_b) else {
        return bad(pc, JoinFail::Failed("bad message"));
    };
    let t = Transcript {
        joiner_fp: &me.fp,
        host_fp: &host_fp,
        joiner_id: &me.device_id,
        host_id: &device_id,
        side,
        msg_a: &msg_a,
        msg_b: &msg_b,
    };
    // A wrong PIN (or a tampered channel) shows here: the host's confirmation does not verify.
    if !key.verify(Role::Host, &t, &mac_b) {
        return bad(pc, JoinFail::WrongPin);
    }
    let confirm = Msg::Confirm {
        confirm: hex(&key.mac(Role::Joiner, &t)),
    };
    if write(&mut pc.send, &confirm).await.is_err() {
        return Err(JoinFail::Failed("connection lost"));
    }
    match read(pc).await {
        Ok(Msg::Done) => Ok(PeerInfo {
            device_id,
            name: clean_name(&name),
            os: clean_os(&os),
            fp: host_fp,
            addr: dialled.to_string(),
            side,
        }),
        Ok(_) => bad(pc, JoinFail::Failed("unexpected message")),
        Err(ReadFail::Timeout) => Err(JoinFail::Timeout),
        Err(_) => Err(JoinFail::Failed(
            "the other computer did not confirm the pairing",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const FB: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    /// One full exchange in memory; `host_view_of_joiner_fp` lets a test tamper the host's view.
    fn exchange(
        host_pin: &str,
        joiner_pin: &str,
        host_view_of_joiner_fp: &str,
    ) -> (bool, bool, Vec<u8>) {
        let (ja, msg_a) = start_joiner(joiner_pin, FA, FB);
        let (hb, msg_b) = start_host(host_pin, host_view_of_joiner_fp, FB);
        let hk = hb.finish(&msg_a).unwrap();
        let jk = ja.finish(&msg_b).unwrap();
        let th = Transcript {
            joiner_fp: host_view_of_joiner_fp,
            host_fp: FB,
            joiner_id: &FA[..16],
            host_id: &FB[..16],
            side: Side::Left,
            msg_a: &msg_a,
            msg_b: &msg_b,
        };
        let tj = Transcript {
            joiner_fp: FA,
            host_fp: th.host_fp,
            joiner_id: th.joiner_id,
            host_id: th.host_id,
            side: th.side,
            msg_a: th.msg_a,
            msg_b: th.msg_b,
        };
        let mac_b = hk.mac(Role::Host, &th);
        let joiner_ok = jk.verify(Role::Host, &tj, &mac_b);
        let mac_a = jk.mac(Role::Joiner, &tj);
        let host_ok = hk.verify(Role::Joiner, &th, &mac_a);
        (joiner_ok, host_ok, mac_a.to_vec())
    }

    #[test]
    fn right_pin_confirms_both_ways() {
        let (j, h, _) = exchange("123456", "123456", FA);
        assert!(j && h);
    }

    #[test]
    fn wrong_pin_fails_both_ways() {
        let (j, h, _) = exchange("123456", "123457", FA);
        assert!(!j && !h);
    }

    #[test]
    fn tampered_fingerprint_fails() {
        // A man in the middle: the host saw a different joiner certificate than the joiner's own.
        let (j, h, _) = exchange("123456", "123456", FB);
        assert!(!j && !h);
    }

    #[test]
    fn replayed_confirmation_fails() {
        let (_, _, old_mac_a) = exchange("123456", "123456", FA);
        // A new session with the same PIN and identities has fresh SPAKE2 messages.
        let (ja, msg_a) = start_joiner("123456", FA, FB);
        let (hb, msg_b) = start_host("123456", FA, FB);
        let hk = hb.finish(&msg_a).unwrap();
        let _ = ja;
        let t = Transcript {
            joiner_fp: FA,
            host_fp: FB,
            joiner_id: &FA[..16],
            host_id: &FB[..16],
            side: Side::Left,
            msg_a: &msg_a,
            msg_b: &msg_b,
        };
        assert!(!hk.verify(Role::Joiner, &t, &old_mac_a));
        // Reflecting the host's own MAC back does not verify as the joiner's either.
        assert!(!hk.verify(Role::Joiner, &t, &hk.mac(Role::Host, &t)));
        // Truncated MACs never verify.
        let good = hk.mac(Role::Joiner, &t);
        assert!(hk.verify(Role::Joiner, &t, &good));
        assert!(!hk.verify(Role::Joiner, &t, &good[..31]));
    }

    #[test]
    fn transcript_binds_side_and_ids() {
        let (ja, msg_a) = start_joiner("000001", FA, FB);
        let (hb, msg_b) = start_host("000001", FA, FB);
        let (hk, jk) = (hb.finish(&msg_a).unwrap(), ja.finish(&msg_b).unwrap());
        let t = |side, host_id: &'static str| Transcript {
            joiner_fp: FA,
            host_fp: FB,
            joiner_id: &FA[..16],
            host_id,
            side,
            msg_a: &msg_a,
            msg_b: &msg_b,
        };
        let mac = hk.mac(Role::Host, &t(Side::Left, &FB[..16]));
        assert!(jk.verify(Role::Host, &t(Side::Left, &FB[..16]), &mac));
        assert!(!jk.verify(Role::Host, &t(Side::Right, &FB[..16]), &mac));
        assert!(!jk.verify(Role::Host, &t(Side::Left, &FA[..16]), &mac));
    }

    #[test]
    fn malformed_spake_message_is_rejected() {
        let (hb, _) = start_host("123456", FA, FB);
        assert!(hb.finish(&[1, 2, 3]).is_none());
    }

    #[test]
    fn pins_are_six_digits() {
        for _ in 0..50 {
            let p = new_pin().unwrap();
            assert!(valid_pin(&p), "{}", p.len());
        }
        assert!(!valid_pin("12345") && !valid_pin("12345a") && !valid_pin("1234567"));
        assert_eq!(unhex(&hex(&[0, 255, 16])), Some(vec![0, 255, 16]));
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
    }

    fn pin(s: &str) -> Zeroizing<String> {
        Zeroizing::new(s.into())
    }

    #[test]
    fn three_failures_lock_for_a_minute() {
        let t0 = Instant::now();
        let mut w = PairWindow::default();
        assert_eq!(w.state(t0), WinState::Idle);
        assert_eq!(w.reserve(t0), Err(Refuse::NotAccepting));
        assert!(!w.admits(t0));
        w.open(t0, pin("111111")).unwrap();
        assert!(w.admits(t0));
        for i in 0..3 {
            let t = t0 + Duration::from_secs(i);
            w.reserve(t).unwrap();
            // A second joiner while one is in progress.
            assert_eq!(w.reserve(t), Err(Refuse::Busy));
            assert_eq!(w.consume().as_deref().map(String::as_str), Some("111111"));
            w.failed(t);
        }
        let t = t0 + Duration::from_secs(3);
        assert_eq!(w.state(t), WinState::Locked);
        assert!(
            w.admits(t),
            "locked still admits so the joiner learns it is locked"
        );
        assert_eq!(w.reserve(t), Err(Refuse::Locked));
        assert_eq!(w.open(t, pin("222222")), Err(Refuse::Locked));
        // Locked at the third failure (t0 + 2 s) for 60 s.
        assert_eq!(w.status(t)["seconds_left"], 59);
        // After the lock: idle, a new window opens.
        let t = t + LOCKOUT;
        assert_eq!(w.state(t), WinState::Idle);
        assert!(w.open(t, pin("222222")).is_ok());
        assert_eq!(w.attempts_left(), 3);
    }

    #[test]
    fn leaving_before_start_uses_no_attempt_and_success_ends_window() {
        let t0 = Instant::now();
        let mut w = PairWindow::default();
        w.open(t0, pin("123456")).unwrap();
        w.reserve(t0).unwrap();
        w.release();
        assert_eq!(w.attempts_left(), 3);
        w.reserve(t0).unwrap();
        w.consume();
        w.failed(t0);
        assert_eq!(w.status(t0)["attempts_left"], 2);
        w.reserve(t0).unwrap();
        w.consume();
        w.succeeded(serde_json::json!({"name": "x"}));
        assert_eq!(w.state(t0), WinState::Paired);
        assert_eq!(w.status(t0)["paired_with"]["name"], "x");
        assert_eq!(w.reserve(t0), Err(Refuse::NotAccepting));
    }

    #[test]
    fn window_expires_after_two_minutes() {
        let t0 = Instant::now();
        let mut w = PairWindow::default();
        assert_eq!(w.open(t0, pin("123456")), Ok(WINDOW));
        let s = w.status(t0 + Duration::from_secs(30));
        assert_eq!(
            (s["state"].as_str(), s["seconds_left"].as_u64()),
            (Some("waiting"), Some(90))
        );
        let t = t0 + WINDOW;
        assert_eq!(w.state(t), WinState::Expired);
        assert!(!w.admits(t));
        assert_eq!(w.reserve(t), Err(Refuse::NotAccepting));
        // An attempt in flight at expiry may still finish.
        let mut w = PairWindow::default();
        w.open(t0, pin("123456")).unwrap();
        w.reserve(t0).unwrap();
        assert_eq!(w.state(t0 + WINDOW), WinState::Waiting);
        w.cancel();
        assert_eq!(w.state(t0), WinState::Idle);
    }
}
