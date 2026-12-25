//! Native Wayland window sender (`org.freedesktop.portal.ScreenCast` + PipeWire/GStreamer).
//!
//! Used when `linux_origin::start_teleport_inner` finds no X11/Xwayland window on a Wayland
//! (`Backend::Portal`) session:
//! 1. Opens an `org.freedesktop.portal.ScreenCast` session over `zbus`, requests a `WINDOW`
//!    source (`types = 2`) with hidden cursor (`cursor_mode = 1`) and optional restore token.
//! 2. Calls `OpenPipeWireRemote` to obtain the PipeWire `OwnedFd` and `node_id`.
//! 3. Spawns `gst-launch-1.0 -q pipewiresrc fd=<fd> path=<node_id> ! videoconvert !
//!    video/x-raw,format=RGB ! pnmenc ! fdsink fd=1` and reads the first PPM (`P6`) frame
//!    **before** dialling or opening a `MUX_LEASES` stream on the peer (`01 §4`).
//! 4. Streams tiles (`TileGrid` + `Lz4Xor`) and optional `FfmpegEncoder` video with
//!    `SpawnFlags::VIEW_ONLY`.

use crate::common::{
    MsgReader, check_hello, control_kind, hello, negotiate_video, now_us, write_msg,
};
use crate::linux_origin::{
    OutboundLease, differing_tiles, find_mux_peer, lock, reg, resolve_target_peer,
};
use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufReader, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{info, warn};
use wb_codec::ffmpeg::FfmpegEncoder;
use wb_codec::video::{DEFAULT_FPS, VideoCodec, VideoParams, default_bitrate, fit_video_size};
use wb_core::ack::{MAX_PART_BYTES, MAX_UNACKED, TILE_OVERHEAD};
use wb_core::journal::ParkStrategy;
use wb_core::{AckWindow, Action, CodecMachine, CodecState, CodecTuning, TileGrid, tile_hash};
use wb_proto::msg::SpawnFlags;
use wb_proto::{BPP, Capabilities, Control, EndReason, Frame, FrameRef, Os, Tile, tile_grid};
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
const HEARTBEAT: Duration = Duration::from_millis(500);
const PEER_SILENCE: Duration = Duration::from_millis(1500);
const QUICK_TIMEOUT: Duration = Duration::from_secs(15);

fn request_path(unique_name: &str, token: &str) -> String {
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

type Results = HashMap<String, OwnedVariant>;

fn str_result(r: &Results, key: &str) -> Option<String> {
    String::try_from(r.get(key)?.try_clone().ok()?).ok()
}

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
        .call_method(Some(PORTAL), PORTAL_PATH, Some(SCREENCAST), method, body)
        .await
        .with_context(|| format!("ScreenCast {method}"))?;
    let _handle: OwnedObjectPath = reply.body().deserialize()?;
    let msg = tokio::time::timeout(timeout, stream.next())
        .await
        .map_err(|_| anyhow!("ScreenCast {method}: timed out after {timeout:?}"))?
        .ok_or_else(|| anyhow!("ScreenCast {method}: D-Bus stream ended"))??;
    let (code, results): (u32, Results) = msg
        .body()
        .deserialize()
        .with_context(|| format!("ScreenCast {method}: response"))?;
    match code {
        0 => Ok(results),
        1 => bail!("ScreenCast {method}: cancelled by user"),
        c => bail!("ScreenCast {method}: failed (code {c})"),
    }
}

fn have_gst_pipewire() -> bool {
    Command::new("gst-inspect-1.0")
        .arg("pipewiresrc")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

async fn open_screencast_window() -> Result<(zbus::Connection, OwnedObjectPath, OwnedFd, u32)> {
    if !have_gst_pipewire() {
        bail!(
            "Wayland ScreenCast requires gst-launch-1.0 + pipewiresrc (gstreamer pipewire plugin)"
        );
    }
    let conn = zbus::Connection::session()
        .await
        .context("connect session D-Bus")?;
    let avail: u32 = conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(SCREENCAST, "AvailableSourceTypes"),
        )
        .await
        .ok()
        .and_then(|m| m.body().deserialize::<OwnedVariant>().ok())
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    if avail & 2 == 0 {
        bail!(
            "org.freedesktop.portal.ScreenCast does not advertise WINDOW source (AvailableSourceTypes={avail:#x})"
        );
    }
    let cursor_modes: u32 = conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(SCREENCAST, "AvailableCursorModes"),
        )
        .await
        .ok()
        .and_then(|m| m.body().deserialize::<OwnedVariant>().ok())
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);

    let pid = std::process::id();
    let t1 = format!("wbsc_a{pid}");
    let t_sess = format!("wbsc_s{pid}");
    let mut o: HashMap<&str, Variant<'_>> = HashMap::new();
    o.insert("handle_token", Variant::from(t1.as_str()));
    o.insert("session_handle_token", Variant::from(t_sess.as_str()));
    let r = portal_request(&conn, "CreateSession", &t1, &(o,), QUICK_TIMEOUT).await?;
    let sess_str = str_result(&r, "session_handle")
        .ok_or_else(|| anyhow!("ScreenCast CreateSession returned no session_handle"))?;
    let session = OwnedObjectPath::try_from(sess_str).context("invalid session_handle")?;

    let restore_tok = std::env::var("WB_WAYLAND_RESTORE_TOKEN").ok();
    let t2 = format!("wbsc_b{pid}");
    let mut o: HashMap<&str, Variant<'_>> = HashMap::new();
    o.insert("handle_token", Variant::from(t2.as_str()));
    o.insert("types", Variant::from(2u32)); // WINDOW
    o.insert("multiple", Variant::from(false));
    if cursor_modes & 1 != 0 {
        o.insert("cursor_mode", Variant::from(1u32)); // Hidden
    }
    if let Some(tok) = restore_tok
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        o.insert("persist_mode", Variant::from(2u32));
        o.insert("restore_token", Variant::from(tok));
    }
    portal_request(
        &conn,
        "SelectSources",
        &t2,
        &(ObjectPath::from(&session), o),
        QUICK_TIMEOUT,
    )
    .await?;

    let timeout_secs = std::env::var("WB_PORTAL_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(60);
    let t3 = format!("wbsc_c{pid}");
    let mut o: HashMap<&str, Variant<'_>> = HashMap::new();
    o.insert("handle_token", Variant::from(t3.as_str()));
    let r = portal_request(
        &conn,
        "Start",
        &t3,
        &(ObjectPath::from(&session), "", o),
        Duration::from_secs(timeout_secs),
    )
    .await?;

    let streams_v = r
        .get("streams")
        .ok_or_else(|| anyhow!("ScreenCast Start returned no streams"))?
        .try_clone()
        .context("clone streams variant")?;
    let streams: Vec<(u32, HashMap<String, OwnedVariant>)> =
        Vec::try_from(streams_v).context("parse ScreenCast streams")?;
    let node_id = streams
        .first()
        .map(|(id, _)| *id)
        .ok_or_else(|| anyhow!("ScreenCast Start returned empty streams list"))?;

    let opts: HashMap<&str, Variant<'_>> = HashMap::new();
    let reply = conn
        .call_method(
            Some(PORTAL),
            PORTAL_PATH,
            Some(SCREENCAST),
            "OpenPipeWireRemote",
            &(ObjectPath::from(&session), opts),
        )
        .await
        .context("ScreenCast OpenPipeWireRemote")?;
    let fd: zbus::OwnedFd = reply
        .body()
        .deserialize()
        .context("OpenPipeWireRemote fd")?;
    Ok((conn, session, OwnedFd::from(fd), node_id))
}

/// Read one binary PPM (`P6`) frame from `r` and write tightly packed opaque BGRA (`[b, g, r, 255]`)
/// into `bgra_out`. Returns `Ok(None)` on clean EOF before a frame starts.
pub fn read_ppm_bgra_frame<R: Read>(
    r: &mut R,
    bgra_out: &mut Vec<u8>,
) -> std::io::Result<Option<(u32, u32)>> {
    let mut tokens: Vec<String> = Vec::with_capacity(4);
    let mut cur = String::new();
    let mut byte = [0u8; 1];
    while tokens.len() < 4 {
        match r.read(&mut byte)? {
            0 => {
                if tokens.is_empty() && cur.is_empty() {
                    return Ok(None);
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated PPM header",
                ));
            }
            _ => {
                let b = byte[0];
                if b == b'#' {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                    // Skip comment until newline.
                    while r.read(&mut byte)? > 0 && byte[0] != b'\n' {}
                } else if b.is_ascii_whitespace() {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                } else {
                    cur.push(b as char);
                }
            }
        }
    }
    if tokens[0] != "P6" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("expected P6 PPM, got {:?}", tokens[0]),
        ));
    }
    let w: u32 = tokens[1]
        .parse()
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad PPM width"))?;
    let h: u32 = tokens[2]
        .parse()
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad PPM height"))?;
    let maxval: u32 = tokens[3]
        .parse()
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad PPM maxval"))?;
    if maxval != 255 || w == 0 || h == 0 || w > 16384 || h > 16384 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unsupported PPM dimensions or maxval",
        ));
    }
    let rgb_len = (w as usize) * (h as usize) * 3;
    let mut rgb = vec![0u8; rgb_len];
    r.read_exact(&mut rgb)?;
    bgra_out.resize((w as usize) * (h as usize) * BPP, 0);
    for (src, dst) in rgb
        .as_chunks::<3>()
        .0
        .iter()
        .zip(bgra_out.as_chunks_mut::<4>().0)
    {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 0xFF;
    }
    Ok(Some((w, h)))
}

fn spawn_pipewire_gst(pw_fd: OwnedFd, node_id: u32) -> Result<Child> {
    let raw = pw_fd.as_raw_fd();
    let mut cmd = Command::new("gst-launch-1.0");
    cmd.args([
        "-q",
        "pipewiresrc",
        &format!("fd={raw}"),
        &format!("path={node_id}"),
        "do-timestamp=true",
        "!",
        "videoconvert",
        "!",
        "video/x-raw,format=RGB",
        "!",
        "pnmenc",
        "!",
        "fdsink",
        "fd=1",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    // SAFETY: `pre_exec` only clears FD_CLOEXEC on `raw` in the forked child before exec.
    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(raw, libc::F_GETFD);
            if flags >= 0 {
                let _ = libc::fcntl(raw, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }
    let child = cmd.spawn().context("spawn gst-launch-1.0 pipewiresrc")?;
    drop(pw_fd);
    Ok(child)
}

pub async fn start_wayland_teleport(
    title: Option<String>,
    park: ParkStrategy,
    peer: Option<String>,
) -> Result<Value> {
    let (verify, no_video, testbed) = {
        let r = lock(reg());
        (r.verify, r.no_video, r.testbed.clone())
    };
    let (dbus_conn, session_path, pw_fd, node_id) = open_screencast_window().await?;
    let mut child = match spawn_pipewire_gst(pw_fd, node_id) {
        Ok(c) => c,
        Err(e) => {
            let _ = dbus_conn
                .call_method(
                    Some(PORTAL),
                    session_path.as_str(),
                    Some("org.freedesktop.portal.Session"),
                    "Close",
                    &(),
                )
                .await;
            return Err(e);
        }
    };
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("gst-launch-1.0 stdout missing"))?;
    let mut reader = BufReader::new(stdout);
    let mut first_bgra = Vec::new();
    let first_dim = tokio::task::spawn_blocking(move || {
        let res = read_ppm_bgra_frame(&mut reader, &mut first_bgra);
        (reader, first_bgra, res)
    })
    .await
    .context("join initial Wayland frame read")?;
    let (mut reader, first_bgra, first_res) = first_dim;
    let (first_w, first_h) = match first_res {
        Ok(Some(dim)) => dim,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Wayland ScreenCast stream ended before first frame");
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e).context("read initial Wayland ScreenCast frame");
        }
    };

    let (id, pins, _peer_name, peer_addr, edge) =
        resolve_target_peer(peer.as_deref(), testbed.as_deref())?;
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
    let (peer_dev_name, peer_caps, conn, control_send, control_recv, close_on_end, pre_frames_send) =
        if let Some(mp) = mux_hit {
            (mp.device_name, mp.caps, mp.conn, None, None, false, None)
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
            (
                peer_hello.device_name,
                peer_hello.capabilities,
                sess.conn,
                Some(sess.control_send),
                Some(sess.control_recv),
                true,
                None::<quinn::SendStream>,
            )
        };

    let wire: u64 = rand::random();
    let lease_hex = format!("{wire:016x}");
    let display_title = title.unwrap_or_else(|| format!("Wayland Window ({node_id})"));
    let spawn = Control::WindowSpawn {
        lease_id: wire,
        origin_name: crate::common::device_name(),
        origin_os: Os::Linux,
        process_name: "wayland-screencast".into(),
        title: display_title.clone(),
        width: first_w,
        height: first_h,
        y_ratio: 0.5,
        edge,
        flags: SpawnFlags::VIEW_ONLY,
    };
    let (mut control_send, mut control_recv, frames_send) = match (control_send, control_recv) {
        (Some(cs), Some(cr)) => {
            let fs = match pre_frames_send {
                Some(f) => f,
                None => conn.open_uni().await.context("open frame stream")?,
            };
            (cs, cr, fs)
        }
        _ => wb_net::open_mux_lease(&conn, wire)
            .await
            .context("open mux lease")?,
    };
    write_msg(&mut control_send, &spawn).await?;

    let (stop_tx, mut stop_rx) = mpsc::unbounded_channel::<EndReason>();
    lock(reg()).leases.insert(
        wire,
        OutboundLease {
            lease_id: lease_hex.clone(),
            xid: node_id,
            pid: 0,
            title: display_title,
            process: "wayland-screencast".into(),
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
        let (cap_tx, mut cap_rx) = mpsc::channel::<(u32, u32, Vec<u8>, u64)>(2);
        let stop_cap = Arc::new(AtomicBool::new(false));
        let stop_cap_th = stop_cap.clone();
        let _ = cap_tx.try_send((first_w, first_h, first_bgra, now_us()));
        std::thread::Builder::new()
            .name(format!("wb-wl-cap-{lease_hex_bg}"))
            .spawn(move || {
                let mut buf = Vec::new();
                while !stop_cap_th.load(Ordering::Relaxed) {
                    match read_ppm_bgra_frame(&mut reader, &mut buf) {
                        Ok(Some((w, h))) => {
                            let _ = cap_tx.try_send((w, h, std::mem::take(&mut buf), now_us()));
                        }
                        _ => break,
                    }
                }
            })
            .ok();

        let mut ctl_reader = MsgReader::<Control>::new(&mut control_recv);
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
            motion_lossy: negotiated_video.is_some(),
            ..CodecTuning::default()
        });
        let mut frame_seq = 0u64;
        let mut enc: Option<FfmpegEncoder> = None;
        let mut scaled_buf: Vec<u8> = Vec::new();
        let mut view_size = (0u32, 0u32);
        let mut peer_vcap = (4096u32, 2304u32, DEFAULT_FPS);
        let mut force_idr = true;
        let mut frames_send = frames_send;

        let notify_peer = loop {
            let machine_deadline = machine.next_deadline();
            tokio::select! {
                msg = ctl_reader.next() => match msg {
                    Ok(Some(m)) => {
                        last_rx = Instant::now();
                        match m {
                            Control::Heartbeat { seq, sent_us } => {
                                let _ = write_msg(&mut control_send, &Control::HeartbeatAck {
                                    seq, echo_sent_us: sent_us, recv_us: now_us(),
                                }).await;
                            }
                            Control::FrameAck { frame_seq: a, .. } => acks.on_ack(a),
                            Control::VideoCap { max_width, max_height, max_fps } if max_width > 0 && max_height > 0 => {
                                peer_vcap = (max_width, max_height, u32::from(max_fps.max(1)));
                            }
                            Control::ViewSize { width, height, .. } => {
                                view_size = (width.min(16_384), height.min(16_384));
                            }
                            Control::KeyframeRequest { .. } => force_idr = true,
                            Control::LeaseEnd { .. } => break None,
                            Control::Panic => break Some(EndReason::UserReturn),
                            _ => {}
                        }
                    }
                    _ => break None,
                },
                _ = async {
                    if let Some(dl) = machine_deadline {
                        tokio::time::sleep_until(dl.into()).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if let Some(Action::Settle { .. }) = machine.on_timer(Instant::now()) {
                        machine.set_motion_lossy(negotiated_video.is_some());
                        let (w, h) = mirror_dim;
                        if w > 0 && h > 0 && latest_data.len() == mirror.len() {
                            let diff = differing_tiles(&latest_data, &mirror, w, h);
                            if !diff.is_empty()
                                && let Some(fref) = FrameRef::new(w, h, &latest_data)
                            {
                                let prev_ref = FrameRef::new(w, h, &mirror);
                                let tiles = diff.iter().map(|&(tx, ty)| match prev_ref {
                                    Some(pr) => wb_codec::encode_tile_delta(&fref, &pr, tx, ty),
                                    None => wb_codec::encode_tile(&fref, tx, ty),
                                }).collect();
                                mirror.copy_from_slice(&latest_data);
                                frame_seq += 1;
                                acks.on_sent(frame_seq, 1);
                                let _ = write_msg(&mut frames_send, &Frame::TileBatch {
                                    frame_seq, capture_us: now_us(), width: w, height: h, tiles, settle: true,
                                }).await;
                            }
                        }
                    }
                }
                cap = cap_rx.recv(), if acks.in_flight() < MAX_UNACKED => {
                    let Some((w, h, data, cap_us)) = cap else {
                        break Some(EndReason::AppExited);
                    };
                    let Some(fref) = FrameRef::new(w, h, &data) else { continue };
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
                    let dirty = grid.as_mut().expect("set").diff(&fref, None);
                    if dirty.is_empty() && !resized { continue; }
                    latest_data.copy_from_slice(&data);
                    let before_state = machine.state();
                    let action = machine.on_frame(Instant::now(), &dirty);
                    if before_state != CodecState::Motion && machine.state() == CodecState::Motion {
                        force_idr = true;
                    }
                    if machine.state() == CodecState::Motion
                        && let Some(codec) = negotiated_video
                        && !resized
                    {
                        let lim_w = if view_size.0 > 0 { view_size.0.min(peer_vcap.0) } else { peer_vcap.0 };
                        let lim_h = if view_size.1 > 0 { view_size.1.min(peer_vcap.1) } else { peer_vcap.1 };
                        let target = fit_video_size(w, h, lim_w, lim_h);
                        if target.0 >= 64 && target.1 >= 64 {
                            if enc.as_ref().is_none_or(|e| (e.params().width, e.params().height) != target) {
                                force_idr = true;
                                enc = FfmpegEncoder::new(VideoParams {
                                    codec, width: target.0, height: target.1, fps: peer_vcap.2,
                                    bitrate_bps: default_bitrate(target.0, target.1, peer_vcap.2, 80_000_000),
                                    chroma_444,
                                }).ok();
                                if enc.is_none() { machine.set_motion_lossy(false); }
                            }
                            if let Some(e) = enc.as_mut() {
                                let enc_src: &[u8] = if target == (w, h) {
                                    &data
                                } else {
                                    wb_codec::video::bgra_scale_into(&data, w, h, &mut scaled_buf, target.0, target.1);
                                    &scaled_buf
                                };
                                if let Ok(Some(au)) = e.encode_bgra(enc_src, std::mem::take(&mut force_idr)) {
                                    frame_seq += 1;
                                    acks.on_sent(frame_seq, 1);
                                    let _ = write_msg(&mut frames_send, &Frame::Video {
                                        frame_seq, capture_us: cap_us, codec, keyframe: au.keyframe, data: au.data,
                                    }).await;
                                    continue;
                                }
                            }
                        } else {
                            machine.set_motion_lossy(false);
                        }
                    }
                    let (cols, rows) = tile_grid(w, h);
                    let coords: Vec<(u16, u16)> = if resized {
                        (0..rows).flat_map(|ty| (0..cols).map(move |tx| (tx as u16, ty as u16))).collect()
                    } else {
                        match action { Action::SendTiles { tiles, .. } => tiles.iter().collect(), _ => dirty.iter().collect() }
                    };
                    let prev_ref = FrameRef::new(w, h, &mirror);
                    let mut tiles = Vec::with_capacity(coords.len());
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
                    frame_seq += 1;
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
                    if !cur_part.is_empty() { parts.push(cur_part); }
                    let part_count = parts.len().max(1);
                    acks.on_sent(frame_seq, part_count as u32);
                    for (idx, part) in parts.into_iter().enumerate() {
                        let _ = write_msg(&mut frames_send, &Frame::TileBatch {
                            frame_seq, capture_us: cap_us, width: w, height: h, tiles: part, settle: idx + 1 == part_count,
                        }).await;
                    }
                    if verify {
                        let mf = FrameRef::new(w, h, &mirror).expect("mirror sized");
                        let hashes: Vec<u64> = (0..rows).flat_map(|ty| (0..cols).map(move |tx| tile_hash(&mf, tx, ty))).collect();
                        let _ = write_msg(&mut control_send, &Control::VerifyHashes { lease_id: wire, frame_seq, tile_hashes: hashes }).await;
                    }
                }
                reason = stop_rx.recv() => break Some(reason.unwrap_or(EndReason::UserReturn)),
                _ = hb.tick() => {
                    hb_seq = hb_seq.wrapping_add(1);
                    if write_msg(&mut control_send, &Control::Heartbeat { seq: hb_seq, sent_us: now_us() }).await.is_err() {
                        break None;
                    }
                }
                _ = tokio::time::sleep_until((last_rx + PEER_SILENCE).into()) => {
                    warn!(lease_id = %lease_hex_bg, "viewer silent for 1.5 s: ending Wayland ScreenCast lease");
                    break None;
                }
            }
        };
        stop_cap.store(true, Ordering::Relaxed);
        let _ = child.kill();
        let _ = child.wait();
        let _ = dbus_conn
            .call_method(
                Some(PORTAL),
                session_path.as_str(),
                Some("org.freedesktop.portal.Session"),
                "Close",
                &(),
            )
            .await;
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
        lock(reg()).leases.remove(&wire);
        info!(
            lease_id = format_args!("{wire:016x}"),
            "Wayland ScreenCast lease ended"
        );
    });

    info!(lease_id = %lease_hex, node_id, peer = %peer_dev_name, "Wayland window teleported (view-only)");
    Ok(json!({
        "ok": true,
        "lease_id": lease_hex,
        "node_id": node_id,
        "peer": peer_dev_name,
        "view_only": true,
        "video": video_label,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ppm_reader_handles_comments_rgb_to_bgra_and_resize() {
        let mut stream = Vec::new();
        stream.extend_from_slice(b"P6\n# comment\n2 1\n255\n");
        stream.extend_from_slice(&[10, 20, 30, 40, 50, 60]);
        stream.extend_from_slice(b"P6 1 1 255\n");
        stream.extend_from_slice(&[1, 2, 3]);
        let mut cur = std::io::Cursor::new(stream);
        let mut bgra = Vec::new();
        assert_eq!(
            read_ppm_bgra_frame(&mut cur, &mut bgra).unwrap(),
            Some((2, 1))
        );
        assert_eq!(bgra, vec![30, 20, 10, 255, 60, 50, 40, 255]);
        assert_eq!(
            read_ppm_bgra_frame(&mut cur, &mut bgra).unwrap(),
            Some((1, 1))
        );
        assert_eq!(bgra, vec![3, 2, 1, 255]);
        assert_eq!(read_ppm_bgra_frame(&mut cur, &mut bgra).unwrap(), None);
    }

    #[test]
    fn gstreamer_videotestsrc_pnmenc_pipeline_produces_frames() {
        let has_gst = Command::new("gst-inspect-1.0")
            .arg("pnmenc")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !has_gst {
            return;
        }
        let mut child = Command::new("gst-launch-1.0")
            .args([
                "-q",
                "videotestsrc",
                "num-buffers=3",
                "!",
                "video/x-raw,width=128,height=96,format=RGB",
                "!",
                "pnmenc",
                "!",
                "fdsink",
                "fd=1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn gst-launch-1.0");
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut bgra = Vec::new();
        let mut count = 0;
        while let Some((w, h)) = read_ppm_bgra_frame(&mut reader, &mut bgra).unwrap() {
            assert_eq!((w, h), (128, 96));
            assert_eq!(bgra.len(), 128 * 96 * 4);
            count += 1;
        }
        assert_eq!(count, 3);
        let _ = child.wait();
    }
}
