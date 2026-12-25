//! Durable lease journal (`03 §1-§3`): one JSON file per parked window, written **before** the
//! first mutation and deleted only after a verified restore.
//!
//! OS-agnostic: the entry types are plain data (the Linux entry is data only until M8); the only
//! platform code is the atomic-rename step in [`Journal::write`].
//!
//! Layout: [`Journal::default_dir`] is `<state root>/leases`, where the state root is
//! `$WB_STATE_DIR` if set, else `%LOCALAPPDATA%\WindowBridge` (Windows) /
//! `$XDG_STATE_HOME/windowbridge` (`~/.local/state/windowbridge`) (Linux).

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current journal schema version.
pub const SCHEMA: u32 = 1;
/// Environment variable overriding the state root (tests and the harness always set it).
pub const STATE_DIR_ENV: &str = "WB_STATE_DIR";

// ---------------------------------------------------------------------------------------------
// Entry types
// ---------------------------------------------------------------------------------------------

/// How a window is hidden while teleported (`01 §4`, ADR 0001).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ParkStrategy {
    /// `WS_EX_LAYERED | WS_EX_TRANSPARENT`, alpha 1, no taskbar button. Default.
    AlphaGhost,
    /// One client column left visible at the screen edge opposite the KVM edge.
    EdgeSliver,
    /// Fully outside the virtual screen (learned per-app only).
    Offscreen,
}

/// `SetLayeredWindowAttributes` state of a window that was already layered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layered {
    pub alpha: u8,
    /// COLORREF; `None` unless `LWA_COLORKEY` was set.
    pub color_key: Option<u32>,
    /// `LWA_*` flags (`LWA_COLORKEY = 1`, `LWA_ALPHA = 2`).
    pub flags: u32,
}

/// `WINDOWPLACEMENT` reduced to what restore needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    /// `SW_*` show command (1 normal, 2 minimised, 3 maximised).
    pub show_cmd: u32,
    /// `rcNormalPosition` as `[left, top, right, bottom]`.
    pub normal_rect: [i32; 4],
}

/// Windows-native part of a lease entry (pre-park values).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WinEntry {
    pub hwnd: u64,
    pub pid: u32,
    /// `GetProcessTimes` creation time as a 64-bit FILETIME.
    pub process_start_filetime: u64,
    pub exe: String,
    pub class: String,
    pub title_at_park: String,
    pub placement: Placement,
    /// `GetWindowRect` as `[x, y, w, h]`.
    pub rect: [i32; 4],
    pub ex_style: u32,
    pub layered: Option<Layered>,
    pub taskbar_tab_deleted: bool,
}

/// Linux-native part of a lease entry. Data only until M8.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinuxEntry {
    pub kwin_uuid: String,
    pub pid: u32,
    pub resource_class: String,
    pub caption: String,
    /// `[x, y, w, h]`
    pub frame_geometry: [i32; 4],
    pub opacity: f64,
    pub keep_above: bool,
    pub keep_below: bool,
    pub skip_taskbar: bool,
    pub skip_switcher: bool,
    pub skip_pager: bool,
    pub minimized: bool,
}

/// The OS-specific half of an entry; flattened into the lease JSON object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NativeEntry {
    Windows(WinEntry),
    Linux(LinuxEntry),
}

/// One journal file (`<lease_id>.json`), exactly the flat layout of `03 §2`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LeaseEntry {
    pub schema: u32,
    /// 16 lowercase hex digits.
    pub lease_id: String,
    /// RFC 3339 UTC, e.g. `2026-11-06T10:15:02Z`.
    pub created: String,
    pub peer_device_id: String,
    pub peer_name: String,
    pub park: ParkStrategy,
    #[serde(flatten)]
    pub native: NativeEntry,
}

/// Why a journal file could not be turned into a [`LeaseEntry`].
#[derive(Debug)]
pub enum ParseError {
    Invalid(String),
    UnknownSchema(u64),
}

impl LeaseEntry {
    /// A Windows entry with schema, a fresh lease id and the current time filled in.
    pub fn new_windows(
        peer_device_id: &str,
        peer_name: &str,
        park: ParkStrategy,
        win: WinEntry,
    ) -> Self {
        LeaseEntry {
            schema: SCHEMA,
            lease_id: new_lease_id(),
            created: rfc3339_utc(SystemTime::now()),
            peer_device_id: peer_device_id.to_owned(),
            peer_name: peer_name.to_owned(),
            park,
            native: NativeEntry::Windows(win),
        }
    }

    /// The Windows half, if this is a Windows entry.
    pub fn win(&self) -> Option<&WinEntry> {
        match &self.native {
            NativeEntry::Windows(w) => Some(w),
            NativeEntry::Linux(_) => None,
        }
    }

    /// A Linux entry with schema, a fresh lease id and the current time filled in (Phase 6).
    pub fn new_linux(
        peer_device_id: &str,
        peer_name: &str,
        park: ParkStrategy,
        lin: LinuxEntry,
    ) -> Self {
        LeaseEntry {
            schema: SCHEMA,
            lease_id: new_lease_id(),
            created: rfc3339_utc(SystemTime::now()),
            peer_device_id: peer_device_id.to_owned(),
            peer_name: peer_name.to_owned(),
            park,
            native: NativeEntry::Linux(lin),
        }
    }

    /// The Linux half, if this is a Linux entry.
    pub fn linux(&self) -> Option<&LinuxEntry> {
        match &self.native {
            NativeEntry::Linux(l) => Some(l),
            NativeEntry::Windows(_) => None,
        }
    }

    /// Parses one journal file; rejects unknown schema versions without interpreting the rest.
    pub fn from_json(text: &str) -> Result<LeaseEntry, ParseError> {
        let v: serde_json::Value =
            serde_json::from_str(text).map_err(|e| ParseError::Invalid(e.to_string()))?;
        match v.get("schema").and_then(serde_json::Value::as_u64) {
            Some(1) => {}
            Some(other) => return Err(ParseError::UnknownSchema(other)),
            None => return Err(ParseError::Invalid("missing numeric `schema`".into())),
        }
        let e: LeaseEntry =
            serde_json::from_value(v).map_err(|e| ParseError::Invalid(e.to_string()))?;
        if !valid_lease_id(&e.lease_id) {
            return Err(ParseError::Invalid(format!(
                "bad lease_id {:?}",
                e.lease_id
            )));
        }
        Ok(e)
    }
}

/// `true` for exactly 16 lowercase/uppercase hex digits (also what keeps ids path-safe).
pub fn valid_lease_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A fresh random-looking 16-hex lease id (per-process random hasher keys + time + counter).
pub fn new_lease_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut h = RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    h.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    h.write_u32(std::process::id());
    format!("{:016x}", h.finish())
}

/// `t` as RFC 3339 UTC with second precision.
pub fn rfc3339_utc(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

// ---------------------------------------------------------------------------------------------
// Pure geometry helpers
// ---------------------------------------------------------------------------------------------

/// Screen rectangle in physical pixels (signed: monitors can sit at negative coordinates).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl ScreenRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        ScreenRect { x, y, w, h }
    }
    /// From `[left, top, right, bottom]`.
    pub const fn from_ltrb(r: [i32; 4]) -> Self {
        ScreenRect {
            x: r[0],
            y: r[1],
            w: r[2] - r[0],
            h: r[3] - r[1],
        }
    }
    /// From `[x, y, w, h]`.
    pub const fn from_xywh(r: [i32; 4]) -> Self {
        ScreenRect {
            x: r[0],
            y: r[1],
            w: r[2],
            h: r[3],
        }
    }
    pub const fn right(&self) -> i32 {
        self.x + self.w
    }
    pub const fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub const fn area(&self) -> i64 {
        if self.w <= 0 || self.h <= 0 {
            0
        } else {
            self.w as i64 * self.h as i64
        }
    }
    /// Intersection area in px².
    pub fn overlap_area(&self, o: &ScreenRect) -> i64 {
        let w = (self.right().min(o.right()) - self.x.max(o.x)).max(0) as i64;
        let h = (self.bottom().min(o.bottom()) - self.y.max(o.y)).max(0) as i64;
        w * h
    }
}

/// Failure-restore position (`03 §3`): centred on `work_area`, each dimension shrunk to 90 % of
/// the work area if larger so the window stays reachable. Sizes below 1 are clamped to 1.
pub fn centre_rect(work_area: ScreenRect, w: i32, h: i32) -> ScreenRect {
    let max_w = (work_area.w as i64 * 9 / 10).max(1) as i32;
    let max_h = (work_area.h as i64 * 9 / 10).max(1) as i32;
    let (w, h) = (w.max(1).min(max_w), h.max(1).min(max_h));
    ScreenRect {
        x: work_area.x + (work_area.w - w) / 2,
        y: work_area.y + (work_area.h - h) / 2,
        w,
        h,
    }
}

/// Fraction (0..=1) of `rect`'s area lying inside `work_area` (the >= 50 % original-placement
/// rule). An empty `rect` yields 0. For several monitors, sum the per-monitor overlaps (work
/// areas do not overlap) and divide by the area yourself, or use [`overlap_fraction_multi`].
pub fn overlap_fraction(rect: ScreenRect, work_area: ScreenRect) -> f64 {
    overlap_fraction_multi(rect, std::slice::from_ref(&work_area))
}

/// Like [`overlap_fraction`] against the union of non-overlapping work areas.
pub fn overlap_fraction_multi(rect: ScreenRect, work_areas: &[ScreenRect]) -> f64 {
    let a = rect.area();
    if a == 0 {
        return 0.0;
    }
    let inter: i64 = work_areas.iter().map(|w| rect.overlap_area(w)).sum();
    (inter as f64 / a as f64).min(1.0)
}

// ---------------------------------------------------------------------------------------------
// Journal directory
// ---------------------------------------------------------------------------------------------

/// A file in the journal directory that was not a usable entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// Unparseable; moved aside to `moved_to` (`<name>.corrupt`), never deleted.
    Corrupt {
        path: PathBuf,
        moved_to: Option<PathBuf>,
        error: String,
    },
    /// Valid JSON with a `schema` this build does not know; left in place.
    UnknownSchema { path: PathBuf, schema: u64 },
}

/// Result of [`Journal::list`].
#[derive(Debug, Default)]
pub struct Listing {
    pub entries: Vec<LeaseEntry>,
    pub problems: Vec<Problem>,
}

/// The state root: `$WB_STATE_DIR` if set, else `%LOCALAPPDATA%\WindowBridge` (Windows) /
/// `$XDG_STATE_HOME/windowbridge` (Linux). Holds `leases/` and `app_profiles.json`.
pub fn state_root() -> PathBuf {
    if let Some(root) = std::env::var_os(STATE_DIR_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(root);
    }
    #[cfg(windows)]
    let root = std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("WindowBridge"));
    #[cfg(not(windows))]
    let root = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(|p| PathBuf::from(p).join("windowbridge"))
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state/windowbridge"))
        });
    root.unwrap_or_else(|| std::env::temp_dir().join("windowbridge"))
}
/// Handle on a journal directory.
#[derive(Clone, Debug)]
pub struct Journal {
    dir: PathBuf,
}

impl Journal {
    /// Opens (creating if needed) the journal in `dir`.
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Journal> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Journal { dir })
    }

    /// `<state root>/leases`; see the module docs. Falls back to a `windowbridge/leases` dir
    /// under the OS temp dir if no home/profile variable exists (should not happen).
    pub fn default_dir() -> PathBuf {
        state_root().join("leases")
    }

    /// Opens [`Journal::default_dir`].
    pub fn open_default() -> io::Result<Journal> {
        Self::open(Self::default_dir())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path_of(&self, lease_id: &str) -> io::Result<PathBuf> {
        if !valid_lease_id(lease_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "lease_id must be 16 hex digits",
            ));
        }
        Ok(self.dir.join(format!("{lease_id}.json")))
    }

    /// Atomically writes (create or replace) the entry: temp file in the same directory, write,
    /// `sync_all`, rename over the target (Windows: `MoveFileExW(REPLACE_EXISTING |
    /// WRITE_THROUGH)`; unix: `rename` + directory fsync). Durable when this returns.
    pub fn write(&self, entry: &LeaseEntry) -> io::Result<()> {
        let target = self.path_of(&entry.lease_id)?;
        let tmp = self
            .dir
            .join(format!("{}.json.tmp{}", entry.lease_id, std::process::id()));
        let json = serde_json::to_vec_pretty(entry).map_err(io::Error::other)?;
        let res = (|| {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&json)?;
            f.sync_all()?;
            drop(f);
            replace_file(&tmp, &target)?;
            sync_dir(&self.dir)
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    /// Deletes the entry; `Ok` if it does not exist (idempotent).
    pub fn remove(&self, lease_id: &str) -> io::Result<()> {
        match fs::remove_file(self.path_of(lease_id)?) {
            Ok(()) => sync_dir(&self.dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Reads one entry (`None` if absent or unusable; use [`Journal::list`] for diagnostics).
    pub fn read(&self, lease_id: &str) -> Option<LeaseEntry> {
        let text = fs::read_to_string(self.path_of(lease_id).ok()?).ok()?;
        LeaseEntry::from_json(&text).ok()
    }

    /// All usable entries (sorted by `created`, then id) plus the problems found. Corrupt files
    /// are renamed to `<name>.corrupt`; temp files and `*.corrupt` files are ignored. Never panics.
    pub fn list(&self) -> io::Result<Listing> {
        let mut out = Listing::default();
        for de in fs::read_dir(&self.dir)? {
            let Ok(de) = de else { continue };
            let path = de.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let text =
                match fs::read(&path).map(|b| String::from_utf8(b).map_err(|e| e.to_string())) {
                    Ok(Ok(t)) => t,
                    Ok(Err(e)) => {
                        out.problems.push(self.quarantine(path, e));
                        continue;
                    }
                    Err(e) => {
                        out.problems.push(self.quarantine(path, e.to_string()));
                        continue;
                    }
                };
            match LeaseEntry::from_json(&text) {
                Ok(e) => out.entries.push(e),
                Err(ParseError::UnknownSchema(schema)) => {
                    out.problems.push(Problem::UnknownSchema { path, schema });
                }
                Err(ParseError::Invalid(e)) => out.problems.push(self.quarantine(path, e)),
            }
        }
        out.entries
            .sort_by(|a, b| (&a.created, &a.lease_id).cmp(&(&b.created, &b.lease_id)));
        Ok(out)
    }

    fn quarantine(&self, path: PathBuf, error: String) -> Problem {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".corrupt");
        let mut dest = path.with_file_name(&name);
        let mut n = 1;
        while dest.exists() {
            let mut nn = name.clone();
            nn.push(format!(".{n}"));
            dest = path.with_file_name(nn);
            n += 1;
        }
        let moved_to = fs::rename(&path, &dest).ok().map(|()| dest);
        Problem::Corrupt {
            path,
            moved_to,
            error,
        }
    }
}

#[cfg(windows)]
pub(crate) fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows::core::PCWSTR;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let (f, t) = (wide(from), wide(to));
    // SAFETY: both buffers are NUL-terminated and outlive the call.
    unsafe {
        MoveFileExW(
            PCWSTR(f.as_ptr()),
            PCWSTR(t.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

#[cfg(not(windows))]
pub(crate) fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

#[cfg(windows)]
pub(crate) fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(()) // MOVEFILE_WRITE_THROUGH flushes the rename itself.
}

#[cfg(not(windows))]
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN: &str = r#"{ "schema": 1, "lease_id": "9f3c2a71d0e4b815", "created": "2026-11-06T10:15:02Z",
  "peer_device_id": "…", "peer_name": "linux-ai",
  "hwnd": 132948, "pid": 8812, "process_start_filetime": 133950000000000000,
  "exe": "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
  "class": "Chrome_WidgetWin_1", "title_at_park": "…",
  "placement": { "show_cmd": 1, "normal_rect": [100, 80, 1380, 800] },
  "rect": [100, 80, 1280, 720], "ex_style": 872415,
  "layered": { "alpha": 255, "color_key": null, "flags": 2 },
  "park": "AlphaGhost", "taskbar_tab_deleted": true }"#;

    fn sample(id: &str) -> LeaseEntry {
        let mut e = LeaseEntry::from_json(GOLDEN).unwrap();
        e.lease_id = id.to_owned();
        e
    }

    #[test]
    fn golden_roundtrip_is_exactly_the_flat_layout() {
        let e = LeaseEntry::from_json(GOLDEN).unwrap();
        let w = e.win().expect("windows entry");
        assert_eq!(
            (w.hwnd, w.pid, w.process_start_filetime),
            (132_948, 8812, 133_950_000_000_000_000)
        );
        assert_eq!(
            w.layered,
            Some(Layered {
                alpha: 255,
                color_key: None,
                flags: 2
            })
        );
        assert_eq!(e.park, ParkStrategy::AlphaGhost);
        let golden: serde_json::Value = serde_json::from_str(GOLDEN).unwrap();
        assert_eq!(serde_json::to_value(&e).unwrap(), golden);
        // And through the pretty printer used on disk.
        let back = LeaseEntry::from_json(&serde_json::to_string_pretty(&e).unwrap()).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn null_layered_roundtrips() {
        let mut e = sample("0123456789abcdef");
        if let NativeEntry::Windows(w) = &mut e.native {
            w.layered = None;
        }
        let v = serde_json::to_value(&e).unwrap();
        assert!(v["layered"].is_null());
        assert_eq!(LeaseEntry::from_json(&v.to_string()).unwrap(), e);
    }

    #[test]
    fn linux_entry_is_flat_and_distinguished() {
        let e = LeaseEntry {
            schema: 1,
            lease_id: "00000000000000aa".into(),
            created: "2026-11-06T10:15:02Z".into(),
            peer_device_id: "d".into(),
            peer_name: "PC-Tim".into(),
            park: ParkStrategy::EdgeSliver,
            native: NativeEntry::Linux(LinuxEntry {
                kwin_uuid: "{1-2}".into(),
                pid: 7,
                resource_class: "kate".into(),
                caption: "c".into(),
                frame_geometry: [1, 2, 3, 4],
                opacity: 1.0,
                keep_above: false,
                keep_below: false,
                skip_taskbar: false,
                skip_switcher: true,
                skip_pager: false,
                minimized: false,
            }),
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["kwin_uuid"], "{1-2}");
        assert!(v.get("native").is_none());
        let back = LeaseEntry::from_json(&v.to_string()).unwrap();
        assert_eq!(back, e);
        assert!(back.win().is_none());
    }

    #[test]
    fn unknown_schema_and_bad_ids_rejected() {
        let v = GOLDEN.replace("\"schema\": 1", "\"schema\": 2");
        assert!(matches!(
            LeaseEntry::from_json(&v),
            Err(ParseError::UnknownSchema(2))
        ));
        let v = GOLDEN.replace("9f3c2a71d0e4b815", "..\\evil");
        assert!(matches!(
            LeaseEntry::from_json(&v),
            Err(ParseError::Invalid(_))
        ));
        assert!(LeaseEntry::from_json("{").is_err());
    }

    #[test]
    fn lease_ids_and_timestamps() {
        let a = new_lease_id();
        assert!(valid_lease_id(&a));
        assert_ne!(a, new_lease_id());
        assert_eq!(rfc3339_utc(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        let t = UNIX_EPOCH + std::time::Duration::from_secs(1_782_468_902);
        assert_eq!(rfc3339_utc(t), "2026-06-26T10:15:02Z");
        let leap = UNIX_EPOCH + std::time::Duration::from_secs(951_782_400); // 2000-02-29
        assert_eq!(rfc3339_utc(leap), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn write_list_remove_cycle() {
        let td = tempfile::tempdir().unwrap();
        let j = Journal::open(td.path().join("leases")).unwrap();
        let (a, b) = (sample("00000000000000a1"), sample("00000000000000b2"));
        j.write(&a).unwrap();
        j.write(&b).unwrap();
        j.write(&a).unwrap(); // replace
        let l = j.list().unwrap();
        assert!(l.problems.is_empty());
        assert_eq!(l.entries.len(), 2);
        assert_eq!(j.read("00000000000000a1"), Some(a));
        j.remove("00000000000000a1").unwrap();
        j.remove("00000000000000a1").unwrap(); // idempotent
        assert_eq!(j.list().unwrap().entries.len(), 1);
        // no temp files left behind
        let names: Vec<_> = fs::read_dir(j.dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["00000000000000b2.json"]);
        assert!(j.remove("../x").is_err());
    }

    #[test]
    fn corrupt_files_are_moved_aside_and_unknown_schema_kept() {
        let td = tempfile::tempdir().unwrap();
        let j = Journal::open(td.path()).unwrap();
        fs::write(td.path().join("00000000000000c3.json"), "{ not json").unwrap();
        fs::write(td.path().join("00000000000000d4.json"), [0xff, 0xfe, 0x00]).unwrap();
        fs::write(
            td.path().join("00000000000000e5.json"),
            GOLDEN.replace("\"schema\": 1", "\"schema\": 9"),
        )
        .unwrap();
        j.write(&sample("00000000000000f6")).unwrap();
        let l = j.list().unwrap();
        assert_eq!(l.entries.len(), 1);
        assert_eq!(l.problems.len(), 3);
        assert!(td.path().join("00000000000000c3.json.corrupt").exists());
        assert!(td.path().join("00000000000000d4.json.corrupt").exists());
        assert!(td.path().join("00000000000000e5.json").exists());
        assert!(
            l.problems
                .iter()
                .any(|p| matches!(p, Problem::UnknownSchema { schema: 9, .. }))
        );
        // second listing: corrupt ones are gone from the radar, schema-9 still reported
        let l2 = j.list().unwrap();
        assert_eq!((l2.entries.len(), l2.problems.len()), (1, 1));
    }

    #[test]
    fn state_dir_env_override() {
        // Single test touching the env var in this crate's tests.
        // SAFETY: no other test in this binary reads or writes WB_STATE_DIR.
        unsafe { std::env::set_var(STATE_DIR_ENV, "X:/wb-state") };
        assert_eq!(
            Journal::default_dir(),
            PathBuf::from("X:/wb-state").join("leases")
        );
        unsafe { std::env::remove_var(STATE_DIR_ENV) };
        assert!(Journal::default_dir().ends_with("leases"));
    }

    #[test]
    fn centre_basic_and_taskbar_offset() {
        // 4K, taskbar at the bottom (48 px): work area 3840x2112.
        let wa = ScreenRect::new(0, 0, 3840, 2112);
        let r = centre_rect(wa, 1280, 720);
        assert_eq!(r, ScreenRect::new(1280, 696, 1280, 720));
        // taskbar on the left: work area starts at x = 48
        let wa = ScreenRect::new(48, 0, 1872, 1080);
        let r = centre_rect(wa, 800, 600);
        assert_eq!((r.x, r.y), (48 + 536, 240));
        // work area on a secondary-style negative origin
        let r = centre_rect(ScreenRect::new(-1920, -100, 1920, 1000), 100, 100);
        assert_eq!((r.x, r.y), (-1010, 350));
    }

    #[test]
    fn centre_shrinks_oversize_windows_to_90_percent() {
        let wa = ScreenRect::new(0, 0, 1920, 1040);
        let r = centre_rect(wa, 4000, 500);
        assert_eq!((r.w, r.h), (1728, 500));
        assert_eq!((r.x, r.y), (96, 270));
        let r = centre_rect(wa, 5000, 5000);
        assert_eq!((r.w, r.h), (1728, 936));
        assert_eq!((r.x, r.y), (96, 52));
        assert_eq!(centre_rect(wa, 0, -5).w, 1);
        // odd sizes: floor division, never outside the work area
        let r = centre_rect(ScreenRect::new(0, 0, 1001, 1001), 10, 11);
        assert_eq!((r.x, r.y), (495, 495));
    }

    #[test]
    fn overlap_rules() {
        let wa = ScreenRect::new(0, 0, 1000, 1000);
        assert_eq!(
            overlap_fraction(ScreenRect::new(100, 100, 200, 200), wa),
            1.0
        );
        assert_eq!(overlap_fraction(ScreenRect::new(900, 0, 200, 100), wa), 0.5);
        assert_eq!(
            overlap_fraction(ScreenRect::new(1000, 0, 200, 100), wa),
            0.0
        );
        assert_eq!(
            overlap_fraction(ScreenRect::new(-100, -100, 0, 50), wa),
            0.0
        );
        // window larger than the work area: 1000x1000 of 2000x2000 = 0.25
        assert_eq!(
            overlap_fraction(ScreenRect::new(-500, -500, 2000, 2000), wa),
            0.25
        );
        // taskbar-offset work area
        let wa = ScreenRect::new(0, 0, 1920, 1040);
        let f = overlap_fraction(ScreenRect::new(100, 1000, 800, 200), wa);
        assert!((f - 0.2).abs() < 1e-9, "{f}");
        // two side-by-side monitors; window straddling them is fully covered
        let wa2 = [
            ScreenRect::new(0, 0, 1000, 1000),
            ScreenRect::new(1000, 0, 1000, 1000),
        ];
        assert_eq!(
            overlap_fraction_multi(ScreenRect::new(800, 100, 400, 400), &wa2),
            1.0
        );
        assert_eq!(
            overlap_fraction_multi(ScreenRect::new(0, 0, 0, 0), &wa2),
            0.0
        );
    }
}
