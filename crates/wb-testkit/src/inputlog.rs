//! JSON Lines input log, flushed after every record so tests can tail it while the app runs.
//!
//! For `focus` and `activate` records, `pressed` is `true` when focus/activation was gained.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// Wall-clock microseconds since the UNIX epoch.
pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// Modifier state as seen by the receiving thread at receipt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// One input record. Unset optional fields are omitted from the JSON.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Record {
    /// Wall clock, microseconds since the UNIX epoch.
    pub t_us: u64,
    /// `mouse_move`, `button`, `dblclick`, `wheel`, `hwheel`, `mouse_leave`, `key`, `char`,
    /// `focus`, `activate`, `command`, ...
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub y: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_x: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_y: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub button: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pressed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delta: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vk: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extended: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeat: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ch: Option<String>,
    /// Physical key code name (GPU backend only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mods: Option<Mods>,
    /// Raw message name, e.g. `WM_LBUTTONDOWN` or the winit event name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wparam: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lparam: Option<i64>,
    /// Window class of the receiving window (`WbTestPattern`, `Button`, `Edit`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Handle of the receiving window (distinguishes `--nested` children of one class).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<u64>,
}

impl Record {
    /// New record stamped with the current wall clock.
    pub fn new(kind: &str) -> Self {
        Self {
            t_us: now_us(),
            kind: kind.to_owned(),
            ..Self::default()
        }
    }
}

/// Line-flushing JSONL writer.
pub struct InputLog<W: Write = File> {
    out: BufWriter<W>,
}

impl InputLog<File> {
    /// Create (truncate) the log file.
    pub fn create(path: &Path) -> io::Result<Self> {
        Ok(Self::new(File::create(path)?))
    }
}

impl<W: Write> InputLog<W> {
    /// Wrap any writer.
    pub fn new(w: W) -> Self {
        Self {
            out: BufWriter::new(w),
        }
    }

    /// Write one record as a single line and flush it.
    pub fn log(&mut self, rec: &Record) -> io::Result<()> {
        let mut line = serde_json::to_vec(rec).map_err(io::Error::other)?;
        line.push(b'\n');
        self.out.write_all(&line)?;
        self.out.flush()
    }

    /// Consume the log and return the inner writer.
    pub fn into_inner(self) -> Option<W> {
        self.out.into_inner().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_flushed_json_lines() {
        let mut log = InputLog::new(Vec::new());
        let mut r = Record::new("mouse_move");
        r.x = Some(100);
        r.y = Some(200);
        r.mods = Some(Mods {
            ctrl: true,
            shift: false,
            alt: false,
        });
        r.target = Some("WbTestPattern".into());
        log.log(&r).unwrap();
        log.log(&Record::new("char")).unwrap();
        let buf = log.into_inner().unwrap();
        let text = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(v["kind"], "mouse_move");
        assert_eq!(v["x"], 100);
        assert_eq!(v["mods"]["ctrl"], true);
        assert_eq!(v["target"], "WbTestPattern");
        assert!(v["t_us"].as_u64().unwrap() > 1_600_000_000_000_000);
        let v2: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert!(v2.get("x").is_none());
    }
}
