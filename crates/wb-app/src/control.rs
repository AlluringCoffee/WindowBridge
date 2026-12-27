//! Local control endpoint: one JSON request line → one JSON reply line, then the server closes.
//! Windows: named pipe `\\.\pipe\windowbridge-control` (remote clients rejected); Unix: socket
//! `$XDG_RUNTIME_DIR/windowbridge-control.sock` (the runtime dir is private to the user). Used by
//! `teleport`, `return`, `status` and `shutdown`.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;
use tokio::sync::oneshot;
use wb_core::journal::ParkStrategy;

/// Optional `WB_INSTANCE` isolation suffix (`""` when unset; `"-<sanitized>"` when set) so
/// test/soak harnesses never collide with an installed WindowBridge instance's control pipe/socket.
pub fn instance_suffix_from(raw: Option<&str>) -> String {
    let Some(s) = raw else {
        return String::new();
    };
    let clean: String = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(48)
        .collect();
    if clean.is_empty() {
        String::new()
    } else {
        format!("-{clean}")
    }
}

pub fn instance_suffix() -> String {
    instance_suffix_from(std::env::var("WB_INSTANCE").ok().as_deref())
}

#[cfg(windows)]
pub fn pipe_name() -> String {
    format!(r"\\.\pipe\windowbridge-control{}", instance_suffix())
}

#[cfg(windows)]
pub fn viewer_pipe_name() -> String {
    format!(r"\\.\pipe\windowbridge-viewer-control{}", instance_suffix())
}

const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Teleport {
        title: Option<String>,
        pid: Option<u32>,
        park: ParkStrategy,
        /// Target peer by name (default: any connected viewer with a free slot).
        #[serde(default)]
        peer: Option<String>,
    },
    Return {
        lease: Option<String>,
        #[serde(default)]
        all: bool,
    },
    Status,
    Shutdown,
    // ---- Desk mode (P1); answered by [`crate::desk`] (`not_desk_mode` in testbed mode). ----
    /// Computers seen on the LAN.
    Discover,
    /// Open a pairing window; the reply carries the PIN (local control endpoint only).
    PairShow,
    PairStatus,
    PairCancel,
    /// Pair with another computer that shows a PIN. `side`: where that computer is relative to
    /// this one.
    PairJoin {
        #[serde(default)]
        device: Option<String>,
        #[serde(default)]
        addr: Option<String>,
        pin: crate::desk::Secret,
        #[serde(default)]
        side: crate::desk::file::Side,
    },
    Members,
    Forget {
        device: String,
    },
    SetSide {
        device: String,
        side: crate::desk::file::Side,
    },
    /// Rename this computer (re-advertised; peers see it on their next connection).
    Rename {
        name: String,
    },
    /// Phase 3: read the 2D screen map, edge-crossing tuning and hotkey bindings.
    GetMap,
    /// Phase 3: update the 2D screen map + per-machine switches (replicated live to peers).
    SetMap {
        nodes: Vec<wb_proto::DeskNodeWire>,
        #[serde(default)]
        dead_corners_px: Option<u32>,
        #[serde(default)]
        crossing_delay_ms: Option<u32>,
    },
    /// Phase 3: replace custom hotkey bindings (validated for chord conflicts).
    SetHotkeys {
        bindings: Vec<wb_core::hotkeys::HotkeyBinding>,
    },
    /// Phase 3: flash each computer's slot + name banner on its screen.
    Identify,
    /// Phase 3: emergency return-every-window & release-every-key across all connected computers.
    Panic,
}

impl Request {
    /// Answered by the desk, not by the agent's control loop.
    pub fn is_desk(&self) -> bool {
        matches!(
            self,
            Request::Discover
                | Request::PairShow
                | Request::PairStatus
                | Request::PairCancel
                | Request::PairJoin { .. }
                | Request::Members
                | Request::Forget { .. }
                | Request::SetSide { .. }
                | Request::Rename { .. }
                | Request::GetMap
                | Request::SetMap { .. }
                | Request::SetHotkeys { .. }
                | Request::Identify
        )
    }
}

/// Debug/harness requests to the **viewer** role (`windowbridge input`, `windowbridge pip-size`;
/// `06 §4`). They live on their own endpoint ([`PIPE_VIEWER`] / `windowbridge-viewer-control.sock`)
/// so [`Request`] stays the agent's control vocabulary.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ViewerRequest {
    /// Feed synthetic PiP-pixel, winit-like events into the PiP's real input mapper.
    Input {
        /// Lease id (hex); default: the only / newest lease.
        #[serde(default)]
        lease: Option<String>,
        /// One event or `{"batch": [...]}` (see [`parse_synth`]).
        json: String,
    },
    /// Resize the PiP window (to `scale` x the source size, or `size` physical pixels).
    PipSize {
        #[serde(default)]
        lease: Option<String>,
        #[serde(default)]
        scale: Option<f64>,
        #[serde(default)]
        size: Option<(u32, u32)>,
    },
    /// Resize the PiP like an interactive user resize: `size` is the new picture size in physical
    /// pixels (window = picture + title bar). Unlike `PipSize` this sends `ResizeRequest`s.
    PipResize {
        #[serde(default)]
        lease: Option<String>,
        size: (u32, u32),
    },
    /// Debug (M7): RGB of the next decoded video picture at the given source (capture) pixels,
    /// converted with `wb_codec::video::nv12_to_rgb`. Pixel values only, no titles.
    VideoPixels {
        #[serde(default)]
        lease: Option<String>,
        points: Vec<(u32, u32)>,
    },
}

/// One request handed to the agent's control loop.
pub struct Incoming<R = Request> {
    pub req: R,
    pub reply: oneshot::Sender<Value>,
}

/// Read one request line from `conn`, hand it to the control loop, write the reply line.
async fn handle_conn<R, S>(conn: S, deliver: impl Fn(Incoming<R>), flushed: impl Fn(&R, &Value))
where
    R: serde::de::DeserializeOwned + Clone,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let mut rd = BufReader::new(conn);
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(5), async {
        let mut limited = (&mut rd).take(MAX_LINE as u64);
        limited.read_line(&mut line).await
    })
    .await;
    let (req, reply) = match read {
        Ok(Ok(n)) if n > 0 => match serde_json::from_str::<R>(line.trim()) {
            Ok(req) => {
                let (tx, rx) = oneshot::channel();
                deliver(Incoming {
                    req: req.clone(),
                    reply: tx,
                });
                let v = match tokio::time::timeout(Duration::from_secs(30), rx).await {
                    Ok(Ok(v)) => v,
                    Ok(Err(_)) => json!({"ok": false, "error": "agent dropped the request"}),
                    Err(_) => json!({"ok": false, "error": "agent did not answer within 30 s"}),
                };
                (Some(req), v)
            }
            Err(e) => (
                None,
                json!({"ok": false, "code": "bad_request", "error": format!("bad request: {e}")}),
            ),
        },
        _ => (
            None,
            json!({"ok": false, "code": "bad_request", "error": "no request line"}),
        ),
    };
    let mut conn = rd.into_inner();
    let body = format!("{reply}\n");
    let wrote = conn.write_all(body.as_bytes()).await.is_ok() && conn.flush().await.is_ok();
    if wrote && let Some(req) = &req {
        flushed(req, &reply);
    }
    // Wait for the client to close (it reads one line) so the reply is not discarded.
    let mut b = [0u8; 16];
    let _ = tokio::time::timeout(Duration::from_secs(2), conn.read(&mut b)).await;
}

/// Creates the first pipe instance (fails if another process owns the name). Must be called
/// inside a tokio runtime context.
#[cfg(windows)]
pub fn bind() -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    bind_at(&pipe_name())
}

/// [`bind`] for the viewer debug endpoint.
#[cfg(windows)]
pub fn bind_viewer() -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    bind_at(&viewer_pipe_name())
}

#[cfg(windows)]
fn bind_at(name: &str) -> Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    tokio::net::windows::named_pipe::ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(name)
        .with_context(|| format!("create {name} (another instance running?)"))
}

/// Serves the pipe forever. `deliver` forwards a request to the control loop; `flushed` is
/// called after a reply was written (used by the test hooks to act right after the reply).
#[cfg(windows)]
pub async fn serve(
    first: tokio::net::windows::named_pipe::NamedPipeServer,
    deliver: impl Fn(Incoming) + Send + Sync + Clone + 'static,
    flushed: impl Fn(&Request, &Value) + Send + Sync + Clone + 'static,
) {
    serve_at(pipe_name(), first, deliver, flushed).await
}

/// [`serve`] for [`ViewerRequest`]s on the viewer debug pipe.
#[cfg(windows)]
pub async fn serve_viewer(
    first: tokio::net::windows::named_pipe::NamedPipeServer,
    deliver: impl Fn(Incoming<ViewerRequest>) + Send + Sync + Clone + 'static,
) {
    serve_at(
        viewer_pipe_name(),
        first,
        deliver,
        |_: &ViewerRequest, _: &Value| {},
    )
    .await
}

#[cfg(windows)]
async fn serve_at<R>(
    name: String,
    first: tokio::net::windows::named_pipe::NamedPipeServer,
    deliver: impl Fn(Incoming<R>) + Send + Sync + Clone + 'static,
    flushed: impl Fn(&R, &Value) + Send + Sync + Clone + 'static,
) where
    R: serde::de::DeserializeOwned + Clone + Send + 'static,
{
    use tokio::net::windows::named_pipe::ServerOptions;
    let mut server = first;
    loop {
        if let Err(e) = server.connect().await {
            tracing::warn!("control pipe connect: {e}");
            continue;
        }
        let conn = server;
        server = match ServerOptions::new()
            .reject_remote_clients(true)
            .create(&name)
        {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("control pipe: {e}");
                return;
            }
        };
        let (deliver, flushed) = (deliver.clone(), flushed.clone());
        tokio::spawn(handle_conn(conn, deliver, flushed));
    }
}

/// Unix control socket path.
#[cfg(unix)]
pub fn socket_path() -> std::path::PathBuf {
    runtime_dir().join(format!("windowbridge-control{}.sock", instance_suffix()))
}

/// Unix viewer debug socket path (`input`, `pip-size`, `pip-resize`).
#[cfg(unix)]
pub fn viewer_socket_path() -> std::path::PathBuf {
    runtime_dir().join(format!(
        "windowbridge-viewer-control{}.sock",
        instance_suffix()
    ))
}

#[cfg(unix)]
fn runtime_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// Bind the Unix control socket. The caller must already be the single instance (the Linux agent
/// owns its D-Bus name first), so a stale socket file is replaced.
#[cfg(unix)]
pub fn bind() -> Result<tokio::net::UnixListener> {
    bind_at(&socket_path())
}

/// [`bind`] for the viewer debug socket.
#[cfg(unix)]
pub fn bind_viewer() -> Result<tokio::net::UnixListener> {
    bind_at(&viewer_socket_path())
}

#[cfg(unix)]
fn bind_at(p: &std::path::Path) -> Result<tokio::net::UnixListener> {
    let _ = std::fs::remove_file(p);
    tokio::net::UnixListener::bind(p).with_context(|| format!("bind {}", p.display()))
}

/// Serves the Unix control socket forever (see the Windows `serve`).
#[cfg(unix)]
pub async fn serve(
    listener: tokio::net::UnixListener,
    deliver: impl Fn(Incoming) + Send + Sync + Clone + 'static,
    flushed: impl Fn(&Request, &Value) + Send + Sync + Clone + 'static,
) {
    serve_at(listener, deliver, flushed).await
}

/// [`serve`] for [`ViewerRequest`]s.
#[cfg(unix)]
pub async fn serve_viewer(
    listener: tokio::net::UnixListener,
    deliver: impl Fn(Incoming<ViewerRequest>) + Send + Sync + Clone + 'static,
) {
    serve_at(listener, deliver, |_: &ViewerRequest, _: &Value| {}).await
}

#[cfg(unix)]
async fn serve_at<R>(
    listener: tokio::net::UnixListener,
    deliver: impl Fn(Incoming<R>) + Send + Sync + Clone + 'static,
    flushed: impl Fn(&R, &Value) + Send + Sync + Clone + 'static,
) where
    R: serde::de::DeserializeOwned + Clone + Send + 'static,
{
    loop {
        match listener.accept().await {
            Ok((conn, _)) => {
                let (deliver, flushed) = (deliver.clone(), flushed.clone());
                tokio::spawn(handle_conn(conn, deliver, flushed));
            }
            Err(e) => {
                tracing::warn!("control socket accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Client: send one request, return the reply (blocking; retries a busy pipe for 3 s).
#[cfg(windows)]
pub fn request(req: &Request) -> Result<Value> {
    request_pipe(&pipe_name(), req)
}

/// Client for the viewer debug endpoint (`input`, `pip-size`, `pip-resize`).
#[cfg(windows)]
pub fn request_viewer(req: &ViewerRequest) -> Result<Value> {
    request_pipe(&viewer_pipe_name(), req)
}

#[cfg(windows)]
fn request_pipe(pipe: &str, req: &impl Serialize) -> Result<Value> {
    use std::io::{BufRead, Write};
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut f = loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(pipe)
        {
            Ok(f) => break f,
            // ERROR_PIPE_BUSY: another client is being served; retry briefly.
            Err(e) if e.raw_os_error() == Some(231) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e).with_context(|| format!("no agent running ({pipe})")),
        }
    };
    let line = serde_json::to_string(req)?;
    f.write_all(format!("{line}\n").as_bytes())
        .context("write request")?;
    f.flush()?;
    let mut reply = String::new();
    std::io::BufReader::new(f)
        .read_line(&mut reply)
        .context("read reply")?;
    if reply.trim().is_empty() {
        bail!("empty reply from the agent");
    }
    serde_json::from_str(reply.trim()).context("parse reply")
}

/// Client (Unix): send one request over the control socket, return the reply.
#[cfg(unix)]
pub fn request(req: &Request) -> Result<Value> {
    request_socket(&socket_path(), req)
}

/// Client for the viewer debug socket (`input`, `pip-size`, `pip-resize`).
#[cfg(unix)]
pub fn request_viewer(req: &ViewerRequest) -> Result<Value> {
    request_socket(&viewer_socket_path(), req)
}

#[cfg(unix)]
fn request_socket(p: &std::path::Path, req: &impl Serialize) -> Result<Value> {
    use std::io::{BufRead, Write};
    let mut s = std::os::unix::net::UnixStream::connect(p)
        .with_context(|| format!("no agent running ({})", p.display()))?;
    s.set_read_timeout(Some(Duration::from_secs(35)))?;
    let line = serde_json::to_string(req)?;
    s.write_all(format!("{line}\n").as_bytes())
        .context("write request")?;
    s.flush()?;
    let mut reply = String::new();
    std::io::BufReader::new(s)
        .read_line(&mut reply)
        .context("read reply")?;
    if reply.trim().is_empty() {
        bail!("empty reply from the agent");
    }
    serde_json::from_str(reply.trim()).context("parse reply")
}

/// Print the reply as one JSON line; error (exit 1) unless `"ok": true`.
pub fn print_reply(v: &Value) -> Result<()> {
    println!("{v}");
    if v.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        bail!(
            "{}",
            v.get("error")
                .and_then(Value::as_str)
                .unwrap_or("request failed")
        )
    }
}

/// One synthetic PiP-pixel event and how long to wait before applying it.
#[derive(Debug, Clone, PartialEq)]
pub struct SynthStep {
    pub delay_ms: u64,
    pub raw: wb_render::RawInput,
}

fn pair(v: &Value, what: &str) -> Result<(f64, f64)> {
    match v.as_array().map(Vec::as_slice) {
        Some([a, b]) => Ok((
            a.as_f64()
                .with_context(|| format!("{what}: not a number"))?,
            b.as_f64()
                .with_context(|| format!("{what}: not a number"))?,
        )),
        _ => bail!("{what}: expected [x, y]"),
    }
}

fn parse_button(s: &str) -> Result<wb_proto::msg::Button> {
    use wb_proto::msg::Button;
    Ok(match s.to_ascii_lowercase().as_str() {
        "left" => Button::Left,
        "right" => Button::Right,
        "middle" => Button::Middle,
        "x1" | "back" => Button::X1,
        "x2" | "forward" => Button::X2,
        o => bail!("unknown button {o:?}"),
    })
}

fn parse_mods(v: Option<&Value>) -> Result<wb_proto::msg::Mods> {
    use wb_proto::msg::Mods;
    let mut m = Mods::empty();
    for e in v.and_then(Value::as_array).into_iter().flatten() {
        match e.as_str().map(str::to_ascii_lowercase).as_deref() {
            Some("shift") => m |= Mods::SHIFT,
            Some("ctrl" | "control") => m |= Mods::CTRL,
            Some("alt") => m |= Mods::ALT,
            Some("meta" | "super" | "win") => m |= Mods::META,
            o => bail!("unknown modifier {o:?}"),
        }
    }
    Ok(m)
}

/// Parse a debug `input` event (PiP pixels, winit-like) into mapper steps. Forms (each may carry
/// `"delay_ms"`, applied before it):
/// `{"move":[px,py]}`, `{"button":"left","pressed":true,"at":[px,py]}`,
/// `{"wheel":[dx,dy],"unit":"line"|"pixel","at":[px,py]}`,
/// `{"key":"KeyA","pressed":true,"text":"a","mods":["ctrl"],"repeat":false}` (`"hid":N` instead of
/// a winit key name works too), `{"ime_commit":"..."}`, `{"leave":true}` and
/// `{"batch":[ev, ...]}`. `"at"` first moves the pointer there, like a real cursor would.
pub fn parse_synth(json: &str) -> Result<Vec<SynthStep>> {
    let v: Value = serde_json::from_str(json).context("event is not valid JSON")?;
    let mut out = Vec::new();
    parse_synth_value(&v, &mut out, 0)?;
    if out.is_empty() {
        bail!("no events");
    }
    Ok(out)
}

fn key_step(o: &serde_json::Map<String, Value>, hid: u16, delay_ms: u64) -> Result<SynthStep> {
    Ok(SynthStep {
        delay_ms,
        raw: wb_render::RawInput::Key {
            hid: Some(hid),
            pressed: o.get("pressed").and_then(Value::as_bool).unwrap_or(true),
            repeat: o.get("repeat").and_then(Value::as_bool).unwrap_or(false),
            text: o.get("text").and_then(Value::as_str).map(str::to_owned),
            mods: parse_mods(o.get("mods"))?,
        },
    })
}

fn parse_synth_value(v: &Value, out: &mut Vec<SynthStep>, depth: u32) -> Result<()> {
    use wb_render::{RawInput, WheelUnit};
    if depth > 4 {
        bail!("batch nested too deeply");
    }
    let o = v.as_object().context("event must be a JSON object")?;
    let delay = o.get("delay_ms").and_then(Value::as_u64).unwrap_or(0);
    if let Some(b) = o.get("batch") {
        let arr = b.as_array().context("batch must be an array")?;
        if arr.len() > 2000 {
            bail!("batch too long");
        }
        // The batch's own delay goes before its first element.
        let start = out.len();
        for e in arr {
            parse_synth_value(e, out, depth + 1)?;
        }
        if let Some(s) = out.get_mut(start) {
            s.delay_ms += delay;
        }
        return Ok(());
    }
    // `"at"` first moves the pointer there; the delay belongs to that first step.
    let mut first = delay;
    if let Some(a) = o.get("at") {
        let (px, py) = pair(a, "at")?;
        out.push(SynthStep {
            delay_ms: std::mem::take(&mut first),
            raw: RawInput::Move { px, py },
        });
    }
    let raw = if let Some(m) = o.get("move") {
        let (px, py) = pair(m, "move")?;
        RawInput::Move { px, py }
    } else if let Some(b) = o.get("button") {
        RawInput::Button {
            button: parse_button(b.as_str().context("button must be a string")?)?,
            pressed: o
                .get("pressed")
                .and_then(Value::as_bool)
                .context("button needs \"pressed\"")?,
        }
    } else if let Some(w) = o.get("wheel") {
        let (dx, dy) = pair(w, "wheel")?;
        let unit = match o.get("unit").and_then(Value::as_str).unwrap_or("line") {
            "line" => WheelUnit::Line,
            "pixel" => WheelUnit::Pixel,
            u => bail!("unknown wheel unit {u:?}"),
        };
        RawInput::Wheel { dx, dy, unit }
    } else if let Some(k) = o.get("key") {
        let name = k.as_str().context("key must be a winit KeyCode name")?;
        let hid =
            wb_render::hid_from_name(name).with_context(|| format!("unknown key {name:?}"))?;
        out.push(key_step(o, hid, first)?);
        return Ok(());
    } else if let Some(h) = o.get("hid") {
        let hid = u16::try_from(h.as_u64().context("hid must be a number")?)
            .context("hid out of range")?;
        out.push(key_step(o, hid, first)?);
        return Ok(());
    } else if let Some(t) = o.get("ime_commit") {
        RawInput::ImeCommit(
            t.as_str()
                .context("ime_commit must be a string")?
                .to_owned(),
        )
    } else if o.get("leave").and_then(Value::as_bool) == Some(true) {
        RawInput::Leave
    } else {
        bail!("unknown event (expected move, button, wheel, key, hid, ime_commit, leave or batch)");
    };
    out.push(SynthStep {
        delay_ms: first,
        raw,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wb_render::{RawInput, WheelUnit};

    #[test]
    fn parses_every_event_form() {
        let s = parse_synth(r#"{"move":[10.5,20]}"#).unwrap();
        assert_eq!(s[0].raw, RawInput::Move { px: 10.5, py: 20.0 });
        let s = parse_synth(r#"{"button":"left","pressed":true,"at":[3,4],"delay_ms":7}"#).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].delay_ms, s[1].delay_ms), (7, 0));
        assert!(matches!(s[1].raw, RawInput::Button { pressed: true, .. }));
        let s = parse_synth(r#"{"wheel":[0,-1],"unit":"pixel"}"#).unwrap();
        assert!(matches!(
            s[0].raw,
            RawInput::Wheel {
                unit: WheelUnit::Pixel,
                ..
            }
        ));
        let s = parse_synth(r#"{"key":"KeyA","pressed":true,"text":"a","mods":["ctrl","shift"]}"#)
            .unwrap();
        match &s[0].raw {
            RawInput::Key {
                hid, mods, text, ..
            } => {
                assert_eq!(*hid, Some(0x04));
                assert_eq!(
                    *mods,
                    wb_proto::msg::Mods::CTRL | wb_proto::msg::Mods::SHIFT
                );
                assert_eq!(text.as_deref(), Some("a"));
            }
            o => panic!("{o:?}"),
        }
        let s = parse_synth(r#"{"ime_commit":"漢字"}"#).unwrap();
        assert_eq!(s[0].raw, RawInput::ImeCommit("\u{6f22}\u{5b57}".into()));
        let s =
            parse_synth(r#"{"batch":[{"leave":true},{"move":[1,1],"delay_ms":5}],"delay_ms":2}"#)
                .unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].delay_ms, s[1].delay_ms), (2, 5));
    }

    #[test]
    fn instance_suffix_sanitizes() {
        assert_eq!(instance_suffix_from(None), "");
        assert_eq!(instance_suffix_from(Some("")), "");
        assert_eq!(instance_suffix_from(Some("///")), "");
        assert_eq!(instance_suffix_from(Some("soak-123_abc")), "-soak-123_abc");
        assert_eq!(instance_suffix_from(Some("a/b:c d")), "-abcd");
        let long = "x".repeat(80);
        assert_eq!(instance_suffix_from(Some(&long)).len(), 49); // '-' + 48
    }

    #[test]
    fn rejects_bad_events() {
        for bad in [
            "{}",
            "[]",
            "nope",
            r#"{"move":[1]}"#,
            r#"{"key":"NoSuchKey"}"#,
            r#"{"button":"left"}"#,
            r#"{"button":"sixth","pressed":true}"#,
            r#"{"batch":[]}"#,
            r#"{"wheel":[0,1],"unit":"furlong"}"#,
        ] {
            assert!(parse_synth(bad).is_err(), "{bad}");
        }
    }
}
