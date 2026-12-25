//! The `windowbridge` binary: CLI, guardian, agent wiring, tray, settings.
//!
//! M2 wired the loopback pipeline (`identity`, `origin`, `viewer`, `stats`); M3 adds the idle
//! `agent` daemon, its `guardian`, the control-pipe clients (`teleport`, `return`, `status`,
//! `shutdown`) and `recover`.

#[cfg(windows)]
mod agent;
mod audio_bridge;
mod common;
mod control;
mod desk;
#[cfg(windows)]
mod guardian;
mod kvm_link;
#[cfg(target_os = "linux")]
mod kvm_linux;
#[cfg(windows)]
mod kvm_win;
#[cfg(target_os = "linux")]
mod kvm_x11;
#[cfg(target_os = "linux")]
mod linux_agent;
#[cfg(target_os = "linux")]
mod linux_origin;
#[cfg(windows)]
mod origin;
#[cfg(windows)]
mod pipeline;
mod probe;
#[cfg(windows)]
mod recovery;
mod stats;
mod viewer;
#[cfg(windows)]
mod watchdog;
#[cfg(target_os = "linux")]
mod wayland_origin;
#[cfg(windows)]
mod win_viewer;

use clap::{Parser, Subcommand, ValueEnum};
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "windowbridge",
    version,
    about = "WindowBridge window teleportation"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Role {
    Origin,
    Viewer,
    Agent,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::Origin => "origin",
            Role::Viewer => "viewer",
            Role::Agent => "agent",
        }
    }
}

/// `--video-codec`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum VideoCodecArg {
    Hevc,
    H264,
}

impl VideoCodecArg {
    #[cfg_attr(not(windows), allow(dead_code))]
    fn codec(self) -> wb_proto::VideoCodec {
        match self {
            VideoCodecArg::Hevc => wb_proto::VideoCodec::Hevc,
            VideoCodecArg::H264 => wb_proto::VideoCodec::H264,
        }
    }
}

/// `LeaseEnd` reason a viewer sends when `--exit-after` fires.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ViewerEnd {
    ViewerClosed,
    UserReturn,
}

/// `AlphaGhost` | `EdgeSliver` | `Offscreen` (case-insensitive, `-`/`_` ignored).
fn parse_park(s: &str) -> Result<wb_core::journal::ParkStrategy, String> {
    use wb_core::journal::ParkStrategy as P;
    match s.to_ascii_lowercase().replace(['-', '_'], "").as_str() {
        "alphaghost" => Ok(P::AlphaGhost),
        "edgesliver" => Ok(P::EdgeSliver),
        "offscreen" => Ok(P::Offscreen),
        _ => Err(format!(
            "unknown park strategy {s:?} (AlphaGhost, EdgeSliver, Offscreen)"
        )),
    }
}

#[derive(Subcommand)]
enum Command {
    /// Run the guardian: sweep, then launch and supervise `windowbridge agent`.
    Guardian {
        /// Append the agent's stdout/stderr to this file (default: inherit stderr).
        #[arg(long, value_name = "PATH")]
        agent_log: Option<PathBuf>,
        /// Extra arguments for the agent (after `--`).
        #[arg(last = true, value_name = "AGENT_ARGS")]
        agent_args: Vec<String>,
    },
    /// Run the agent daemon. Windows: origin (sweep, watchdog, control pipe, listener, dialer).
    /// Linux: viewer role (listener, PiPs placed through KWin, control + stats sockets).
    Agent {
        /// QUIC listen address. Testbed mode default `127.0.0.1:49200` (Windows: loopback only;
        /// Linux: e.g. 0.0.0.0:49200). Desk mode default `0.0.0.0:<quic_port of desk.toml>`.
        #[arg(long)]
        listen: Option<SocketAddr>,
        /// Watchdog shared-memory name (passed by the guardian).
        #[arg(long, value_name = "NAME")]
        watchdog: Option<String>,
        /// testbed.toml with the pinned fingerprints (default: search upwards from exe and cwd).
        #[arg(long, value_name = "PATH")]
        testbed: Option<PathBuf>,
        /// Desk mode: keep this computer's name and paired computers in DIR/desk.toml (created
        /// on first run), find computers on the network (mDNS) and pair them by PIN
        /// (`pair-show` / `pair-join`). Replaces the hand-made testbed file.
        #[arg(long, value_name = "DIR", conflicts_with_all = ["testbed", "connect_testbed"])]
        config_dir: Option<PathBuf>,
        /// Send VerifyHashes on every transition to FROZEN (test/debug).
        #[arg(long)]
        verify: bool,
        /// Test hook: after the first lease is parked, stop ticking and block the control loop.
        #[arg(long, hide = true)]
        simulate_hang: bool,
        /// Test hook: panic after the first lease is parked.
        #[arg(long, hide = true)]
        simulate_panic: bool,
        /// Also dial this peer (HOST:PORT) with 0.5 s -> 5 s reconnect backoff; repeatable.
        /// Outbound only: needs no firewall change on this machine.
        #[arg(long, value_name = "HOST:PORT")]
        connect: Vec<String>,
        /// Also dial every other machine with an `ip` in testbed.toml.
        #[arg(long)]
        connect_testbed: bool,
        /// Only teleport windows whose executable file name is listed (case-insensitive,
        /// repeatable). Dev safety: harness and dev runs pass `wb-testpattern.exe`.
        #[arg(long, value_name = "EXE")]
        teleport_allow: Vec<String>,
        /// Do not register the teleport hotkeys.
        #[arg(long)]
        no_hotkey: bool,
        /// Windows agent: refuse every `TeleportRequest` from a peer (the peer's pull hotkey).
        /// Default: allowed (still subject to the allow-list, blocklist and protected-window
        /// rules, a rate limit and `--max-leases`).
        #[arg(long)]
        no_peer_teleport: bool,
        /// Windows agent: at most this many windows teleported to one peer at once (each on its
        /// own QUIC connection; one idle connection is kept ready per dialled peer). `1` = the M5
        /// behaviour (one window per peer). Ignored on Linux.
        #[arg(long, value_name = "N", default_value_t = 4,
              value_parser = clap::value_parser!(u32).range(1..=16))]
        max_leases: u32,
        /// Modifiers of the hotkeys `<MODS>+Left/Right`: `win` (`super`/`meta`), `ctrl`, `alt`,
        /// `shift` joined by `+`. Default `win+shift+alt`: Win+Alt+<arrow> is taken by Windows on
        /// PC-Tim and by KWin (switch to window left/right) on KDE. Both machines register the
        /// hotkeys (Barrier sends keys to the screen that has the pointer), so the arrows work
        /// wherever the pointer is. The arrow is the direction the window travels. On Windows:
        /// teleports the foreground window toward the peer on that side, or returns the newest
        /// window shown by the peer on the opposite side. On Linux: the arrow toward the origin
        /// peer returns its PiP, the opposite arrow asks that peer to teleport its foreground
        /// window here (`TeleportRequest`).
        #[arg(long, value_name = "MODS", default_value = "win+shift+alt")]
        hotkey: String,
        /// Linux viewer, test/debug: one latency CSV per session in this directory.
        #[arg(long, value_name = "DIR", hide = true)]
        latency_dir: Option<PathBuf>,
        /// M7: no motion video on this machine (Windows: never encode; Linux: never decode).
        /// Moving content then goes as lossless tiles, as before M7.
        #[arg(long)]
        no_video: bool,
        /// Windows agent: preferred motion-video codec when the viewer decodes both.
        #[arg(long, value_enum, default_value = "hevc")]
        video_codec: VideoCodecArg,
        /// Windows agent: motion-video bitrate cap in Mbit/s (the default bitrate is 0.3 bit
        /// per pixel per frame at 60 fps, at least 8 Mbit/s, at most this).
        #[arg(long, value_name = "N", default_value_t = 80,
              value_parser = clap::value_parser!(u32).range(8..=1000))]
        video_max_mbps: u32,
        /// Software KVM (off by default): share this machine's mouse and keyboard with the
        /// peer next to it, replacing Barrier/Deskflow. Windows: push the pointer through the
        /// screen edge facing the peer in `[layout]` (low-level mouse/keyboard hooks); the
        /// release key is the `--hotkey` modifiers + `End`. Linux: let the Windows machine
        /// control this desktop (XDG RemoteDesktop portal + libei; the first run asks for
        /// permission once). Both sides need `--kvm`. Turn Barrier/Deskflow off first: two
        /// programs grabbing the same screen edge fight each other.
        #[arg(long)]
        kvm: bool,
        /// Windows agent: send real key presses (key down and key up) instead of typed text for
        /// the keys of a teleported window, so games and full-canvas apps see held keys such as
        /// W/A/S/D and shortcuts such as Ctrl+C. `auto` (default): only windows that are one big
        /// canvas without child controls (games, GPU-drawn apps); `on`: every window; `off`:
        /// never (ordinary typed text). Switch to `off` if an app types double letters.
        /// Ignored on Linux.
        #[arg(long, value_enum, default_value = "auto", value_name = "MODE")]
        raw_keys: common::RawKeysMode,
        /// With `--kvm`: do not share clipboard text (copy here, paste there) with the peer.
        /// Text only; clipboards that mark themselves private (password managers) are never
        /// sent. Not used while another mouse-sharing program is running.
        #[arg(long)]
        no_clipboard: bool,
        /// Disable the built-in encrypted QUIC audio bridge (enabled by default in desk mode).
        #[arg(long)]
        no_audio: bool,
        /// Force-enable the encrypted QUIC audio bridge (for non-desk/testbed runs).
        #[arg(long, hide = true)]
        audio: bool,
    },
    /// Teleport a window via the running agent (needs a connected viewer).
    #[command(group(clap::ArgGroup::new("target").required(true).args(["title", "pid"])))]
    Teleport {
        /// First visible window whose title contains this (case-insensitive).
        #[arg(long)]
        title: Option<String>,
        /// First visible window of this process.
        #[arg(long)]
        pid: Option<u32>,
        /// Park strategy: AlphaGhost (default), EdgeSliver, Offscreen.
        #[arg(long, default_value = "AlphaGhost", value_parser = parse_park)]
        park: wb_core::journal::ParkStrategy,
        /// Send it to this connected peer (Hello device name or dial label); default: any.
        #[arg(long, value_name = "NAME")]
        peer: Option<String>,
    },
    /// Return teleported windows to their original placement (user return).
    #[command(group(clap::ArgGroup::new("which").required(true).args(["lease", "all"])))]
    Return {
        #[arg(long, value_name = "ID")]
        lease: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Print the running agent's leases and viewers (one JSON object).
    Status,
    /// Desk mode: computers seen on the network (asks the running agent; one JSON object).
    Discover,
    /// Desk mode: open a pairing window and print its 6-digit PIN (valid 2 minutes, 3 tries).
    PairShow,
    /// Desk mode: state of this computer's pairing window.
    PairStatus,
    /// Desk mode: close the pairing window.
    PairCancel,
    /// Desk mode: pair with a computer that shows a PIN (found by `discover`, or by address).
    #[command(group(clap::ArgGroup::new("peer").required(true).args(["device", "addr"])))]
    PairJoin {
        /// `device_id` from `discover`.
        #[arg(long, value_name = "ID")]
        device: Option<String>,
        /// Address of the other computer, `HOST[:PORT]` (port 49200 by default).
        #[arg(long, value_name = "HOST:PORT")]
        addr: Option<String>,
        /// The 6-digit PIN shown on the other computer.
        #[arg(long)]
        pin: String,
        /// Where the other computer is, relative to this one.
        #[arg(long, value_enum, default_value = "none")]
        side: desk::file::Side,
    },
    /// Desk mode: paired computers and whether they are connected.
    Members,
    /// Desk mode: unpair a computer (disconnects it; its windows come back).
    Forget {
        #[arg(long, value_name = "ID")]
        device: String,
    },
    /// Desk mode: where a paired computer is, relative to this one (told to it too).
    SetSide {
        #[arg(long, value_name = "ID")]
        device: String,
        #[arg(long, value_enum)]
        side: desk::file::Side,
    },
    /// Desk mode: rename this computer.
    Rename {
        #[arg(long)]
        name: String,
    },
    /// Desk mode (Phase 3): print the 2D screen map, tuning and custom hotkeys (JSON).
    GetMap,
    /// Desk mode (Phase 3): replace the 2D screen map (`--json` array of DeskNodeWire).
    SetMap {
        #[arg(long, value_name = "JSON")]
        json: String,
        #[arg(long)]
        dead_corners_px: Option<u32>,
        #[arg(long)]
        crossing_delay_ms: Option<u32>,
    },
    /// Desk mode (Phase 3): replace custom hotkey bindings (`--json` array of HotkeyBinding).
    SetHotkeys {
        #[arg(long, value_name = "JSON")]
        json: String,
    },
    /// Desk mode (Phase 3): flash each computer's slot + name banner on its screen.
    Identify,
    /// Emergency panic (Phase 3): return every window and release every key across all computers.
    Panic,
    /// Ask the running agent to restore everything and exit cleanly.
    Shutdown,
    /// Recover parked windows from the journal (no agent needed): identity-checked centre restore.
    #[command(group(clap::ArgGroup::new("which").required(true).args(["lease", "all"])))]
    Recover {
        /// Recover every outstanding lease.
        #[arg(long)]
        all: bool,
        /// Recover a single lease.
        #[arg(long, value_name = "ID")]
        lease: Option<String>,
    },
    /// Print runtime statistics of a running origin/viewer (one JSON object).
    Stats {
        /// Emit JSON (the only format).
        #[arg(long)]
        json: bool,
        /// Which process to query.
        #[arg(long, value_enum, default_value = "origin")]
        role: Role,
    },
    /// Print this machine's certificate fingerprint (creates the identity on first use).
    Identity {
        /// Identity directory (default: the user's config dir).
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
    /// Capture a window and serve it to a viewer (M2: loopback only).
    #[command(group(clap::ArgGroup::new("target").required(true).args(["title", "pid"])))]
    Origin {
        /// Capture the first visible window whose title contains this (case-insensitive).
        #[arg(long)]
        title: Option<String>,
        /// Capture the first visible window of this process.
        #[arg(long)]
        pid: Option<u32>,
        /// QUIC listen address (loopback only in M2).
        #[arg(long, default_value = "127.0.0.1:49200")]
        listen: SocketAddr,
        /// Send VerifyHashes on every transition to FROZEN (test/debug).
        #[arg(long)]
        verify: bool,
        /// testbed.toml with the pinned fingerprints (default: search upwards from exe and cwd).
        #[arg(long, value_name = "PATH")]
        testbed: Option<PathBuf>,
        /// Seconds to wait for the window to appear.
        #[arg(long, value_name = "SECS", default_value_t = 5.0)]
        wait_window: f64,
    },
    /// Connect to an origin and show its window as a picture-in-picture.
    Viewer {
        /// Origin address.
        #[arg(long, default_value = "127.0.0.1:49200")]
        connect: SocketAddr,
        /// Listen on ADDR instead of dialling: the origin (the agent with `--connect`) dials this
        /// viewer. Same session code as the Linux agent's viewer role.
        #[arg(long, value_name = "ADDR", conflicts_with = "connect")]
        listen: Option<SocketAddr>,
        /// Close the PiP (LeaseEnd ViewerClosed) after this many seconds.
        #[arg(long, value_name = "SECS")]
        exit_after: Option<f64>,
        /// testbed.toml with the pinned fingerprints (default: search upwards from exe and cwd).
        #[arg(long, value_name = "PATH")]
        testbed: Option<PathBuf>,
        /// Write one CSV row per newly presented barcode frame (latency probe).
        #[arg(long, value_name = "FILE")]
        latency_log: Option<PathBuf>,
        /// LeaseEnd reason sent when --exit-after fires.
        #[arg(long, value_enum, default_value = "viewer-closed")]
        end_reason: ViewerEnd,
        /// Debug: sleep MS before applying each received batch (slow-viewer emulation; the
        /// origin must then skip frames instead of queueing them, `FrameAck`).
        #[arg(long, value_name = "MS", default_value_t = 0)]
        debug_apply_delay_ms: u64,
        /// Debug: never send FrameAck (A/B evidence for the backpressure check).
        #[arg(long, hide = true)]
        debug_no_ack: bool,
        /// Disable motion-video decoding (`--no-video`): every lease stays on lossless tiles.
        #[arg(long)]
        no_video: bool,
    },
    /// Debug/harness (viewer role: the Linux agent or `windowbridge viewer`): feed a synthetic,
    /// PiP-window-pixel (title bar included), winit-like event through the PiP's real input mapper. Prints what was sent.
    /// Events: `{"move":[px,py]}`, `{"button":"left","pressed":true,"at":[px,py]}`,
    /// `{"wheel":[dx,dy],"unit":"line"|"pixel","at":[px,py]}`,
    /// `{"key":"KeyA","pressed":true,"text":"a","mods":["ctrl"]}`, `{"ime_commit":"..."}`,
    /// `{"leave":true}`, `{"batch":[...]}`; any event may carry `"delay_ms"`.
    Input {
        /// Lease id (hex); default: the only / newest lease.
        #[arg(long)]
        lease: Option<String>,
        /// The event, as JSON.
        #[arg(long, value_name = "EVENT")]
        json: String,
    },
    /// Debug/harness (viewer role): scale the PiP picture to SCALE x the source size, or to WxH
    /// pixels (window = picture + title bar); viewer-only, sends no `ResizeRequest`. Prints the
    /// resulting PiP size.
    PipSize {
        /// Lease id (hex); default: the only / newest lease.
        #[arg(long)]
        lease: Option<String>,
        /// PiP width = SCALE x source width (1.0 = 100 %).
        #[arg(long, conflicts_with = "size")]
        scale: Option<f64>,
        /// Exact physical size, `WxH`.
        #[arg(long, value_name = "WxH", conflicts_with = "scale")]
        size: Option<String>,
    },
    /// Debug/harness (viewer role): resize the PiP like a user dragging its edge, to a picture of
    /// WxH physical pixels (window = picture + title bar). Sends `ResizeRequest`s to the origin,
    /// unlike `pip-size`; prints the resulting sizes.
    PipResize {
        /// Lease id (hex); default: the only / newest lease.
        #[arg(long)]
        lease: Option<String>,
        /// New picture size, `WxH`.
        #[arg(long, value_name = "WxH")]
        size: String,
    },
    /// Debug/harness (viewer role, M7): RGB of the next decoded video picture at source (capture)
    /// pixels, e.g. `--points "150,110;150,230"`; answers once a video frame arrives (30 s limit).
    VideoPixels {
        /// Lease id (hex); default: the only / newest lease.
        #[arg(long)]
        lease: Option<String>,
        /// `X,Y` pairs separated by `;`.
        #[arg(long, value_name = "X,Y;X,Y")]
        points: String,
    },
}

fn init_logging() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_env("WB_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    // No colour codes when stderr is a file or the journal (Linux agent under systemd).
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stderr());
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(ansi)
        .init();
}

fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        #[cfg(windows)]
        Command::Guardian {
            agent_log,
            agent_args,
        } => guardian::run(guardian::GuardianArgs {
            agent_log,
            agent_args,
        }),
        #[cfg(windows)]
        Command::Agent {
            listen,
            watchdog,
            testbed,
            config_dir,
            verify,
            simulate_hang,
            simulate_panic,
            connect,
            connect_testbed,
            teleport_allow,
            no_hotkey,
            no_peer_teleport,
            hotkey,
            max_leases,
            latency_dir: _,
            no_video,
            video_codec,
            video_max_mbps,
            kvm,
            raw_keys,
            no_clipboard,
            no_audio,
            audio,
        } => {
            let audio_enabled = (config_dir.is_some() || audio) && !no_audio;
            agent::run(agent::AgentArgs {
                listen,
                watchdog,
                testbed,
                config_dir,
                verify,
                simulate_hang,
                simulate_panic,
                connect,
                connect_testbed,
                teleport_allow,
                no_hotkey,
                no_peer_teleport,
                hotkey,
                max_leases: max_leases as usize,
                no_video,
                video_codec: video_codec.codec(),
                video_max_mbps,
                kvm,
                raw_keys,
                no_clipboard,
                audio: audio_enabled,
            })
        }
        Command::Teleport {
            title,
            pid,
            park,
            peer,
        } => pipe_request(&control::Request::Teleport {
            title,
            pid,
            park,
            peer,
        }),
        Command::Return { lease, all } => pipe_request(&control::Request::Return { lease, all }),
        Command::Status => pipe_request(&control::Request::Status),
        Command::Shutdown => pipe_request(&control::Request::Shutdown),
        Command::Discover => pipe_request(&control::Request::Discover),
        Command::PairShow => pipe_request(&control::Request::PairShow),
        Command::PairStatus => pipe_request(&control::Request::PairStatus),
        Command::PairCancel => pipe_request(&control::Request::PairCancel),
        Command::PairJoin {
            device,
            addr,
            pin,
            side,
        } => pipe_request(&control::Request::PairJoin {
            device,
            addr,
            pin: desk::Secret(pin),
            side,
        }),
        Command::Members => pipe_request(&control::Request::Members),
        Command::Forget { device } => pipe_request(&control::Request::Forget { device }),
        Command::SetSide { device, side } => {
            pipe_request(&control::Request::SetSide { device, side })
        }
        Command::Rename { name } => pipe_request(&control::Request::Rename { name }),
        Command::GetMap => pipe_request(&control::Request::GetMap),
        Command::SetMap {
            json,
            dead_corners_px,
            crossing_delay_ms,
        } => {
            let nodes: Vec<wb_proto::DeskNodeWire> = serde_json::from_str(&json)
                .map_err(|e| anyhow::anyhow!("invalid --json map nodes: {e}"))?;
            pipe_request(&control::Request::SetMap {
                nodes,
                dead_corners_px,
                crossing_delay_ms,
            })
        }
        Command::SetHotkeys { json } => {
            let bindings: Vec<wb_core::hotkeys::HotkeyBinding> = serde_json::from_str(&json)
                .map_err(|e| anyhow::anyhow!("invalid --json hotkey bindings: {e}"))?;
            pipe_request(&control::Request::SetHotkeys { bindings })
        }
        Command::Identify => pipe_request(&control::Request::Identify),
        Command::Panic => pipe_request(&control::Request::Panic),
        Command::Input { lease, json } => {
            viewer_request(&control::ViewerRequest::Input { lease, json })
        }
        Command::PipSize { lease, scale, size } => {
            let size = match size.as_deref().map(parse_size).transpose() {
                Ok(s) => s,
                Err(e) => {
                    println!(
                        "{}",
                        serde_json::json!({"ok": false, "error": format!("{e:#}")})
                    );
                    return Err(e);
                }
            };
            viewer_request(&control::ViewerRequest::PipSize { lease, scale, size })
        }
        Command::PipResize { lease, size } => match parse_size(&size) {
            Ok(size) => viewer_request(&control::ViewerRequest::PipResize { lease, size }),
            Err(e) => {
                println!(
                    "{}",
                    serde_json::json!({"ok": false, "error": format!("{e:#}")})
                );
                Err(e)
            }
        },
        Command::VideoPixels { lease, points } => {
            let parsed: Result<Vec<(u32, u32)>, anyhow::Error> = points
                .split(';')
                .filter(|p| !p.trim().is_empty())
                .map(|p| {
                    let (x, y) = p
                        .split_once(',')
                        .ok_or_else(|| anyhow::anyhow!("expected X,Y"))?;
                    Ok((x.trim().parse()?, y.trim().parse()?))
                })
                .collect();
            match parsed {
                Ok(points) => {
                    viewer_request(&control::ViewerRequest::VideoPixels { lease, points })
                }
                Err(e) => {
                    println!(
                        "{}",
                        serde_json::json!({"ok": false, "error": format!("{e:#}")})
                    );
                    Err(e)
                }
            }
        }
        #[cfg(windows)]
        Command::Recover { all: _, lease } => recover(lease),
        #[cfg(target_os = "linux")]
        Command::Agent {
            listen,
            watchdog,
            testbed,
            config_dir,
            verify,
            simulate_hang,
            simulate_panic,
            connect,
            connect_testbed,
            teleport_allow,
            no_hotkey,
            no_peer_teleport: _,
            hotkey,
            max_leases: _,
            latency_dir,
            no_video,
            video_codec: _,
            video_max_mbps: _,
            kvm,
            raw_keys: _,
            no_clipboard,
            no_audio,
            audio,
        } => {
            if watchdog.is_some()
                || simulate_hang
                || simulate_panic
                || !connect.is_empty()
                || connect_testbed
            {
                tracing::warn!(
                    "Windows-specific watchdog/simulate/connect flags are ignored on Linux"
                );
            }
            let audio_enabled = (config_dir.is_some() || audio) && !no_audio;
            linux_agent::run(linux_agent::LinuxAgentArgs {
                listen,
                testbed,
                config_dir,
                latency_dir,
                no_hotkey,
                hotkey,
                no_video,
                kvm,
                no_clipboard,
                teleport_allow,
                verify,
                audio: audio_enabled,
            })
        }
        #[cfg(target_os = "linux")]
        Command::Recover { all: _, lease } => linux_origin::recover_cli(lease),
        #[cfg(not(windows))]
        Command::Guardian { .. } => {
            anyhow::bail!("Guardian is Windows-only (Linux uses systemd --user)")
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        Command::Recover { .. } => {
            anyhow::bail!("Recover: Windows and Linux only")
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        Command::Agent { .. } => anyhow::bail!("agent: Windows and Linux only"),
        Command::Stats { json: _, role } => {
            println!("{}", stats::query(role.name())?);
            Ok(())
        }
        Command::Identity { dir } => {
            let id = common::load_identity(dir.as_deref())?;
            println!("{}", id.fingerprint());
            eprintln!(
                "add `cert_fingerprint = \"{}\"` under this machine in testbed.toml",
                id.fingerprint()
            );
            Ok(())
        }
        #[cfg(windows)]
        Command::Origin {
            title,
            pid,
            listen,
            verify,
            testbed,
            wait_window,
        } => origin::run(origin::OriginArgs {
            title,
            pid,
            listen,
            verify,
            testbed,
            wait_window,
        }),
        #[cfg(not(windows))]
        Command::Origin { .. } => anyhow::bail!("origin is Windows-only in M2"),
        Command::Viewer {
            connect,
            listen,
            exit_after,
            testbed,
            latency_log,
            end_reason,
            debug_apply_delay_ms,
            debug_no_ack,
            no_video,
        } => viewer::run(viewer::ViewerArgs {
            connect,
            listen,
            exit_after,
            testbed,
            latency_log,
            end_reason: match end_reason {
                ViewerEnd::ViewerClosed => wb_proto::EndReason::ViewerClosed,
                ViewerEnd::UserReturn => wb_proto::EndReason::UserReturn,
            },
            debug_apply_delay_ms,
            debug_no_ack,
            no_video,
        }),
    }
}

/// Control-pipe / control-socket client: always prints one JSON line (`{"ok": false, ...}` when
/// no agent).
fn pipe_request(req: &control::Request) -> anyhow::Result<()> {
    match control::request(req) {
        Ok(v) => control::print_reply(&v),
        Err(e) => {
            println!(
                "{}",
                serde_json::json!({"ok": false, "code": "no_agent", "error": format!("{e:#}")})
            );
            Err(e)
        }
    }
}

/// Viewer debug endpoint client (`input`, `pip-size`, `pip-resize`): prints one JSON line like [`pipe_request`].
fn viewer_request(req: &control::ViewerRequest) -> anyhow::Result<()> {
    match control::request_viewer(req) {
        Ok(v) => control::print_reply(&v),
        Err(e) => {
            println!(
                "{}",
                serde_json::json!({"ok": false, "error": format!("{e:#}")})
            );
            Err(e)
        }
    }
}

/// `WxH` -> `(w, h)`.
fn parse_size(s: &str) -> anyhow::Result<(u32, u32)> {
    let (w, h) = s
        .split_once(['x', 'X'])
        .ok_or_else(|| anyhow::anyhow!("--size expects WxH, got {s:?}"))?;
    Ok((w.trim().parse()?, h.trim().parse()?))
}

/// `recover`: in-process, identity-checked centre restore from the journal.
#[cfg(windows)]
fn recover(lease: Option<String>) -> anyhow::Result<()> {
    use wb_core::journal::Journal;
    wb_win32::set_dpi_aware();
    let j = Journal::open_default()?;
    let s = match lease {
        Some(id) => {
            let e = j
                .read(&id)
                .ok_or_else(|| anyhow::anyhow!("no journal entry {id}"))?;
            recovery::Summary {
                items: recovery::restore_entries(
                    &j,
                    vec![(e, wb_win32::park::RestoreMode::Centre)],
                    recovery::RESTORE_TIMEOUT,
                    &mut || {},
                ),
                problems: 0,
            }
        }
        None => recovery::recover_all(&j, "recover --all", &mut || {}),
    };
    println!("{}", s.json());
    if s.failed() > 0 {
        anyhow::bail!("{} journal entries could not be restored", s.failed());
    }
    Ok(())
}

fn main() {
    init_logging();
    if let Err(e) = run(Cli::parse()) {
        tracing::error!("{e:#}");
        eprintln!("windowbridge: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn origin_needs_a_target() {
        assert!(Cli::try_parse_from(["windowbridge", "origin"]).is_err());
        assert!(Cli::try_parse_from(["windowbridge", "origin", "--pid", "1"]).is_ok());
        assert!(
            Cli::try_parse_from(["windowbridge", "stats", "--json", "--role", "viewer"]).is_ok()
        );
    }

    #[test]
    fn m4_flags_parse() {
        let ok = |a: &[&str]| Cli::try_parse_from(a).is_ok();
        assert!(ok(&[
            "windowbridge",
            "agent",
            "--connect",
            "192.168.50.45:49200",
            "--connect",
            "peer.local:49200",
            "--connect-testbed",
            "--teleport-allow",
            "wb-testpattern.exe",
            "--teleport-allow",
            "notepad.exe",
            "--no-hotkey",
            "--no-peer-teleport",
            "--hotkey",
            "ctrl+alt",
            "--max-leases",
            "2",
        ]));
        // M7: --max-leases is 1..=16.
        assert!(!ok(&["windowbridge", "agent", "--max-leases", "0"]));
        assert!(!ok(&["windowbridge", "agent", "--max-leases", "17"]));
        assert!(ok(&["windowbridge", "agent", "--max-leases", "1"]));
        assert!(ok(&[
            "windowbridge",
            "teleport",
            "--pid",
            "1",
            "--peer",
            "linux-ai"
        ]));
        assert!(ok(&[
            "windowbridge",
            "viewer",
            "--listen",
            "127.0.0.1:49210"
        ]));
        assert!(ok(&[
            "windowbridge",
            "viewer",
            "--connect",
            "127.0.0.1:49210",
            "--debug-apply-delay-ms",
            "100"
        ]));
        // Dialling and listening are mutually exclusive for the viewer.
        assert!(!ok(&[
            "windowbridge",
            "viewer",
            "--listen",
            "127.0.0.1:1",
            "--connect",
            "127.0.0.1:2"
        ]));
    }

    #[test]
    fn desk_commands_parse() {
        let ok = |a: &[&str]| Cli::try_parse_from(a).is_ok();
        assert!(ok(&["windowbridge", "agent", "--config-dir", "d"]));
        assert!(ok(&[
            "windowbridge",
            "agent",
            "--config-dir",
            "d",
            "--listen",
            "0.0.0.0:49210"
        ]));
        // Desk mode and testbed mode are exclusive.
        assert!(!ok(&[
            "windowbridge",
            "agent",
            "--config-dir",
            "d",
            "--testbed",
            "t.toml"
        ]));
        assert!(!ok(&[
            "windowbridge",
            "agent",
            "--config-dir",
            "d",
            "--connect-testbed"
        ]));
        for c in [
            "discover",
            "pair-show",
            "pair-status",
            "pair-cancel",
            "members",
        ] {
            assert!(ok(&["windowbridge", c]), "{c}");
        }
        assert!(ok(&[
            "windowbridge",
            "pair-join",
            "--addr",
            "10.0.0.2",
            "--pin",
            "123456",
            "--side",
            "left"
        ]));
        assert!(ok(&[
            "windowbridge",
            "pair-join",
            "--device",
            "0123456789abcdef",
            "--pin",
            "123456"
        ]));
        assert!(!ok(&["windowbridge", "pair-join", "--pin", "123456"]));
        assert!(!ok(&[
            "windowbridge",
            "pair-join",
            "--addr",
            "x",
            "--pin",
            "1",
            "--side",
            "up"
        ]));
        assert!(ok(&["windowbridge", "forget", "--device", "ab"]));
        assert!(ok(&[
            "windowbridge",
            "set-side",
            "--device",
            "ab",
            "--side",
            "none"
        ]));
        assert!(ok(&["windowbridge", "rename", "--name", "Desk PC"]));
    }

    #[test]
    fn m3_commands_parse() {
        let ok = |a: &[&str]| Cli::try_parse_from(a).is_ok();
        assert!(ok(&[
            "windowbridge",
            "teleport",
            "--pid",
            "1",
            "--park",
            "EdgeSliver"
        ]));
        assert!(ok(&["windowbridge", "teleport", "--title", "x"]));
        assert!(!ok(&["windowbridge", "teleport"]));
        assert!(!ok(&[
            "windowbridge",
            "teleport",
            "--pid",
            "1",
            "--park",
            "Cloak"
        ]));
        assert!(ok(&["windowbridge", "return", "--all"]));
        assert!(!ok(&["windowbridge", "return"]));
        assert!(ok(&[
            "windowbridge",
            "recover",
            "--lease",
            "0123456789abcdef"
        ]));
        assert!(!ok(&["windowbridge", "recover"]));
        assert!(ok(&["windowbridge", "status"]));
        assert!(ok(&["windowbridge", "shutdown"]));
        assert!(ok(&["windowbridge", "agent", "--simulate-hang"]));
        assert!(ok(&[
            "windowbridge",
            "guardian",
            "--agent-log",
            "a.log",
            "--",
            "--listen",
            "127.0.0.1:1",
            "--simulate-panic",
        ]));
        assert!(ok(&[
            "windowbridge",
            "viewer",
            "--end-reason",
            "user-return"
        ]));
        assert_eq!(
            parse_park("alpha-ghost"),
            Ok(wb_core::journal::ParkStrategy::AlphaGhost)
        );
    }
}
