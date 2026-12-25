//! `wb-testpattern`: deterministic fixture window that later milestones capture, park and
//! inject input into. See `docs/specs/06_HARNESS_OPERATIONS.md` section 4.

#[cfg(windows)]
mod gdi;
mod gpu;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{ArgGroup, Parser, ValueEnum};
use wb_testkit::fixture::Mode;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Backend {
    Gdi,
    Gpu,
}

impl Backend {
    fn name(self) -> &'static str {
        match self {
            Backend::Gdi => "gdi",
            Backend::Gpu => "gpu",
        }
    }
}

#[cfg(windows)]
const DEFAULT_BACKEND: &str = "gdi";
#[cfg(not(windows))]
const DEFAULT_BACKEND: &str = "gpu";

/// Deterministic test-pattern window for WindowBridge acceptance tests.
#[derive(Parser, Debug)]
#[command(name = "wb-testpattern", version)]
#[command(group(ArgGroup::new("mode").multiple(false).args(["static_mode", "caret", "animate", "video"])))]
struct Args {
    /// Rendering backend (gdi is Windows-only).
    #[arg(long, value_enum, default_value = DEFAULT_BACKEND)]
    backend: Backend,
    /// Render once, never repaint on its own (default).
    #[arg(long = "static")]
    static_mode: bool,
    /// Static content plus a caret blinking every 530 ms.
    #[arg(long)]
    caret: bool,
    /// Moving gradient at FPS frames per second.
    #[arg(long, value_name = "FPS")]
    animate: Option<u32>,
    /// Full-canvas noise at 60 fps.
    #[arg(long)]
    video: bool,
    /// Overlay 8 flat colour patches (100x100 at x=400, y=60+120*i; M7 colour check) on every frame.
    #[arg(long)]
    patches: bool,
    /// Overlay a frame-counter + timestamp barcode on every rendered frame.
    #[arg(long)]
    barcode: bool,
    /// Classic Win32 child controls in a left column (gdi only).
    #[arg(long)]
    nested: bool,
    /// Write every received input message to FILE as JSON Lines.
    #[arg(long, value_name = "FILE")]
    input_log: Option<PathBuf>,
    /// Create the window as a DPI-unaware window (gdi only): its coordinates are virtualised on
    /// monitors above 100 % scaling.
    #[arg(long)]
    dpi_unaware: bool,
    /// Client-area size as WxH.
    #[arg(long, value_name = "WxH", default_value = "1280x720", value_parser = parse_size)]
    size: (u32, u32),
    /// Initial window position as X,Y.
    #[arg(long, value_name = "X,Y", value_parser = parse_pos, allow_hyphen_values = true)]
    pos: Option<(i32, i32)>,
    /// Window title (default: "wb-testpattern <mode>").
    #[arg(long)]
    title: Option<String>,
    /// Exit cleanly after this many seconds.
    #[arg(long, value_name = "SECS")]
    exit_after: Option<f64>,
    /// With --animate/--video: stop re-rendering after this many seconds but keep the window
    /// open showing the last frame (no exit). Error with other modes.
    #[arg(long, value_name = "SECS")]
    animate_for: Option<f64>,
    /// After this many seconds call `SetForegroundWindow` on the fixture's own window (the only
    /// way tests activate a window, `docs/plans/M4.md`: activating a parked window must end the
    /// lease). The foreground lock may refuse; an `activate` JSON line reports the outcome.
    /// gdi backend only.
    #[arg(long, value_name = "SECS")]
    activate_after: Option<f64>,
    /// After this many seconds stop pumping messages for 25 s (a hung app: `IsHungAppWindow`
    /// turns true after 5 s). gdi backend only; the process exits afterwards or via --exit-after.
    #[arg(long, value_name = "SECS")]
    hang_after: Option<f64>,
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let (w, h) = s.split_once(['x', 'X']).ok_or("expected WxH")?;
    let w: u32 = w.trim().parse().map_err(|e| format!("bad width: {e}"))?;
    let h: u32 = h.trim().parse().map_err(|e| format!("bad height: {e}"))?;
    if w < 64 || h < 64 {
        return Err("size must be at least 64x64".into());
    }
    Ok((w, h))
}

fn parse_pos(s: &str) -> Result<(i32, i32), String> {
    let (x, y) = s.split_once(',').ok_or("expected X,Y")?;
    Ok((
        x.trim().parse().map_err(|e| format!("bad x: {e}"))?,
        y.trim().parse().map_err(|e| format!("bad y: {e}"))?,
    ))
}

/// Resolved configuration handed to a backend.
pub struct Config {
    pub backend: Backend,
    pub mode: Mode,
    pub barcode: bool,
    pub patches: bool,
    pub nested: bool,
    pub dpi_unaware: bool,
    pub input_log: Option<PathBuf>,
    pub width: u32,
    pub height: u32,
    pub pos: Option<(i32, i32)>,
    pub title: String,
    pub exit_after: Option<Duration>,
    pub animate_for: Option<Duration>,
    pub activate_after: Option<Duration>,
    pub hang_after: Option<Duration>,
}

/// Counters reported on the exit line.
pub struct RunStats {
    pub frames_rendered: u64,
    pub paints: u64,
}

impl Config {
    /// Print the single `ready` JSON line and flush it.
    pub fn emit_ready(&self, hwnd: Option<u64>) {
        let hwnd = hwnd.map_or(String::new(), |h| format!(r#""hwnd":{h},"#));
        let line = format!(
            r#"{{"event":"ready","pid":{},{}"backend":"{}","mode":"{}","width":{},"height":{}}}"#,
            std::process::id(),
            hwnd,
            self.backend.name(),
            self.mode.name(),
            self.width,
            self.height
        );
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn config_from(args: Args) -> Result<Config, String> {
    let mode = if let Some(fps) = args.animate {
        if fps == 0 || fps > 1000 {
            return Err("--animate FPS must be in 1..=1000".into());
        }
        Mode::Animate(fps)
    } else if args.video {
        Mode::Video
    } else if args.caret {
        Mode::Caret
    } else {
        Mode::Static
    };
    if args.backend == Backend::Gdi && !cfg!(windows) {
        return Err("--backend gdi is only available on Windows; use --backend gpu".into());
    }
    if args.nested && args.backend != Backend::Gdi {
        return Err("--nested requires --backend gdi".into());
    }
    if args.dpi_unaware && args.backend != Backend::Gdi {
        return Err("--dpi-unaware requires --backend gdi".into());
    }
    let title = args
        .title
        .unwrap_or_else(|| format!("wb-testpattern {}", mode.name()));
    let exit_after = match args.exit_after {
        Some(s) if s.is_finite() && s >= 0.0 => Some(Duration::from_secs_f64(s)),
        Some(_) => return Err("--exit-after must be a non-negative number".into()),
        None => None,
    };
    let animate_for = match args.animate_for {
        Some(_) if mode.fps().is_none() => {
            return Err("--animate-for requires --animate or --video".into());
        }
        Some(s) if s.is_finite() && s >= 0.0 => Some(Duration::from_secs_f64(s)),
        Some(_) => return Err("--animate-for must be a non-negative number".into()),
        None => None,
    };
    let activate_after = match args.activate_after {
        Some(_) if args.backend != Backend::Gdi => {
            return Err("--activate-after requires --backend gdi".into());
        }
        Some(s) if s.is_finite() && s >= 0.0 => Some(Duration::from_secs_f64(s)),
        Some(_) => return Err("--activate-after must be a non-negative number".into()),
        None => None,
    };
    let hang_after = match args.hang_after {
        Some(_) if args.backend != Backend::Gdi => {
            return Err("--hang-after requires --backend gdi".into());
        }
        Some(s) if s.is_finite() && s >= 0.0 => Some(Duration::from_secs_f64(s)),
        Some(_) => return Err("--hang-after must be a non-negative number".into()),
        None => None,
    };
    Ok(Config {
        backend: args.backend,
        mode,
        barcode: args.barcode,
        patches: args.patches,
        nested: args.nested,
        dpi_unaware: args.dpi_unaware,
        input_log: args.input_log,
        width: args.size.0,
        height: args.size.1,
        pos: args.pos,
        title,
        exit_after,
        animate_for,
        activate_after,
        hang_after,
    })
}

fn run(cfg: &Config) -> Result<RunStats, String> {
    match cfg.backend {
        #[cfg(windows)]
        Backend::Gdi => gdi::run(cfg),
        #[cfg(not(windows))]
        Backend::Gdi => Err("--backend gdi is only available on Windows".into()),
        Backend::Gpu => gpu::run(cfg),
    }
}

fn main() -> ExitCode {
    let cfg = match config_from(Args::parse()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("wb-testpattern: {e}");
            return ExitCode::from(2);
        }
    };
    match run(&cfg) {
        Ok(stats) => {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(
                out,
                r#"{{"event":"exit","frames_rendered":{},"paints":{}}}"#,
                stats.frames_rendered, stats.paints
            );
            let _ = out.flush();
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("wb-testpattern: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_size_and_pos() {
        assert_eq!(parse_size("1280x720"), Ok((1280, 720)));
        assert!(parse_size("10x10").is_err());
        assert_eq!(parse_pos("-5,10"), Ok((-5, 10)));
    }
}
