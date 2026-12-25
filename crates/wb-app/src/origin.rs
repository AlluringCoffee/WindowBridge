//! `windowbridge origin`: capture one window and serve it to a viewer (M2: loopback, one lease
//! at a time). The capture → differ → codec → sender pipeline lives in [`crate::pipeline`]
//! (shared with the M3 `agent`).

use crate::common::{
    MsgReader, check_hello, control_kind, device_name, emit, hello, load_trust, now_us, write_msg,
};
use crate::pipeline::{
    Shared, control_writer, heartbeats, lock, sender, timer_task, wait_first_frame,
};
use crate::stats::{self, AppStats};
use anyhow::{Context, Result, bail};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};
use wb_net::{Identity, Session};
use wb_proto::{Capabilities, Control, Edge, EndReason, Os, SpawnFlags};
use wb_win32::{Capture, WindowInfo};

pub struct OriginArgs {
    pub title: Option<String>,
    pub pid: Option<u32>,
    pub listen: SocketAddr,
    pub verify: bool,
    pub testbed: Option<PathBuf>,
    pub wait_window: f64,
}

async fn wait_closed(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|c| *c).await;
}

async fn control_reader(
    r: &mut MsgReader<'_, Control>,
    tx: &mpsc::UnboundedSender<Control>,
    sh: &Shared,
    lease_id: u64,
) -> Result<EndReason> {
    let mut clock = wb_core::ClockOffset::new();
    loop {
        match r.next().await? {
            None => bail!("viewer closed the control stream"),
            Some(Control::Heartbeat { seq, sent_us }) => {
                tx.send(Control::HeartbeatAck {
                    seq,
                    echo_sent_us: sent_us,
                    recv_us: now_us(),
                })
                .context("control writer gone")?;
            }
            Some(Control::HeartbeatAck {
                echo_sent_us,
                recv_us,
                ..
            }) => sh.stats.on_heartbeat_ack(&mut clock, echo_sent_us, recv_us),
            Some(Control::FrameAck {
                lease_id: l,
                frame_seq,
            }) if l == lease_id => sh.on_ack(frame_seq),
            Some(Control::LeaseEnd { reason, .. }) => return Ok(reason),
            Some(other) => debug!(kind = control_kind(&other), "ignored control message"),
        }
    }
}

enum Outcome {
    ViewerEnded(EndReason),
    WindowClosed,
    Failed(anyhow::Error),
}

/// Serve one viewer until it leaves, the connection drops or the window closes.
/// Returns `true` when the captured window closed (the origin then exits).
async fn run_lease(
    sh: &Arc<Shared>,
    mut sess: Session,
    id: &Identity,
    info: &WindowInfo,
    verify: bool,
    closed_rx: &mut watch::Receiver<bool>,
) -> Result<bool> {
    info!(peer = ?sess.peer_fingerprint(), "viewer connected");
    sh.stats.set_conn(Some(sess.conn.clone()));
    let mut reader = MsgReader::<Control>::new(&mut sess.control_recv);
    match tokio::time::timeout(Duration::from_secs(5), reader.next())
        .await
        .context("no Hello from viewer")??
    {
        Some(Control::Hello(h)) => {
            check_hello(&h)?;
            info!(peer = %h.device_name, version = %h.app_version, "viewer hello");
        }
        other => bail!("expected Hello, got {other:?}"),
    }
    write_msg(&mut sess.control_send, &hello(id, Capabilities::ORIGIN)).await?;
    wait_first_frame(sh, Duration::from_secs(2)).await?;
    let (w, h) = {
        let l = lock(&sh.latest);
        (l.w, l.h)
    };
    let lease_id: u64 = rand::random();
    write_msg(
        &mut sess.control_send,
        &Control::WindowSpawn {
            lease_id,
            origin_name: device_name(),
            origin_os: Os::Windows,
            process_name: info.exe_name.clone(),
            title: info.title.clone(),
            width: w,
            height: h,
            y_ratio: 0.5,
            edge: Edge::Right,
            flags: SpawnFlags::empty(),
        },
    )
    .await?;
    let mut frames = sess.conn.open_uni().await.context("open frame stream")?;
    sh.stats.lease_id.store(lease_id, Relaxed);
    sh.stats.lease_active.store(true, Relaxed);
    sh.stats.m.leases.store(1, Relaxed);
    info!(
        lease_id = format_args!("{lease_id:016x}"),
        w, h, "lease started"
    );

    let (tx, rx) = mpsc::unbounded_channel();
    let outcome = tokio::select! {
        r = control_writer(Some(&sess.conn), &mut sess.control_send, rx) => Outcome::Failed(r.err().unwrap_or_else(|| anyhow::anyhow!("control writer ended"))),
        r = control_reader(&mut reader, &tx, sh, lease_id) => match r {
            Ok(reason) => Outcome::ViewerEnded(reason),
            Err(e) => Outcome::Failed(e),
        },
        r = heartbeats(&tx) => Outcome::Failed(r.err().unwrap_or_else(|| anyhow::anyhow!("heartbeats ended"))),
        r = sender(sh, &mut frames, &tx, lease_id, verify) => Outcome::Failed(r.err().unwrap_or_else(|| anyhow::anyhow!("sender ended"))),
        _ = wait_closed(closed_rx) => Outcome::WindowClosed,
    };
    sh.stats.lease_active.store(false, Relaxed);
    sh.stats.m.leases.store(0, Relaxed);
    let closed = matches!(outcome, Outcome::WindowClosed);
    match outcome {
        Outcome::ViewerEnded(reason) => {
            info!(?reason, "viewer ended the lease");
            sess.conn.close(0u32.into(), b"lease ended");
        }
        Outcome::WindowClosed => {
            info!("captured window closed: LeaseEnd AppExited");
            let _ = write_msg(
                &mut sess.control_send,
                &Control::LeaseEnd {
                    lease_id,
                    reason: EndReason::AppExited,
                },
            )
            .await;
            let _ = sess.control_send.finish();
            // Give the viewer a moment to read it and close.
            let _ = tokio::time::timeout(Duration::from_millis(500), sess.conn.closed()).await;
            sess.conn.close(0u32.into(), b"app exited");
        }
        Outcome::Failed(e) => {
            warn!("lease failed: {e:#}");
            sess.conn.close(1u32.into(), b"error");
        }
    }
    Ok(closed)
}

async fn serve(
    sh: &Arc<Shared>,
    listener: &wb_net::Listener,
    id: &Identity,
    info: &WindowInfo,
    verify: bool,
) -> Result<()> {
    let mut closed_rx = sh.closed.subscribe();
    loop {
        let sess = tokio::select! {
            r = listener.accept() => r,
            _ = wait_closed(&mut closed_rx) => {
                info!("captured window closed; exiting");
                return Ok(());
            }
        };
        match sess {
            // Failed handshake (unpinned peer etc.): log and keep listening.
            Err(e) => warn!("connection rejected: {e}"),
            Ok(s) => match run_lease(sh, s, id, info, verify, &mut closed_rx).await {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e) => warn!("lease setup failed: {e:#}"),
            },
        }
    }
}

fn find(a: &OriginArgs) -> Result<u64> {
    if a.pid.is_none() && a.title.is_none() {
        bail!("--title or --pid is required");
    }
    let deadline = Instant::now() + Duration::from_secs_f64(a.wait_window.max(0.0));
    loop {
        if let Some(h) = wb_win32::find_window(a.pid, a.title.as_deref()) {
            return Ok(h);
        }
        if Instant::now() >= deadline {
            bail!(
                "no visible window matches pid={:?} title={:?}",
                a.pid,
                a.title
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn run(a: OriginArgs) -> Result<()> {
    wb_win32::set_dpi_aware();
    if !a.listen.ip().is_loopback() {
        bail!("M2 listens on loopback only (got {})", a.listen);
    }
    let (id, pins) = load_trust(a.testbed.as_deref())?;
    let hwnd = find(&a)?;
    let info = wb_win32::window_info(hwnd).context("window vanished")?;
    info!(
        hwnd,
        // Never the title itself: it can be a user's document, tab or chat name.
        title_chars = info.title.chars().count(),
        exe = %info.exe_name,
        pid = info.pid,
        client_offset = ?info.client_offset,
        frame = ?info.frame_size,
        "capturing window"
    );
    let stats = Arc::new(AppStats::new("origin"));
    let sh = Shared::new(stats.clone());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("wb-origin")
        .build()?;
    rt.spawn(stats::serve(stats.clone()));
    let t0 = Instant::now();
    let cap = {
        let (s1, s2) = (sh.clone(), sh.clone());
        Capture::start_with(
            hwnd,
            move |f| s1.on_frame(f),
            move || {
                info!("capture item closed (window gone)");
                s2.closed.send_replace(true);
            },
        )
        .context("start capture")?
    };
    // WGC raises `GraphicsCaptureItem.Closed` through the creating thread's message queue, so this
    // (main) thread pumps Win32 messages while tokio runs the pipeline on its workers.
    let main_thread = msgloop::thread_id();
    let sh2 = sh.clone();
    let task = rt.spawn(async move {
        let sh = sh2;
        let r = origin_main(&sh, a, id, pins, hwnd, info, t0).await;
        msgloop::quit(main_thread);
        r
    });
    msgloop::run();
    let res = rt
        .block_on(task)
        .unwrap_or_else(|e| Err(anyhow::anyhow!("origin task: {e}")));
    drop(cap);
    rt.shutdown_timeout(Duration::from_millis(500));
    res
}

#[allow(clippy::too_many_arguments)]
async fn origin_main(
    sh: &Arc<Shared>,
    a: OriginArgs,
    id: Identity,
    pins: wb_net::PinSet,
    hwnd: u64,
    info: WindowInfo,
    t0: Instant,
) -> Result<()> {
    {
        wait_first_frame(sh, Duration::from_secs(3)).await?;
        let ms = t0.elapsed().as_millis();
        if ms > 500 {
            warn!(ms, "first frame later than 500 ms");
        } else {
            info!(ms, "first frame");
        }
        let listener = wb_net::listen(a.listen, &id, pins).context("listen")?;
        let addr = listener.local_addr()?;
        tokio::spawn(timer_task(sh.clone(), a.verify));
        let (w, h) = {
            let l = lock(&sh.latest);
            (l.w, l.h)
        };
        info!(%addr, verify = a.verify, "listening");
        emit(serde_json::json!({
            "event": "listening", "addr": addr.to_string(), "hwnd": hwnd, "pid": info.pid,
            "width": w, "height": h, "client_offset": [info.client_offset.0, info.client_offset.1],
            "first_frame_ms": ms as u64,
        }));
        serve(sh, &listener, &id, &info, a.verify).await
    }
}

/// Minimal Win32 message loop for the origin's main thread.
mod msgloop {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
        TranslateMessage, WM_QUIT,
    };

    /// Current thread id; also makes sure the thread has a message queue (so `quit` cannot be lost).
    pub fn thread_id() -> u32 {
        let mut msg = MSG::default();
        // SAFETY: plain Win32 calls with a valid out pointer.
        unsafe {
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            GetCurrentThreadId()
        }
    }

    /// Pump messages until `quit` is posted to this thread.
    pub fn run() {
        let mut msg = MSG::default();
        // SAFETY: standard message loop on the calling thread.
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    pub fn quit(thread: u32) {
        // SAFETY: posting WM_QUIT to a thread id; failure (thread gone) is harmless.
        unsafe {
            let _ = PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}
