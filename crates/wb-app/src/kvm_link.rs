//! Software KVM, receiving side plumbing (Linux agent): the link between the viewer sessions (one
//! per QUIC connection, [`crate::viewer::run_session`]) and the single input controller of the
//! agent.
//!
//! * The controller publishes what the input devices can do through a `watch` channel; every
//!   session turns changes into `Control::KvmReady` for its peer (and sends the current value
//!   right after the handshake).
//! * Sessions hand received `Control::Kvm` events to the controller, tagged with a connection id,
//!   so the controller knows which connection owns the pointer; a connection that ends tells it
//!   to release everything it holds.
//!
//! The slot is process-wide and empty unless the Linux agent runs with `--kvm`, so the Windows
//! viewer and every harness path see `None` and behave exactly as before.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{broadcast, mpsc, watch};
use wb_proto::{CLIPBOARD_MINOR, Capabilities, Control, KvmEvent};

/// Shared clipboard payload: UTF-8 text or lossless PNG image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipPayload {
    Text(String),
    Image(bytes::Bytes),
}

/// Shared clipboard counters and switches (`status` -> `kvm.clipboard`). Counters only: never
/// anything about the content.
#[derive(Default)]
pub struct ClipStats {
    pub enabled: AtomicBool,
    /// The KVM is paused for another mouse-sharing program: no clipboard traffic either way.
    pub paused: AtomicBool,
    pub sent: AtomicU64,
    pub received: AtomicU64,
    pub skipped_private: AtomicU64,
    pub skipped_too_big: AtomicU64,
    /// Clipboard open/read/write failures (Windows) and Klipper get/set failures (Linux).
    pub errors: AtomicU64,
}

impl ClipStats {
    pub fn bump(c: &AtomicU64) {
        c.fetch_add(1, Ordering::Relaxed);
    }

    pub fn active(&self) -> bool {
        self.enabled.load(Ordering::Relaxed) && !self.paused.load(Ordering::Relaxed)
    }

    pub fn json(&self) -> serde_json::Value {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        serde_json::json!({
            "enabled": self.enabled.load(Ordering::Relaxed),
            "sent": g(&self.sent),
            "received": g(&self.received),
            "skipped_private": g(&self.skipped_private),
            "skipped_too_big": g(&self.skipped_too_big),
            "errors": g(&self.errors),
        })
    }
}

/// What the receiving side can do (`Control::KvmReady`); `width == 0`: nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KvmReadyState {
    pub width: u32,
    pub height: u32,
    pub absolute: bool,
}

/// Session -> controller.
#[derive(Debug)]
pub enum Inbound {
    Event {
        conn: usize,
        ev: KvmEvent,
    },
    /// Remote peer announced `Control::KvmReady` (Phase 3 two-way KVM: Linux can control it).
    PeerReady {
        conn: usize,
        device_id: String,
        width: u32,
        height: u32,
        absolute: bool,
    },
    /// Emergency panic: release everything held on either side.
    Panic,
    /// The connection ended: release what it holds.
    ConnClosed {
        conn: usize,
    },
}

/// The controller's side of the link.
pub struct KvmLink {
    pub ready: watch::Sender<KvmReadyState>,
    pub inbound: mpsc::UnboundedSender<Inbound>,
    /// Local clipboard payload for every session to forward to its peer.
    pub clip_out: broadcast::Sender<ClipPayload>,
    /// Clipboard payload received from a peer (the clipboard task applies it).
    pub clip_in: mpsc::UnboundedSender<ClipPayload>,
    /// Outbound KVM events from Linux controller -> target `conn`.
    pub kvm_out: broadcast::Sender<(usize, KvmEvent)>,
}

static LINK: OnceLock<Arc<KvmLink>> = OnceLock::new();

/// Install the link (Linux agent with `--kvm`, once).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn install(link: Arc<KvmLink>) {
    let _ = LINK.set(link);
}

/// One session's handles, or `None` when the KVM is not enabled in this process.
pub fn open(conn: usize) -> Option<(KvmIn, KvmGuard, ReadyWatch)> {
    let link = LINK.get()?.clone();
    let rx = link.ready.subscribe();
    let clip = link.clip_out.subscribe();
    let kvm_out = link.kvm_out.subscribe();
    let input = KvmIn { link, conn };
    Some((
        input.clone(),
        KvmGuard(input),
        ReadyWatch {
            conn,
            rx,
            clip,
            kvm_out,
            peer_minor: 0,
            peer_caps: Capabilities::empty(),
            seq: 0,
        },
    ))
}

/// Trigger panic release on the installed Linux KVM link, if any.
pub fn panic_release() {
    if let Some(l) = LINK.get() {
        let _ = l.inbound.send(Inbound::Panic);
    }
}

/// Hands a session's `Control::Kvm` events to the controller.
#[derive(Clone)]
pub struct KvmIn {
    link: Arc<KvmLink>,
    conn: usize,
}

impl KvmIn {
    /// Clipboard text from the peer.
    pub fn clipboard(&self, text: String) {
        let _ = self.link.clip_in.send(ClipPayload::Text(text));
    }

    /// Clipboard lossless PNG image from the peer.
    pub fn clipboard_image(&self, png: bytes::Bytes) {
        let _ = self.link.clip_in.send(ClipPayload::Image(png));
    }

    pub fn event(&self, ev: KvmEvent) {
        let _ = self.link.inbound.send(Inbound::Event {
            conn: self.conn,
            ev,
        });
    }

    pub fn peer_ready(&self, device_id: String, width: u32, height: u32, absolute: bool) {
        let _ = self.link.inbound.send(Inbound::PeerReady {
            conn: self.conn,
            device_id,
            width,
            height,
            absolute,
        });
    }
}

/// Tells the controller when the session ends (drop).
pub struct KvmGuard(KvmIn);

impl Drop for KvmGuard {
    fn drop(&mut self) {
        let _ = self
            .0
            .link
            .inbound
            .send(Inbound::ConnClosed { conn: self.0.conn });
    }
}

/// Follows the controller's ready state for one session.
pub struct ReadyWatch {
    conn: usize,
    rx: watch::Receiver<KvmReadyState>,
    clip: broadcast::Receiver<ClipPayload>,
    kvm_out: broadcast::Receiver<(usize, KvmEvent)>,
    /// The peer's `Hello.proto_minor` (0 until its Hello arrived): clipboard text is only
    /// forwarded to a peer that understands it.
    peer_minor: u16,
    peer_caps: Capabilities,
    seq: u32,
}

fn ready_msg(s: KvmReadyState) -> Control {
    Control::KvmReady {
        width: s.width,
        height: s.height,
        absolute: s.absolute,
    }
}

impl ReadyWatch {
    /// The current state as a message, if there is anything to announce (marks it seen).
    pub fn set_peer_minor(&mut self, minor: u16) {
        self.peer_minor = minor;
    }

    pub fn set_peer_caps(&mut self, caps: Capabilities) {
        self.peer_caps = caps;
    }

    pub fn current(&mut self) -> Option<Control> {
        let s = *self.rx.borrow_and_update();
        (s.width > 0).then(|| ready_msg(s))
    }

    /// The next change as a message. Never resolves if the controller is gone. Cancel-safe.
    pub async fn changed(&mut self) -> Control {
        loop {
            tokio::select! {
                r = self.rx.changed() => {
                    if r.is_err() {
                        std::future::pending::<()>().await;
                    }
                    return ready_msg(*self.rx.borrow_and_update());
                }
                t = self.clip.recv() => match t {
                    Ok(ClipPayload::Text(text)) if self.peer_minor >= CLIPBOARD_MINOR => {
                        self.seq = self.seq.wrapping_add(1);
                        return Control::Clipboard { seq: self.seq, text };
                    }
                    Ok(ClipPayload::Image(png))
                        if self.peer_caps.contains(Capabilities::CLIPBOARD_IMAGE) =>
                    {
                        self.seq = self.seq.wrapping_add(1);
                        return Control::ClipboardImage { seq: self.seq, png };
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
                },
                ev = self.kvm_out.recv() => match ev {
                    Ok((target, k)) if target == self.conn => return Control::Kvm(k),
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
                },
            }
        }
    }
}

/// `ReadyWatch::changed` of an optional watch (pends forever without one): for `select!` arms.
pub async fn ready_changed(w: &mut Option<ReadyWatch>) -> Control {
    match w {
        Some(w) => w.changed().await,
        None => std::future::pending().await,
    }
}

/// What the `status` JSON reports under `"kvm"` on both sides.
#[derive(Default)]
pub struct KvmStatus {
    inner: Mutex<KvmStatusInner>,
    clip: Arc<ClipStats>,
}

#[derive(Default)]
struct KvmStatusInner {
    enabled: bool,
    peer_ready: bool,
    remote: bool,
    error: Option<String>,
    /// Pause reasons (`PauseReason::name`) and the program that caused `other_kvm`.
    paused: Vec<String>,
    other_program: Option<String>,
    warning: Option<String>,
    /// Linux: which injection backend (`portal` / `x11`); absent on Windows.
    backend: Option<&'static str>,
}

impl KvmStatus {
    pub fn set_enabled(&self, v: bool) {
        self.with(|s| s.enabled = v);
    }
    pub fn set_ready(&self, v: bool) {
        self.with(|s| s.peer_ready = v);
    }
    pub fn set_remote(&self, v: bool) {
        self.with(|s| s.remote = v);
    }
    pub fn clip(&self) -> &Arc<ClipStats> {
        &self.clip
    }
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn set_backend(&self, b: &'static str) {
        self.with(|s| s.backend = Some(b));
    }
    pub fn set_error(&self, e: Option<String>) {
        self.with(|s| s.error = e);
    }

    /// Set the pause reasons shown in `status` (`other_program`: exe name of the other KVM).
    pub fn set_paused(&self, reasons: Vec<String>, other_program: Option<String>) {
        self.with(|s| {
            s.paused = reasons;
            s.other_program = other_program;
        });
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn set_warning(&self, warning: Option<String>) {
        self.with(|s| s.warning = warning);
    }

    fn with(&self, f: impl FnOnce(&mut KvmStatusInner)) {
        f(&mut self.inner.lock().unwrap_or_else(|e| e.into_inner()));
    }

    /// `{"enabled":bool,"peer_ready":bool,"remote":bool}` (plus `"error"` when there is one).
    pub fn json(&self) -> serde_json::Value {
        let s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut v = serde_json::json!({
            "enabled": s.enabled, "peer_ready": s.peer_ready, "remote": s.remote,
            "paused": s.paused, "warning": s.warning, "capture_refusals": 0,
            "clipboard": self.clip.json(),
        });
        if let Some(p) = &s.other_program {
            v["other_program"] = p.clone().into();
        }
        if let Some(e) = &s.error {
            v["error"] = e.clone().into();
        }
        if let Some(b) = s.backend {
            v["backend"] = b.into();
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_json_shape() {
        let s = KvmStatus::default();
        assert_eq!(
            s.json(),
            serde_json::json!({"enabled": false, "peer_ready": false, "remote": false,
                "paused": [], "warning": null, "capture_refusals": 0,
                "clipboard": {"enabled": false, "sent": 0, "received": 0,
                    "skipped_private": 0, "skipped_too_big": 0, "errors": 0}})
        );
        s.set_paused(vec!["other_kvm".into()], Some("barrierc".into()));
        assert_eq!(s.json()["paused"], serde_json::json!(["other_kvm"]));
        assert_eq!(s.json()["other_program"], "barrierc");
        s.set_paused(vec![], None);
        s.set_enabled(true);
        s.set_ready(true);
        s.set_remote(true);
        s.set_error(Some("portal refused".into()));
        let j = s.json();
        assert_eq!(j["enabled"], true);
        assert_eq!(j["peer_ready"], true);
        assert_eq!(j["remote"], true);
        assert_eq!(j["error"], "portal refused");
    }

    #[tokio::test]
    async fn ready_watch_reports_initial_and_changes() {
        let (ready, _rx0) = watch::channel(KvmReadyState::default());
        let (inbound, mut in_rx) = mpsc::unbounded_channel();
        let (clip_out, _c0) = broadcast::channel(4);
        let (clip_in, _c1) = mpsc::unbounded_channel();
        let (kvm_out, _k0) = broadcast::channel(16);
        let link = Arc::new(KvmLink {
            ready,
            inbound,
            clip_out,
            clip_in,
            kvm_out,
        });
        let mut w = ReadyWatch {
            conn: 7,
            rx: link.ready.subscribe(),
            clip: link.clip_out.subscribe(),
            kvm_out: link.kvm_out.subscribe(),
            peer_minor: 0,
            peer_caps: Capabilities::empty(),
            seq: 0,
        };
        assert!(w.current().is_none(), "width 0 is not announced");
        link.ready
            .send(KvmReadyState {
                width: 2560,
                height: 1440,
                absolute: true,
            })
            .unwrap();
        assert_eq!(
            w.changed().await,
            Control::KvmReady {
                width: 2560,
                height: 1440,
                absolute: true
            }
        );
        // Marked seen: nothing new to announce until it changes again.
        assert!(w.current().is_some());
        link.ready.send(KvmReadyState::default()).unwrap();
        assert_eq!(
            w.changed().await,
            Control::KvmReady {
                width: 0,
                height: 0,
                absolute: false
            }
        );
        // Guard drop reports the connection.
        let input = KvmIn {
            link: link.clone(),
            conn: 7,
        };
        input.event(KvmEvent::Leave);
        drop(KvmGuard(input));
        assert!(matches!(
            in_rx.recv().await,
            Some(Inbound::Event { conn: 7, .. })
        ));
        assert!(matches!(
            in_rx.recv().await,
            Some(Inbound::ConnClosed { conn: 7 })
        ));
    }

    #[tokio::test]
    async fn clipboard_goes_only_to_a_peer_that_understands_it() {
        let (ready, _r) = watch::channel(KvmReadyState::default());
        let (inbound, _i) = mpsc::unbounded_channel::<Inbound>();
        let (clip_out, _c0) = broadcast::channel(4);
        let (clip_in, _c1) = mpsc::unbounded_channel::<ClipPayload>();
        let (kvm_out, _k0) = broadcast::channel(16);
        let mut w = ReadyWatch {
            conn: 1,
            rx: ready.subscribe(),
            clip: clip_out.subscribe(),
            kvm_out: kvm_out.subscribe(),
            peer_minor: 0,
            peer_caps: Capabilities::empty(),
            seq: 0,
        };
        let _keep = (inbound, clip_in);
        // An old peer (minor 1) never sees it; the next message after it does arrive.
        w.set_peer_minor(1);
        clip_out.send(ClipPayload::Text("old".into())).unwrap();
        w.set_peer_minor(CLIPBOARD_MINOR);
        clip_out.send(ClipPayload::Text("new".into())).unwrap();
        // "old" was queued before the peer was known to be new: it is forwarded too (the check
        // is at delivery time), so drain it and look at the second.
        let first = w.changed().await;
        let second = w.changed().await;
        assert_eq!(
            first,
            Control::Clipboard {
                seq: 1,
                text: "old".into()
            }
        );
        assert_eq!(
            second,
            Control::Clipboard {
                seq: 2,
                text: "new".into()
            }
        );
        // Below the minor: dropped, nothing returned.
        w.set_peer_minor(1);
        clip_out.send(ClipPayload::Text("x".into())).unwrap();
        let r = tokio::time::timeout(std::time::Duration::from_millis(50), w.changed()).await;
        assert!(r.is_err());

        // Image clipboard requires Capabilities::CLIPBOARD_IMAGE.
        let png = bytes::Bytes::from_static(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        clip_out.send(ClipPayload::Image(png.clone())).unwrap();
        let r = tokio::time::timeout(std::time::Duration::from_millis(50), w.changed()).await;
        assert!(r.is_err());
        w.set_peer_caps(Capabilities::CLIPBOARD_IMAGE);
        clip_out.send(ClipPayload::Image(png.clone())).unwrap();
        assert_eq!(w.changed().await, Control::ClipboardImage { seq: 3, png });
    }
}
