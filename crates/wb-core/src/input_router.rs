//! Input routing policy (`02 §2-§5`, M5): pure decisions, no OS calls, no clocks of its own
//! (time is always passed in as milliseconds).
//!
//! * [`decide`] turns window facts into a profile + per-input-kind routes (class column first,
//!   then `XamlHosted`, then child counts) and the view-only reasons (`02 §3`).
//! * [`ladder`] / [`next_route`]: the escalation ladder per input kind (`02 §5`).
//! * [`Escalator`]: the closed-loop rule (known interactive leaf or accepted-before AND 3 no-effect
//!   clicks at >= 3 distinct points within 10 s; never on a continuously animating window).
//! * [`ProfileCache`]: `app_profiles.json` (schema 1) in the state dir, written atomically.
//! * Coordinate math, double-click decision, wheel accumulation, key lParam bits, HID -> VK and
//!   the 2000 events/s limiter.

use crate::journal::{ParkStrategy, replace_file, rfc3339_utc, state_root, sync_dir};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use wb_proto::{Button, InputEvent, Profile, ViewOnlyReason};

// ---------------------------------------------------------------------------------------------
// Kinds and routes
// ---------------------------------------------------------------------------------------------

/// The input kinds a profile is learned for (one app can differ per kind: Terminal wheel =
/// `InputSite`, mouse = `ViewOnly`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Kind {
    Mouse,
    Wheel,
    Key,
    Text,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Mouse, Kind::Wheel, Kind::Key, Kind::Text];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Mouse => "mouse",
            Kind::Wheel => "wheel",
            Kind::Key => "key",
            Kind::Text => "text",
        }
    }

    pub fn is_pointer(self) -> bool {
        matches!(self, Kind::Mouse | Kind::Wheel)
    }

    /// The kind of an event (`PointerLeave` and moves count as mouse).
    pub fn of(ev: &InputEvent) -> Kind {
        match ev {
            InputEvent::PointerMove { .. }
            | InputEvent::PointerRelative { .. }
            | InputEvent::PointerButton { .. }
            | InputEvent::PointerLeave => Kind::Mouse,
            InputEvent::Wheel { .. } => Kind::Wheel,
            InputEvent::Key { .. } => Kind::Key,
            InputEvent::Text { .. } => Kind::Text,
        }
    }
}

/// Which window an event is posted to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Route {
    /// `RealChildWindowFromPoint` descent to the leaf (pointer).
    Descent,
    /// The top-level window itself.
    TopLevel,
    /// The visible render child (`Chrome_RenderWidgetHostHWND`, ...).
    RenderChild,
    /// `GetGUIThreadInfo().hwndFocus` (keys, text).
    Focus,
    /// The `Windows.UI.Input.InputSite.WindowClass` descendant.
    InputSite,
    /// Real input through the cursor (off by default, `02 §6`).
    MicroWarp,
    /// No injection.
    ViewOnly,
}

impl Route {
    /// The wire profile that names this route (`InjectOutcome::Escalated`).
    pub fn wire_profile(self) -> Profile {
        match self {
            Route::Descent => Profile::NestedWin32,
            Route::TopLevel | Route::RenderChild | Route::Focus => Profile::SingleCanvas,
            Route::InputSite => Profile::XamlHosted,
            Route::MicroWarp => Profile::MicroWarp,
            Route::ViewOnly => Profile::ViewOnly,
        }
    }
}

/// How modifiers reach the target (`02 §2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModifierMode {
    /// `AttachThreadInput` worker sets the target thread's keyboard state.
    Attach,
    /// Posted messages only (modifier chords will arrive without their modifier).
    None,
}

/// Per input kind routes + modifier mode: the cached unit (`app_profiles.json`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InputProfile {
    pub mouse: Route,
    pub wheel: Route,
    pub key: Route,
    pub text: Route,
    pub modifier: ModifierMode,
}

impl InputProfile {
    pub fn route(&self, kind: Kind) -> Route {
        match kind {
            Kind::Mouse => self.mouse,
            Kind::Wheel => self.wheel,
            Kind::Key => self.key,
            Kind::Text => self.text,
        }
    }

    pub fn set_route(&mut self, kind: Kind, r: Route) {
        match kind {
            Kind::Mouse => self.mouse = r,
            Kind::Wheel => self.wheel = r,
            Kind::Key => self.key = r,
            Kind::Text => self.text = r,
        }
    }

    pub const fn all(route: Route, key: Route, modifier: ModifierMode) -> InputProfile {
        InputProfile {
            mouse: route,
            wheel: route,
            key,
            text: key,
            modifier,
        }
    }

    pub const fn view_only() -> InputProfile {
        InputProfile::all(Route::ViewOnly, Route::ViewOnly, ModifierMode::None)
    }

    /// Classic Win32 / GDI / Explorer.
    pub const fn nested() -> InputProfile {
        InputProfile::all(Route::Descent, Route::Focus, ModifierMode::Attach)
    }

    /// Chromium / winit / SDL: one canvas, top-level for clicks and wheel.
    pub const fn single_canvas() -> InputProfile {
        InputProfile::all(Route::TopLevel, Route::Focus, ModifierMode::Attach)
    }

    /// XAML host: keys and wheel go to the `InputSite` child; pointer is tried there too.
    pub const fn xaml() -> InputProfile {
        InputProfile::all(Route::InputSite, Route::InputSite, ModifierMode::Attach)
    }

    /// Windows Terminal (S2): clicks never arrived (`ViewOnly`), wheel and keys via `InputSite`.
    pub const fn terminal() -> InputProfile {
        InputProfile {
            mouse: Route::ViewOnly,
            wheel: Route::InputSite,
            key: Route::InputSite,
            text: Route::InputSite,
            modifier: ModifierMode::Attach,
        }
    }

    /// True when every kind is `ViewOnly`.
    pub fn is_view_only(&self) -> bool {
        Kind::ALL.iter().all(|&k| self.route(k) == Route::ViewOnly)
    }
}

/// Escalation ladder for `kind` starting at `default` (`02 §5`): the default, the other routes of
/// the same family (descent <-> top-level <-> render child; keys: focus <-> top-level), the
/// `InputSite` route, `MicroWarp` (only when `micro_warp` is true and the kind is a pointer
/// kind), then `ViewOnly`. A `ViewOnly` default stays alone.
pub fn ladder(kind: Kind, default: Route, micro_warp: bool) -> Vec<Route> {
    if default == Route::ViewOnly {
        return vec![Route::ViewOnly];
    }
    let family: &[Route] = if kind.is_pointer() {
        &[Route::Descent, Route::TopLevel, Route::RenderChild]
    } else {
        &[Route::Focus, Route::TopLevel]
    };
    let mut v = vec![default];
    for &r in family.iter().chain([&Route::InputSite]) {
        if !v.contains(&r) {
            v.push(r);
        }
    }
    if micro_warp && kind.is_pointer() {
        v.push(Route::MicroWarp);
    }
    v.push(Route::ViewOnly);
    v
}

/// The route after `current` on the ladder that starts at `default`. `ViewOnly` is final.
/// A `current` that is not on the ladder (e.g. a cached odd value) restarts from the default.
pub fn next_route(kind: Kind, default: Route, current: Route, micro_warp: bool) -> Route {
    let l = ladder(kind, default, micro_warp);
    match l.iter().position(|&r| r == current) {
        Some(i) => l.get(i + 1).copied().unwrap_or(Route::ViewOnly),
        None => l.first().copied().unwrap_or(Route::ViewOnly),
    }
}

// ---------------------------------------------------------------------------------------------
// Classification (pure part of `classify`)
// ---------------------------------------------------------------------------------------------

/// What `wb_win32::input::classify` observes about a window.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    /// Top-level window class.
    pub class: String,
    /// Executable file name (any case), may be empty.
    pub exe_name: String,
    /// `WS_EX_NOREDIRECTIONBITMAP`.
    pub no_redirection_bitmap: bool,
    /// Classes of the visible descendants.
    pub visible_child_classes: Vec<String>,
    /// Any descendant is an `InputSite` / `DesktopWindowXamlSource`.
    pub has_input_site: bool,
    /// Token elevated, or the token could not be queried (access denied).
    pub elevated: bool,
    /// Display affinity is not `WDA_NONE`.
    pub protected: bool,
}

/// Result of [`decide`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub profile: Profile,
    pub input: InputProfile,
    pub view_only: Option<ViewOnlyReason>,
    /// Which rule fired (diagnostics only).
    pub why: &'static str,
}

/// Built-in blocklist (`05 §5`): processes of common anti-cheat systems. Lower case file names.
pub const BLOCKLIST: &[&str] = &[
    "easyanticheat.exe",
    "easyanticheat_eos.exe",
    "beservice.exe",
    "battleye.exe",
    "vgc.exe",
    "vgtray.exe",
    "faceitclient.exe",
    "esea.exe",
];

pub fn is_blocklisted(exe_name: &str, user_blocklist: &[String]) -> bool {
    let n = exe_name.to_ascii_lowercase();
    BLOCKLIST.contains(&n.as_str()) || user_blocklist.iter().any(|b| b.eq_ignore_ascii_case(&n))
}

const SINGLE_CANVAS_CLASSES: &[&str] = &[
    "Chrome_WidgetWin_1",
    "SDL_app",
    "UnrealWindow",
    "Godot_Engine",
    "UnityWndClass",
];

const XAML_CLASSES: &[&str] = &[
    "ApplicationFrameWindow",
    "CASCADIA_HOSTING_WINDOW_CLASS",
    "WinUIDesktopWin32WindowClass",
];

/// Classic child controls that count towards `NestedWin32` (case-insensitive; prefix match for
/// the RichEdit family).
const CLASSIC_CONTROLS: &[&str] = &[
    "button",
    "edit",
    "syslistview32",
    "systreeview32",
    "combobox",
    "comboboxex32",
    "directuihwnd",
    "scrollbar",
    "static",
    "msctls_statusbar32",
    "listbox",
    "toolbarwindow32",
    "systabcontrol32",
    "msctls_trackbar32",
    "msctls_progress32",
    "sysheader32",
];

pub fn is_classic_control(class: &str) -> bool {
    let c = class.to_ascii_lowercase();
    CLASSIC_CONTROLS.contains(&c.as_str()) || c.starts_with("richedit")
}

/// A leaf class that is known to react to clicks (the escalation rule only counts clicks posted
/// to these, `02 §5`).
pub fn is_interactive_class(class: &str) -> bool {
    let c = class.to_ascii_lowercase();
    matches!(
        c.as_str(),
        "button"
            | "edit"
            | "syslistview32"
            | "systreeview32"
            | "combobox"
            | "comboboxex32"
            | "directuihwnd"
            | "toolbarwindow32"
            | "systabcontrol32"
            | "listbox"
    ) || c.starts_with("richedit")
}

/// Curated per-application defaults (`02 §5`), built from the S2 measurements where marked.
/// `exe_name` is lower-cased by the caller or not (compared case-insensitively).
pub fn curated(exe_name: &str, class: &str) -> Option<(Profile, InputProfile)> {
    let exe = exe_name.to_ascii_lowercase();
    Some(match exe.as_str() {
        // S2: Chrome measured; Edge/VS Code/Discord/Slack share the Chromium window class.
        "chrome.exe" | "msedge.exe" | "code.exe" | "discord.exe" | "slack.exe" | "brave.exe"
        | "vivaldi.exe" | "opera.exe" | "teams.exe" => {
            (Profile::SingleCanvas, InputProfile::single_canvas())
        }
        // S2: items view = DirectUIHWND leaf by descent.
        "explorer.exe" => (Profile::NestedWin32, InputProfile::nested()),
        // S2: clicks never reached Terminal; wheel/keys via the InputSite child.
        "windowsterminal.exe" | "wt.exe" => (Profile::XamlHosted, InputProfile::terminal()),
        // S2: classic Win32.
        "charmap.exe" | "mspaint.exe" | "calc.exe" if class != "ApplicationFrameWindow" => {
            (Profile::NestedWin32, InputProfile::nested())
        }
        // Not measured: classic Win32 frames.
        "winword.exe" | "excel.exe" | "powerpnt.exe" | "outlook.exe" => {
            (Profile::NestedWin32, InputProfile::nested())
        }
        _ => return None,
    })
}

/// Classify a window from facts (`02 §3`): view-only reasons, curated table, class column,
/// `XamlHosted` signature, child-count rules.
pub fn decide(f: &Facts, user_blocklist: &[String]) -> Decision {
    let vo = |r: ViewOnlyReason, why| Decision {
        profile: Profile::ViewOnly,
        input: InputProfile::view_only(),
        view_only: Some(r),
        why,
    };
    if f.protected {
        return vo(ViewOnlyReason::Protected, "capture-protected");
    }
    if f.elevated {
        return vo(ViewOnlyReason::Elevated, "elevated target (UIPI)");
    }
    if is_blocklisted(&f.exe_name, user_blocklist) {
        return vo(ViewOnlyReason::Blocklisted, "blocklist");
    }
    let ok = |profile, input, why| Decision {
        profile,
        input,
        view_only: None,
        why,
    };
    if let Some((p, i)) = curated(&f.exe_name, &f.class) {
        return ok(p, i, "curated table");
    }
    if SINGLE_CANVAS_CLASSES.contains(&f.class.as_str()) {
        return ok(
            Profile::SingleCanvas,
            InputProfile::single_canvas(),
            "class table",
        );
    }
    // Explorer's XAML address bar must not make the whole window XAML.
    if matches!(f.class.as_str(), "CabinetWClass" | "ExploreWClass") {
        return ok(
            Profile::NestedWin32,
            InputProfile::nested(),
            "explorer class",
        );
    }
    if f.class == "CASCADIA_HOSTING_WINDOW_CLASS" {
        return ok(
            Profile::XamlHosted,
            InputProfile::terminal(),
            "terminal class",
        );
    }
    let xaml = f.no_redirection_bitmap
        || XAML_CLASSES.contains(&f.class.as_str())
        || f.class.starts_with("HwndWrapper[")
        || f.has_input_site;
    if xaml {
        return ok(Profile::XamlHosted, InputProfile::xaml(), "xaml signature");
    }
    let classic = f
        .visible_child_classes
        .iter()
        .filter(|c| is_classic_control(c))
        .count();
    if classic >= 2 {
        return ok(
            Profile::NestedWin32,
            InputProfile::nested(),
            ">=2 classic visible children",
        );
    }
    if f.visible_child_classes.len() <= 1 {
        return ok(
            Profile::SingleCanvas,
            InputProfile::single_canvas(),
            "<=1 visible child",
        );
    }
    ok(
        Profile::NestedWin32,
        InputProfile::nested(),
        "several visible children of unknown classes",
    )
}

// ---------------------------------------------------------------------------------------------
// Closed loop (`02 §5`)
// ---------------------------------------------------------------------------------------------

/// Window for a no-effect streak.
pub const NO_EFFECT_WINDOW_MS: u64 = 10_000;
/// Clicks needed.
pub const NO_EFFECT_CLICKS: usize = 3;
/// Distinct points needed (pairwise at least [`DISTINCT_PX`] apart).
pub const NO_EFFECT_POINTS: usize = 3;
pub const DISTINCT_PX: i32 = 8;

/// What the closed loop concluded for one finished click.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// An effect was seen (or the window is animating so there is no evidence either way).
    Delivered,
    /// No effect, not (yet) grounds to escalate.
    NoEffect,
    /// 3 qualifying no-effect clicks: move to the next route.
    Escalate,
}

/// Escalation state of one lease's pointer path.
#[derive(Debug, Default)]
pub struct Escalator {
    /// `(t_ms, x, y)` of qualifying no-effect clicks inside the window.
    streak: Vec<(u64, i32, i32)>,
    /// The app accepted a click at least once (this session or from the cache).
    pub accepted: bool,
}

impl Escalator {
    pub fn new(accepted_before: bool) -> Self {
        Escalator {
            streak: Vec::new(),
            accepted: accepted_before,
        }
    }

    /// One click finished. `leaf_interactive` = the posted-to leaf is a known interactive class,
    /// `animating` = the window is continuously animating (dirty tiles are no signal then),
    /// `effect` = something near the click changed within the watch window.
    pub fn on_click(
        &mut self,
        now_ms: u64,
        x: i32,
        y: i32,
        leaf_interactive: bool,
        animating: bool,
        effect: bool,
    ) -> Verdict {
        if effect {
            self.streak.clear();
            self.accepted = true;
            return Verdict::Delivered;
        }
        if animating {
            return Verdict::Delivered;
        }
        if !(leaf_interactive || self.accepted) {
            return Verdict::NoEffect;
        }
        self.streak
            .retain(|(t, _, _)| now_ms.saturating_sub(*t) <= NO_EFFECT_WINDOW_MS);
        self.streak.push((now_ms, x, y));
        if self.streak.len() >= NO_EFFECT_CLICKS
            && distinct_points(&self.streak) >= NO_EFFECT_POINTS
        {
            self.streak.clear();
            return Verdict::Escalate;
        }
        Verdict::NoEffect
    }

    pub fn reset_streak(&mut self) {
        self.streak.clear();
    }
}

fn distinct_points(s: &[(u64, i32, i32)]) -> usize {
    let mut kept: Vec<(i32, i32)> = Vec::new();
    for &(_, x, y) in s {
        if kept
            .iter()
            .all(|&(kx, ky)| (kx - x).abs().max((ky - y).abs()) >= DISTINCT_PX)
        {
            kept.push((x, y));
        }
    }
    kept.len()
}

/// A lease's routing state: the profile in force, where each kind started, the escalator.
#[derive(Debug)]
pub struct RouterState {
    pub profile: InputProfile,
    defaults: InputProfile,
    pub mouse_loop: Escalator,
    pub micro_warp: bool,
    pub escalations: u32,
}

impl RouterState {
    pub fn new(profile: InputProfile, accepted_before: bool) -> Self {
        RouterState {
            profile,
            defaults: profile,
            mouse_loop: Escalator::new(accepted_before),
            micro_warp: false,
            escalations: 0,
        }
    }

    /// Escalate `kind` one step down its ladder; returns the new route.
    pub fn escalate(&mut self, kind: Kind) -> Route {
        let cur = self.profile.route(kind);
        let next = next_route(kind, self.defaults.route(kind), cur, self.micro_warp);
        self.profile.set_route(kind, next);
        self.escalations += 1;
        self.mouse_loop.reset_streak();
        next
    }
}

// ---------------------------------------------------------------------------------------------
// app_profiles.json
// ---------------------------------------------------------------------------------------------

pub const CACHE_SCHEMA: u32 = 1;
pub const CACHE_FILE: &str = "app_profiles.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntry {
    pub input_profile: InputProfile,
    pub park_strategy: Option<ParkStrategy>,
    /// RFC 3339 UTC of the last verification.
    pub verified_at: String,
    pub agent_version: String,
    pub successes: u64,
    pub failures: u64,
}

#[derive(Serialize, Deserialize)]
struct CacheFile {
    schema: u32,
    profiles: BTreeMap<String, CacheEntry>,
}

/// Learned profiles keyed by (exe path, top-level class).
#[derive(Debug)]
pub struct ProfileCache {
    path: PathBuf,
    entries: BTreeMap<String, CacheEntry>,
    dirty: bool,
}

/// `<state root>/app_profiles.json`.
pub fn default_cache_path() -> PathBuf {
    state_root().join(CACHE_FILE)
}

/// The cache key: lower-cased exe path (Windows paths are case-insensitive) + `|` + class.
pub fn cache_key(exe_path: &str, class: &str) -> String {
    format!("{}|{class}", exe_path.to_ascii_lowercase())
}

impl ProfileCache {
    /// Loads `path`. A missing file is an empty cache; an unreadable, invalid or newer-schema
    /// file is set aside as `<name>.corrupt` (newer schema: left alone, cache stays empty and is
    /// never saved over it) and the cache starts empty.
    pub fn load(path: impl Into<PathBuf>) -> ProfileCache {
        let path = path.into();
        let mut c = ProfileCache {
            path,
            entries: BTreeMap::new(),
            dirty: false,
        };
        let Ok(text) = std::fs::read_to_string(&c.path) else {
            return c;
        };
        match serde_json::from_str::<CacheFile>(&text) {
            Ok(f) if f.schema == CACHE_SCHEMA => c.entries = f.profiles,
            Ok(_) => c.path = c.path.with_extension("json.newer-schema-ignored"),
            Err(_) => {
                let mut dest = c.path.clone().into_os_string();
                dest.push(".corrupt");
                let _ = std::fs::rename(&c.path, PathBuf::from(dest));
            }
        }
        c
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, exe_path: &str, class: &str) -> Option<&CacheEntry> {
        self.entries.get(&cache_key(exe_path, class))
    }

    /// Records the profile in force after a verdict: `success` bumps `successes`, else
    /// `failures`.
    pub fn record(
        &mut self,
        exe_path: &str,
        class: &str,
        profile: InputProfile,
        park: Option<ParkStrategy>,
        success: bool,
    ) {
        // A learned `ViewOnly` route ("this app ignores remote input") holds for the current lease
        // only: no-effect verdicts on blank areas can reach it, and persisting it would make every
        // later lease of the app view-only. Curated `ViewOnly` routes come from the table, not here.
        if Kind::ALL
            .iter()
            .any(|&k| profile.route(k) == Route::ViewOnly)
        {
            if let Some(e) = self.entries.get_mut(&cache_key(exe_path, class)) {
                e.failures += 1;
                self.dirty = true;
            }
            return;
        }
        let e = self
            .entries
            .entry(cache_key(exe_path, class))
            .or_insert_with(|| CacheEntry {
                input_profile: profile,
                park_strategy: park,
                verified_at: String::new(),
                agent_version: String::new(),
                successes: 0,
                failures: 0,
            });
        e.input_profile = profile;
        if park.is_some() {
            e.park_strategy = park;
        }
        e.verified_at = rfc3339_utc(SystemTime::now());
        e.agent_version = env!("CARGO_PKG_VERSION").to_string();
        if success {
            e.successes += 1;
        } else {
            e.failures += 1;
        }
        self.dirty = true;
    }

    /// "Reset learned profiles".
    pub fn reset(&mut self) {
        self.entries.clear();
        self.dirty = true;
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Atomic write (temp file, fsync, rename) like the journal. No-op when clean.
    pub fn save(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if self
            .path
            .extension()
            .is_some_and(|e| e == "newer-schema-ignored")
        {
            return Ok(());
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self
            .path
            .with_extension(format!("json.tmp{}", std::process::id()));
        let json = serde_json::to_vec_pretty(&CacheFile {
            schema: CACHE_SCHEMA,
            profiles: self.entries.clone(),
        })
        .map_err(io::Error::other)?;
        let res = (|| {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&json)?;
            f.sync_all()?;
            drop(f);
            replace_file(&tmp, &self.path)?;
            if let Some(dir) = self.path.parent() {
                sync_dir(dir)?;
            }
            Ok(())
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        } else {
            self.dirty = false;
        }
        res
    }
}

// ---------------------------------------------------------------------------------------------
// Coordinate math (`02 §4`)
// ---------------------------------------------------------------------------------------------

/// Source-capture pixel -> client pixel, given the client origin inside the capture
/// (`ClientToScreen(0,0) - extended frame origin`).
pub fn source_to_client(sx: u32, sy: u32, client_origin: (i32, i32)) -> (i32, i32) {
    (sx as i32 - client_origin.0, sy as i32 - client_origin.1)
}

/// `(x, y)` inside the capture `cap_w` x `cap_h`? (Out of bounds is rejected, not clamped.)
pub fn in_capture(x: u32, y: u32, cap_w: u32, cap_h: u32) -> bool {
    x < cap_w && y < cap_h
}

/// Clamp a client point into `[0, w) x [0, h)` (a captured drag leaving the window).
pub fn clamp_client(x: i32, y: i32, w: u32, h: u32) -> (i32, i32) {
    (
        x.clamp(0, (w as i32 - 1).max(0)),
        y.clamp(0, (h as i32 - 1).max(0)),
    )
}

pub fn in_client(x: i32, y: i32, w: u32, h: u32) -> bool {
    x >= 0 && y >= 0 && (x as i64) < i64::from(w) && (y as i64) < i64::from(h)
}

/// DPI virtualisation of a point for a target that is not per-monitor aware: coordinates the
/// target sees = physical * `num / den`. Unaware targets use the 96-dpi space
/// (`96 / monitor_dpi`), system-aware ones the system-dpi space (`system_dpi / monitor_dpi`);
/// per-monitor aware targets (awareness `2`) see physical pixels.
pub fn dpi_scale(awareness: u32, system_dpi: u32, monitor_dpi: u32) -> (u32, u32) {
    let mon = monitor_dpi.max(1);
    match awareness {
        0 => (96, mon),
        1 => (system_dpi.max(1), mon),
        _ => (1, 1),
    }
}

/// Round-to-nearest `v * num / den`.
pub fn scale_px(v: i32, (num, den): (u32, u32)) -> i32 {
    if num == den {
        return v;
    }
    let (n, d) = (i64::from(num), i64::from(den.max(1)));
    let p = i64::from(v) * n;
    ((p + if p >= 0 { d / 2 } else { -(d / 2) }) / d) as i32
}

/// `MAKELPARAM(x, y)` for mouse messages (16-bit signed halves).
pub fn lparam_xy(x: i32, y: i32) -> isize {
    (((y as i16 as u16 as u32) << 16) | (x as i16 as u16 as u32)) as i32 as isize
}

// MK_* (wParam of mouse messages).
pub const MK_LBUTTON: usize = 0x0001;
pub const MK_RBUTTON: usize = 0x0002;
pub const MK_SHIFT: usize = 0x0004;
pub const MK_CONTROL: usize = 0x0008;
pub const MK_MBUTTON: usize = 0x0010;
pub const MK_XBUTTON1: usize = 0x0020;
pub const MK_XBUTTON2: usize = 0x0040;

pub fn mk_of_button(b: Button) -> usize {
    match b {
        Button::Left => MK_LBUTTON,
        Button::Right => MK_RBUTTON,
        Button::Middle => MK_MBUTTON,
        Button::X1 => MK_XBUTTON1,
        Button::X2 => MK_XBUTTON2,
    }
}

/// Per-lease pointer state: which buttons are held, which modifiers were last seen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PointerState {
    buttons: usize,
    mods: wb_proto::Mods,
}

impl PointerState {
    pub fn set_button(&mut self, b: Button, down: bool) {
        let m = mk_of_button(b);
        if down {
            self.buttons |= m;
        } else {
            self.buttons &= !m;
        }
    }

    /// Syncs the held buttons from a `PointerMove.buttons` mask (left 1, right 2, middle 4,
    /// X1 8, X2 16).
    pub fn set_buttons_mask(&mut self, mask: u8) {
        let pairs = [
            (1u8, MK_LBUTTON),
            (2, MK_RBUTTON),
            (4, MK_MBUTTON),
            (8, MK_XBUTTON1),
            (16, MK_XBUTTON2),
        ];
        self.buttons = pairs
            .iter()
            .filter(|(m, _)| mask & m != 0)
            .fold(0, |a, (_, mk)| a | mk);
    }

    pub fn set_mods(&mut self, m: wb_proto::Mods) {
        self.mods = m;
    }

    pub fn any_button(&self) -> bool {
        self.buttons != 0
    }

    pub fn clear_buttons(&mut self) {
        self.buttons = 0;
    }

    /// wParam `MK_*` flags (buttons + Shift/Ctrl).
    pub fn mk(&self) -> usize {
        let mut f = self.buttons;
        if self.mods.contains(wb_proto::Mods::SHIFT) {
            f |= MK_SHIFT;
        }
        if self.mods.contains(wb_proto::Mods::CTRL) {
            f |= MK_CONTROL;
        }
        f
    }

    pub fn buttons(&self) -> usize {
        self.buttons
    }
}

// ---------------------------------------------------------------------------------------------
// Double click
// ---------------------------------------------------------------------------------------------

/// Origin-side double-click decision: two downs of the same button within the double-click time
/// and rectangle. After a double click the sequence restarts.
#[derive(Debug, Default)]
pub struct ClickTracker {
    last: Option<(Button, u64, i32, i32)>,
}

impl ClickTracker {
    /// A button went down at `(x, y)` (client px of the leaf) at `t_ms`. `time_ms` =
    /// `GetDoubleClickTime()`, `rect` = `(SM_CXDOUBLECLK, SM_CYDOUBLECLK)`. Returns true when
    /// this down is the second of a double click AND the leaf class has `CS_DBLCLKS`
    /// (`leaf_dblclks`); otherwise the down is a plain down.
    pub fn on_down(
        &mut self,
        (b, t_ms): (Button, u64),
        (x, y): (i32, i32),
        (time_ms, rect): (u64, (i32, i32)),
        leaf_dblclks: bool,
    ) -> bool {
        let is_dbl = self.last.is_some_and(|(lb, lt, lx, ly)| {
            lb == b
                && t_ms.saturating_sub(lt) <= time_ms
                && (x - lx).abs() <= rect.0 / 2
                && (y - ly).abs() <= rect.1 / 2
        });
        if is_dbl && leaf_dblclks {
            self.last = None;
            true
        } else {
            self.last = Some((b, t_ms, x, y));
            false
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Wheel accumulation
// ---------------------------------------------------------------------------------------------

pub const WHEEL_DELTA: i32 = 120;
/// Sub-notch remainder older than this is dropped.
pub const WHEEL_REMAINDER_MS: u64 = 250;

/// Accumulates high-resolution wheel deltas (units of 1/120 notch) into whole
/// `WM_MOUSEWHEEL` units: a message goes out once `|acc| >= 120`, carrying a multiple of 120
/// (split into `i16`-sized chunks); the remainder waits for the next event.
#[derive(Debug, Default)]
pub struct WheelAccum {
    acc: i32,
    last_ms: u64,
}

impl WheelAccum {
    /// Adds `delta`; returns the `i16` deltas to post (usually zero or one entry).
    pub fn push(&mut self, delta: i32, now_ms: u64) -> Vec<i16> {
        if now_ms.saturating_sub(self.last_ms) > WHEEL_REMAINDER_MS {
            self.acc = 0;
        }
        self.last_ms = now_ms;
        // A direction change drops the opposite remainder.
        if self.acc != 0 && delta != 0 && (self.acc < 0) != (delta < 0) {
            self.acc = 0;
        }
        self.acc = self.acc.saturating_add(delta);
        let mut whole = self.acc / WHEEL_DELTA * WHEEL_DELTA;
        self.acc -= whole;
        let mut out = Vec::new();
        const MAX_CHUNK: i32 = (i16::MAX as i32 / WHEEL_DELTA) * WHEEL_DELTA;
        while whole != 0 {
            let c = whole.clamp(-MAX_CHUNK, MAX_CHUNK);
            out.push(c as i16);
            whole -= c;
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------------------------

/// A Windows key: virtual key + whether the extended bit is set in lParam.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyInfo {
    pub vk: u8,
    pub extended: bool,
}

pub const VK_SHIFT: u8 = 0x10;
pub const VK_CONTROL: u8 = 0x11;
pub const VK_MENU: u8 = 0x12;
pub const VK_LSHIFT: u8 = 0xA0;
pub const VK_RSHIFT: u8 = 0xA1;
pub const VK_LCONTROL: u8 = 0xA2;
pub const VK_RCONTROL: u8 = 0xA3;
pub const VK_LMENU: u8 = 0xA4;
pub const VK_RMENU: u8 = 0xA5;
pub const VK_LWIN: u8 = 0x5B;
pub const VK_RWIN: u8 = 0x5C;
pub const VK_F10: u8 = 0x79;

/// HID usage (keyboard page 0x07) -> Windows key. `None` for usages with no Windows key.
pub fn hid_key(usage: u16) -> Option<KeyInfo> {
    let k = |vk: u8| {
        Some(KeyInfo {
            vk,
            extended: false,
        })
    };
    let kx = |vk: u8| Some(KeyInfo { vk, extended: true });
    match usage {
        0x04..=0x1D => k(b'A' + (usage - 0x04) as u8),
        0x1E..=0x26 => k(b'1' + (usage - 0x1E) as u8),
        0x27 => k(b'0'),
        0x28 => k(0x0D),
        0x29 => k(0x1B),
        0x2A => k(0x08),
        0x2B => k(0x09),
        0x2C => k(0x20),
        0x2D => k(0xBD),
        0x2E => k(0xBB),
        0x2F => k(0xDB),
        0x30 => k(0xDD),
        0x31 | 0x32 => k(0xDC),
        0x33 => k(0xBA),
        0x34 => k(0xDE),
        0x35 => k(0xC0),
        0x36 => k(0xBC),
        0x37 => k(0xBE),
        0x38 => k(0xBF),
        0x39 => k(0x14),
        0x3A..=0x45 => k(0x70 + (usage - 0x3A) as u8),
        0x46 => kx(0x2C),
        0x47 => k(0x91),
        0x48 => k(0x13),
        0x49 => kx(0x2D),
        0x4A => kx(0x24),
        0x4B => kx(0x21),
        0x4C => kx(0x2E),
        0x4D => kx(0x23),
        0x4E => kx(0x22),
        0x4F => kx(0x27),
        0x50 => kx(0x25),
        0x51 => kx(0x28),
        0x52 => kx(0x26),
        0x53 => kx(0x90),
        0x54 => kx(0x6F),
        0x55 => k(0x6A),
        0x56 => k(0x6D),
        0x57 => k(0x6B),
        0x58 => kx(0x0D),
        0x59..=0x61 => k(0x61 + (usage - 0x59) as u8),
        0x62 => k(0x60),
        0x63 => k(0x6E),
        0x64 => k(0xE2),
        0x65 => kx(0x5D),
        0x68..=0x73 => k(0x7C + (usage - 0x68) as u8),
        0xE0 => k(VK_LCONTROL),
        0xE1 => k(VK_LSHIFT),
        0xE2 => k(VK_LMENU),
        0xE3 => kx(VK_LWIN),
        0xE4 => kx(VK_RCONTROL),
        0xE5 => k(VK_RSHIFT),
        0xE6 => kx(VK_RMENU),
        0xE7 => kx(VK_RWIN),
        _ => None,
    }
}

/// Inverse of [`hid_key`] for the Windows low-level keyboard hook: `vk` is the hook's
/// `vkCode` (left/right modifier variants), `scan` its `scanCode`, `extended` its
/// `LLKHF_EXTENDED` flag. `None` for keys without a HID usage here.
///
/// The navigation block keys with the extended bit clear are the numeric keypad with NumLock off
/// (the hook reports `VK_HOME` etc. for them): their scan codes pick the keypad usage.
pub fn hid_from_key(vk: u8, scan: u8, extended: bool) -> Option<u16> {
    match vk {
        VK_LCONTROL => return Some(0xE0),
        VK_RCONTROL => return Some(0xE4),
        VK_CONTROL => return Some(if extended { 0xE4 } else { 0xE0 }),
        VK_LSHIFT => return Some(0xE1),
        VK_RSHIFT => return Some(0xE5),
        VK_SHIFT => return Some(if scan == 0x36 { 0xE5 } else { 0xE1 }),
        VK_LMENU => return Some(0xE2),
        VK_RMENU => return Some(0xE6),
        VK_MENU => return Some(if extended { 0xE6 } else { 0xE2 }),
        VK_LWIN => return Some(0xE3),
        VK_RWIN => return Some(0xE7),
        _ => {}
    }
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static INVERSE: OnceLock<HashMap<(u8, bool), u16>> = OnceLock::new();
    let inv = INVERSE.get_or_init(|| {
        let mut m = HashMap::new();
        for usage in 0x04u16..=0xE7 {
            if let Some(k) = hid_key(usage) {
                // First usage wins (0x31 and 0x32 both map to VK_OEM_5).
                m.entry((k.vk, k.extended)).or_insert(usage);
            }
        }
        m
    });
    if !extended {
        // VK_PRIOR..VK_DOWN (0x21..=0x28), VK_INSERT, VK_DELETE, VK_CLEAR.
        if matches!(vk, 0x0C | 0x21..=0x28 | 0x2D | 0x2E) {
            return match scan {
                0x47 => Some(0x5F),
                0x48 => Some(0x60),
                0x49 => Some(0x61),
                0x4B => Some(0x5C),
                0x4C => Some(0x5D),
                0x4D => Some(0x5E),
                0x4F => Some(0x59),
                0x50 => Some(0x5A),
                0x51 => Some(0x5B),
                0x52 => Some(0x62),
                0x53 => Some(0x63),
                _ => None,
            };
        }
    }
    inv.get(&(vk, extended)).copied()
}

/// HID usage (keyboard page 0x07) -> Linux evdev key code (`linux/input-event-codes.h`).
/// `None` for usages without a mapping here.
pub fn hid_to_evdev(usage: u16) -> Option<u16> {
    // a..z in HID order.
    const LETTERS: [u16; 26] = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44,
    ];
    Some(match usage {
        0x04..=0x1D => LETTERS[usize::from(usage - 0x04)],
        0x1E..=0x27 => 2 + (usage - 0x1E),  // 1..9 = 2..10, 0 = 11
        0x28 => 28,                         // Enter
        0x29 => 1,                          // Escape
        0x2A => 14,                         // Backspace
        0x2B => 15,                         // Tab
        0x2C => 57,                         // Space
        0x2D => 12,                         // - _
        0x2E => 13,                         // = +
        0x2F => 26,                         // [
        0x30 => 27,                         // ]
        0x31 | 0x32 => 43,                  // backslash, non-US #
        0x33 => 39,                         // ;
        0x34 => 40,                         // '
        0x35 => 41,                         // `
        0x36 => 51,                         // ,
        0x37 => 52,                         // .
        0x38 => 53,                         // /
        0x39 => 58,                         // Caps Lock
        0x3A..=0x43 => 59 + (usage - 0x3A), // F1..F10
        0x44 => 87,                         // F11
        0x45 => 88,                         // F12
        0x46 => 99,                         // Print Screen (KEY_SYSRQ)
        0x47 => 70,                         // Scroll Lock
        0x48 => 119,                        // Pause
        0x49 => 110,                        // Insert
        0x4A => 102,                        // Home
        0x4B => 104,                        // Page Up
        0x4C => 111,                        // Delete
        0x4D => 107,                        // End
        0x4E => 109,                        // Page Down
        0x4F => 106,                        // Right
        0x50 => 105,                        // Left
        0x51 => 108,                        // Down
        0x52 => 103,                        // Up
        0x53 => 69,                         // Num Lock
        0x54 => 98,                         // KP /
        0x55 => 55,                         // KP *
        0x56 => 74,                         // KP -
        0x57 => 78,                         // KP +
        0x58 => 96,                         // KP Enter
        0x59 => 79,                         // KP 1
        0x5A => 80,
        0x5B => 81,
        0x5C => 75,
        0x5D => 76,
        0x5E => 77,
        0x5F => 71,
        0x60 => 72,
        0x61 => 73,                          // KP 9
        0x62 => 82,                          // KP 0
        0x63 => 83,                          // KP .
        0x64 => 86,                          // non-US backslash (KEY_102ND)
        0x65 => 127,                         // Application / Menu (KEY_COMPOSE)
        0x68..=0x73 => 183 + (usage - 0x68), // F13..F24
        0xE0 => 29,                          // Left Ctrl
        0xE1 => 42,                          // Left Shift
        0xE2 => 56,                          // Left Alt
        0xE3 => 125,                         // Left Meta
        0xE4 => 97,                          // Right Ctrl
        0xE5 => 54,                          // Right Shift
        0xE6 => 100,                         // Right Alt
        0xE7 => 126,                         // Right Meta
        _ => return None,
    })
}

/// Mouse button -> Linux evdev button code (`BTN_LEFT` ...; X1 = `BTN_SIDE`, X2 = `BTN_EXTRA`).
pub fn button_to_evdev(b: wb_proto::Button) -> u16 {
    use wb_proto::Button;
    match b {
        Button::Left => 0x110,
        Button::Right => 0x111,
        Button::Middle => 0x112,
        Button::X1 => 0x113,
        Button::X2 => 0x114,
    }
}

pub fn is_modifier_vk(vk: u8) -> bool {
    matches!(
        vk,
        VK_SHIFT
            | VK_CONTROL
            | VK_MENU
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
    )
}

/// Does this key message use the `WM_SYSKEY*` pair? Alt held, the Alt keys themselves and F10.
pub fn is_sys_key(vk: u8, alt_held: bool) -> bool {
    alt_held || matches!(vk, VK_MENU | VK_LMENU | VK_RMENU | VK_F10)
}

/// lParam of `WM_KEYDOWN`/`WM_KEYUP`/`WM_SYSKEY*` (`WM_KEYDOWN` docs): repeat count 1, scan code,
/// extended bit, context code (Alt down), previous state (repeat, always set for key-up) and
/// transition (key-up).
pub fn key_lparam(
    scan: u32,
    extended: bool,
    pressed: bool,
    repeat: bool,
    alt_context: bool,
) -> isize {
    let mut lp: u32 = 1 | ((scan & 0xFF) << 16) | (u32::from(extended) << 24);
    if alt_context {
        lp |= 1 << 29;
    }
    if !pressed {
        lp |= (1 << 30) | (1 << 31);
    } else if repeat {
        lp |= 1 << 30;
    }
    lp as i32 as isize
}

/// The `VK_*` codes to set in the target thread's keyboard state for `mods` (generic + left
/// variants). Meta is not emulated.
pub fn mod_vks(mods: wb_proto::Mods) -> Vec<usize> {
    let mut v = Vec::new();
    if mods.contains(wb_proto::Mods::CTRL) {
        v.extend([usize::from(VK_CONTROL), usize::from(VK_LCONTROL)]);
    }
    if mods.contains(wb_proto::Mods::SHIFT) {
        v.extend([usize::from(VK_SHIFT), usize::from(VK_LSHIFT)]);
    }
    if mods.contains(wb_proto::Mods::ALT) {
        v.extend([usize::from(VK_MENU), usize::from(VK_LMENU)]);
    }
    v
}

/// UTF-16 units of `text` for `WM_CHAR` posting: control characters (including `\r`, `\n`,
/// `\t`, DEL) are dropped, surrogate pairs stay in order.
pub fn text_units(text: &str) -> Vec<u16> {
    let mut out = Vec::new();
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        if ch.is_control() {
            continue;
        }
        out.extend_from_slice(ch.encode_utf16(&mut buf));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Rate limit (`05` threat model: <= 2000 events/s per lease)
// ---------------------------------------------------------------------------------------------

pub const MAX_EVENTS_PER_SEC: u32 = 2000;

/// Token bucket: capacity = rate (one second of burst), refilled continuously.
#[derive(Debug)]
pub struct RateLimiter {
    rate: f64,
    tokens: f64,
    last_ms: u64,
}

impl RateLimiter {
    pub fn new(per_sec: u32) -> Self {
        RateLimiter {
            rate: f64::from(per_sec),
            tokens: f64::from(per_sec),
            last_ms: 0,
        }
    }

    /// Takes `n` tokens at `now_ms`; false when the bucket is empty.
    pub fn allow(&mut self, now_ms: u64, n: u32) -> bool {
        let dt = now_ms.saturating_sub(self.last_ms) as f64 / 1000.0;
        self.last_ms = self.last_ms.max(now_ms);
        self.tokens = (self.tokens + dt * self.rate).min(self.rate);
        let n = f64::from(n);
        if self.tokens >= n {
            self.tokens -= n;
            true
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use wb_proto::Mods;

    fn facts(class: &str, kids: &[&str]) -> Facts {
        Facts {
            class: class.into(),
            visible_child_classes: kids.iter().map(|s| (*s).to_string()).collect(),
            ..Facts::default()
        }
    }

    #[test]
    fn classify_class_column_first() {
        // Chromium has WS_EX_NOREDIRECTIONBITMAP but is SingleCanvas.
        let mut f = facts("Chrome_WidgetWin_1", &["Chrome_RenderWidgetHostHWND"]);
        f.no_redirection_bitmap = true;
        let d = decide(&f, &[]);
        assert_eq!(d.profile, Profile::SingleCanvas);
        assert_eq!(d.input.mouse, Route::TopLevel);
        assert_eq!(d.input.key, Route::Focus);
        assert_eq!(d.input.modifier, ModifierMode::Attach);
    }

    #[test]
    fn classify_xaml_then_nested_then_single() {
        let mut f = facts("Windows.UI.Core.CoreWindow", &[]);
        f.no_redirection_bitmap = true;
        assert_eq!(decide(&f, &[]).profile, Profile::XamlHosted);
        let mut f = facts("Foo", &["Windows.UI.Input.InputSite.WindowClass"]);
        f.has_input_site = true;
        assert_eq!(decide(&f, &[]).profile, Profile::XamlHosted);
        assert_eq!(
            decide(&facts("HwndWrapper[App;;1]", &[]), &[]).profile,
            Profile::XamlHosted
        );
        let d = decide(
            &facts("WbTestPattern", &["Button", "Edit", "SysListView32"]),
            &[],
        );
        assert_eq!(
            (d.profile, d.input.mouse),
            (Profile::NestedWin32, Route::Descent)
        );
        assert_eq!(
            decide(&facts("WbTestPattern", &[]), &[]).profile,
            Profile::SingleCanvas
        );
        assert_eq!(
            decide(&facts("WbTestPattern", &["Foo"]), &[]).profile,
            Profile::SingleCanvas
        );
        assert_eq!(
            decide(&facts("X", &["A", "B"]), &[]).profile,
            Profile::NestedWin32
        );
    }

    #[test]
    fn explorer_is_nested_despite_xaml_bar() {
        let mut f = facts(
            "CabinetWClass",
            &["DirectUIHWND", "Windows.UI.Input.InputSite.WindowClass"],
        );
        f.has_input_site = true;
        f.no_redirection_bitmap = true;
        assert_eq!(decide(&f, &[]).profile, Profile::NestedWin32);
        f.exe_name = "Explorer.exe".into();
        f.class = "Weird".into();
        assert_eq!(decide(&f, &[]).profile, Profile::NestedWin32);
    }

    #[test]
    fn terminal_pointer_is_view_only_but_keys_work() {
        let mut f = facts("CASCADIA_HOSTING_WINDOW_CLASS", &[]);
        f.exe_name = "WindowsTerminal.exe".into();
        let d = decide(&f, &[]);
        assert_eq!(d.profile, Profile::XamlHosted);
        assert_eq!(d.input.mouse, Route::ViewOnly);
        assert_eq!(d.input.wheel, Route::InputSite);
        assert_eq!(d.input.key, Route::InputSite);
        assert!(d.view_only.is_none());
    }

    #[test]
    fn view_only_reasons_win() {
        let mut f = facts("Chrome_WidgetWin_1", &[]);
        f.elevated = true;
        let d = decide(&f, &[]);
        assert_eq!(d.profile, Profile::ViewOnly);
        assert_eq!(d.view_only, Some(ViewOnlyReason::Elevated));
        assert!(d.input.is_view_only());
        f.protected = true;
        assert_eq!(decide(&f, &[]).view_only, Some(ViewOnlyReason::Protected));
        let mut f = facts("X", &[]);
        f.exe_name = "BEService.exe".into();
        assert_eq!(decide(&f, &[]).view_only, Some(ViewOnlyReason::Blocklisted));
        f.exe_name = "keepass.exe".into();
        assert_eq!(decide(&f, &[]).view_only, None);
        assert_eq!(
            decide(&f, &["KeePass.exe".to_string()]).view_only,
            Some(ViewOnlyReason::Blocklisted)
        );
    }

    #[test]
    fn ladder_orders_families() {
        assert_eq!(
            ladder(Kind::Mouse, Route::Descent, false),
            vec![
                Route::Descent,
                Route::TopLevel,
                Route::RenderChild,
                Route::InputSite,
                Route::ViewOnly
            ]
        );
        assert_eq!(
            ladder(Kind::Mouse, Route::TopLevel, true),
            vec![
                Route::TopLevel,
                Route::Descent,
                Route::RenderChild,
                Route::InputSite,
                Route::MicroWarp,
                Route::ViewOnly
            ]
        );
        assert_eq!(
            ladder(Kind::Key, Route::Focus, true),
            vec![
                Route::Focus,
                Route::TopLevel,
                Route::InputSite,
                Route::ViewOnly
            ]
        );
        assert_eq!(
            ladder(Kind::Mouse, Route::ViewOnly, false),
            vec![Route::ViewOnly]
        );
        // InputSite default: the window family follows, then view-only.
        assert_eq!(
            ladder(Kind::Wheel, Route::InputSite, false)[1],
            Route::Descent
        );
    }

    #[test]
    fn next_route_walks_and_stops() {
        let mut r = Route::Descent;
        let mut seen = vec![r];
        for _ in 0..8 {
            r = next_route(Kind::Mouse, Route::Descent, r, false);
            seen.push(r);
        }
        assert_eq!(
            seen[1..5],
            [
                Route::TopLevel,
                Route::RenderChild,
                Route::InputSite,
                Route::ViewOnly
            ]
        );
        assert_eq!(*seen.last().unwrap(), Route::ViewOnly);
        // A route not on the ladder restarts at the default.
        assert_eq!(
            next_route(Kind::Key, Route::Focus, Route::Descent, false),
            Route::Focus
        );
        assert_eq!(Route::MicroWarp.wire_profile(), Profile::MicroWarp);
    }

    #[test]
    fn escalation_needs_interactive_leaf_or_prior_accept() {
        // Blank canvas: 20 clicks never escalate.
        let mut e = Escalator::new(false);
        for i in 0..20 {
            let v = e.on_click(i * 300, (i * 40) as i32, 10, false, false, false);
            assert_eq!(v, Verdict::NoEffect);
        }
        // Interactive leaf: third click at a third distinct point escalates.
        let mut e = Escalator::new(false);
        assert_eq!(e.on_click(0, 10, 10, true, false, false), Verdict::NoEffect);
        assert_eq!(
            e.on_click(1000, 100, 10, true, false, false),
            Verdict::NoEffect
        );
        assert_eq!(
            e.on_click(2000, 200, 50, true, false, false),
            Verdict::Escalate
        );
        // Streak restarts after escalation.
        assert_eq!(
            e.on_click(2500, 10, 10, true, false, false),
            Verdict::NoEffect
        );
    }

    #[test]
    fn escalation_distinct_points_and_window() {
        let mut e = Escalator::new(true);
        // Same point three times: not distinct.
        for t in [0, 500, 1000] {
            assert_eq!(
                e.on_click(t, 50, 50, false, false, false),
                Verdict::NoEffect
            );
        }
        // A distinct point makes only 2 distinct; the third distinct escalates.
        assert_eq!(
            e.on_click(1500, 150, 50, false, false, false),
            Verdict::NoEffect
        );
        assert_eq!(
            e.on_click(2000, 250, 50, false, false, false),
            Verdict::Escalate
        );
        // Clicks older than 10 s are forgotten.
        let mut e = Escalator::new(true);
        e.on_click(0, 10, 10, false, false, false);
        e.on_click(1000, 100, 10, false, false, false);
        assert_eq!(
            e.on_click(11_500, 200, 10, false, false, false),
            Verdict::NoEffect
        );
    }

    #[test]
    fn effect_resets_and_marks_accepted_animation_is_no_evidence() {
        let mut e = Escalator::new(false);
        e.on_click(0, 10, 10, true, false, false);
        e.on_click(1, 100, 10, true, false, false);
        assert_eq!(e.on_click(2, 10, 10, true, false, true), Verdict::Delivered);
        assert!(e.accepted);
        assert_eq!(
            e.on_click(3, 200, 10, true, false, false),
            Verdict::NoEffect
        );
        // Animating: never counts.
        let mut e = Escalator::new(true);
        for i in 0..10 {
            assert_eq!(
                e.on_click(i, (i * 50) as i32, 0, true, true, false),
                Verdict::Delivered
            );
        }
    }

    #[test]
    fn router_state_escalates_along_ladder() {
        let mut s = RouterState::new(InputProfile::nested(), false);
        assert_eq!(s.escalate(Kind::Mouse), Route::TopLevel);
        assert_eq!(s.escalate(Kind::Mouse), Route::RenderChild);
        assert_eq!(s.escalate(Kind::Mouse), Route::InputSite);
        assert_eq!(s.escalate(Kind::Mouse), Route::ViewOnly);
        assert_eq!(s.escalate(Kind::Mouse), Route::ViewOnly);
        assert_eq!(s.profile.key, Route::Focus);
        assert_eq!(s.escalations, 5);
    }

    #[test]
    fn cache_round_trip_and_atomic_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("app_profiles.json");
        let mut c = ProfileCache::load(&p);
        assert!(c.is_empty());
        c.record(
            r"C:\Tools\App.exe",
            "Cls",
            InputProfile::nested(),
            Some(ParkStrategy::AlphaGhost),
            true,
        );
        c.record(
            r"c:\tools\app.EXE",
            "Cls",
            InputProfile::single_canvas(),
            None,
            false,
        );
        assert_eq!(c.len(), 1);
        c.save().unwrap();
        assert!(!c.is_dirty());
        let text = std::fs::read_to_string(&p).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["schema"], 1);
        let c2 = ProfileCache::load(&p);
        let e = c2.get(r"C:\TOOLS\app.exe", "Cls").unwrap();
        assert_eq!((e.successes, e.failures), (1, 1));
        assert_eq!(e.input_profile, InputProfile::single_canvas());
        assert_eq!(e.park_strategy, Some(ParkStrategy::AlphaGhost));
        assert!(e.verified_at.ends_with('Z'));
        assert!(c2.get(r"C:\TOOLS\app.exe", "Other").is_none());
        // No temp files left behind.
        let n = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(n, 1);
    }

    #[test]
    fn cache_never_persists_a_learned_view_only_route() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = ProfileCache::load(dir.path().join("app_profiles.json"));
        let mut gave_up = InputProfile::nested();
        gave_up.mouse = Route::ViewOnly;
        // New app: nothing is cached.
        c.record("a.exe", "C", gave_up, None, false);
        assert!(c.get("a.exe", "C").is_none());
        // Known app: the earlier working profile stays, the failure is counted.
        c.record("a.exe", "C", InputProfile::nested(), None, true);
        c.record("a.exe", "C", gave_up, None, false);
        let e = c.get("a.exe", "C").unwrap();
        assert_eq!(e.input_profile, InputProfile::nested());
        assert_eq!((e.successes, e.failures), (1, 1));
    }

    #[test]
    fn cache_corrupt_and_newer_schema_are_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("app_profiles.json");
        std::fs::write(&p, "{ nope").unwrap();
        let c = ProfileCache::load(&p);
        assert!(c.is_empty());
        assert!(!p.exists());
        assert!(dir.path().join("app_profiles.json.corrupt").exists());
        std::fs::write(&p, r#"{"schema":99,"profiles":{}}"#).unwrap();
        let mut c = ProfileCache::load(&p);
        c.record("a.exe", "C", InputProfile::nested(), None, true);
        c.save().unwrap();
        // The newer file is untouched.
        assert!(std::fs::read_to_string(&p).unwrap().contains("99"));
    }

    #[test]
    fn coordinate_math() {
        assert_eq!(source_to_client(101, 131, (1, 31)), (100, 100));
        assert_eq!(source_to_client(0, 0, (1, 31)), (-1, -31));
        assert!(in_capture(0, 0, 10, 10) && in_capture(9, 9, 10, 10));
        assert!(!in_capture(10, 0, 10, 10) && !in_capture(0, 10, 10, 10));
        assert_eq!(clamp_client(-5, 900, 100, 50), (0, 49));
        assert!(in_client(0, 0, 100, 50) && in_client(99, 49, 100, 50));
        assert!(!in_client(100, 0, 100, 50) && !in_client(-1, 0, 100, 50));
        assert_eq!(dpi_scale(2, 96, 144), (1, 1));
        assert_eq!(dpi_scale(0, 96, 144), (96, 144));
        assert_eq!(dpi_scale(1, 120, 144), (120, 144));
        assert_eq!(scale_px(300, dpi_scale(0, 96, 144)), 200);
        assert_eq!(scale_px(301, (96, 144)), 201);
        assert_eq!(scale_px(-300, (96, 144)), -200);
        assert_eq!(scale_px(77, (1, 1)), 77);
        assert_eq!(lparam_xy(10, 20), (20 << 16) | 10);
        assert_eq!(lparam_xy(-1, -1) as u32, 0xFFFF_FFFF);
    }

    #[test]
    fn pointer_state_mk() {
        let mut p = PointerState::default();
        assert_eq!(p.mk(), 0);
        p.set_button(Button::Left, true);
        assert_eq!(p.mk(), MK_LBUTTON);
        p.set_mods(Mods::CTRL | Mods::SHIFT);
        assert_eq!(p.mk(), MK_LBUTTON | MK_CONTROL | MK_SHIFT);
        p.set_button(Button::Right, true);
        p.set_button(Button::Left, false);
        assert_eq!(p.buttons(), MK_RBUTTON);
        assert!(p.any_button());
        p.clear_buttons();
        assert!(!p.any_button());
        p.set_buttons_mask(1 | 4 | 16);
        assert_eq!(p.buttons(), MK_LBUTTON | MK_MBUTTON | MK_XBUTTON2);
        p.set_buttons_mask(0);
        assert!(!p.any_button());
    }

    #[test]
    fn dblclk_decision() {
        let mut t = ClickTracker::default();
        let (time, rect) = (500, (4, 4));
        assert!(!t.on_down((Button::Left, 0), (100, 100), (time, rect), true));
        assert!(t.on_down((Button::Left, 300), (101, 99), (time, rect), true));
        // After a double click the sequence restarts (no triple-click dblclk).
        assert!(!t.on_down((Button::Left, 400), (100, 100), (time, rect), true));
        // Too slow, too far, other button.
        assert!(!t.on_down((Button::Left, 1000), (100, 100), (time, rect), true));
        assert!(!t.on_down((Button::Left, 1100), (110, 100), (time, rect), true));
        assert!(!t.on_down((Button::Right, 1200), (110, 100), (time, rect), true));
        // Leaf without CS_DBLCLKS: never a dblclk (plain down/up/down/up).
        let mut t = ClickTracker::default();
        assert!(!t.on_down((Button::Left, 0), (5, 5), (time, rect), false));
        assert!(!t.on_down((Button::Left, 100), (5, 5), (time, rect), false));
    }

    #[test]
    fn wheel_accumulates_to_whole_notches() {
        let mut w = WheelAccum::default();
        assert_eq!(w.push(120, 1000), vec![120]);
        assert_eq!(w.push(-120, 1010), vec![-120]);
        assert_eq!(w.push(40, 1020), Vec::<i16>::new());
        assert_eq!(w.push(40, 1030), Vec::<i16>::new());
        assert_eq!(w.push(40, 1040), vec![120]);
        assert_eq!(w.push(300, 1050), vec![240]);
        // Remainder 60 expires; reverse direction drops it.
        assert_eq!(w.push(-100, 1060), Vec::<i16>::new());
        assert_eq!(w.push(-20, 1070), vec![-120]);
        // Stale remainder dropped.
        assert_eq!(w.push(100, 2000), Vec::<i16>::new());
        assert_eq!(w.push(100, 3000), Vec::<i16>::new());
        // Huge delta is chunked into i16-sized messages.
        let chunks = WheelAccum::default().push(100_000, 1);
        assert!(chunks.len() > 1);
        assert_eq!(chunks.iter().map(|&c| i32::from(c)).sum::<i32>(), 99_960);
    }

    #[test]
    fn hid_table() {
        assert_eq!(
            hid_key(0x04),
            Some(KeyInfo {
                vk: b'A',
                extended: false
            })
        );
        assert_eq!(
            hid_key(0x1D),
            Some(KeyInfo {
                vk: b'Z',
                extended: false
            })
        );
        assert_eq!(hid_key(0x1E).unwrap().vk, b'1');
        assert_eq!(hid_key(0x26).unwrap().vk, b'9');
        assert_eq!(hid_key(0x27).unwrap().vk, b'0');
        assert_eq!(hid_key(0x28).unwrap().vk, 0x0D);
        assert_eq!(hid_key(0x2A).unwrap().vk, 0x08);
        assert_eq!(hid_key(0x3A).unwrap().vk, 0x70);
        assert_eq!(hid_key(0x45).unwrap().vk, 0x7B);
        assert_eq!(
            hid_key(0x50),
            Some(KeyInfo {
                vk: 0x25,
                extended: true
            })
        );
        assert_eq!(
            hid_key(0x58),
            Some(KeyInfo {
                vk: 0x0D,
                extended: true
            })
        );
        assert_eq!(hid_key(0x59).unwrap().vk, 0x61);
        assert_eq!(hid_key(0x62).unwrap().vk, 0x60);
        assert_eq!(hid_key(0x68).unwrap().vk, 0x7C);
        assert_eq!(hid_key(0xE0).unwrap().vk, VK_LCONTROL);
        assert!(hid_key(0xE4).unwrap().extended);
        assert_eq!(hid_key(0x00), None);
        assert_eq!(hid_key(0x1234), None);
        // Every mapped usage maps to a distinct (vk, extended), except the two backslash keys.
        let mut seen = std::collections::HashMap::new();
        for u in 0..=0xFFu16 {
            if let Some(k) = hid_key(u)
                && let Some(prev) = seen.insert((k.vk, k.extended), u)
            {
                assert!(matches!((prev, u), (0x31, 0x32)), "{prev:#x} and {u:#x}");
            }
        }
    }

    #[test]
    fn hid_from_key_inverts_hid_key() {
        // Every usage that has a Windows key maps back to itself (the second backslash usage maps
        // to the first).
        for u in 0x04u16..=0xE7 {
            if let Some(k) = hid_key(u) {
                let back = hid_from_key(k.vk, 0, k.extended);
                // Numpad keys with a navigation VK are decided by the scan code, which this loop
                // does not supply: they are covered by `hid_from_key_numpad_without_numlock`.
                if back.is_none() {
                    assert!(
                        matches!(k.vk, 0x21..=0x28 | 0x2D | 0x2E) && !k.extended,
                        "{u:#x}"
                    );
                    continue;
                }
                let want = if u == 0x32 { 0x31 } else { u };
                assert_eq!(back, Some(want), "usage {u:#x}");
            }
        }
        assert_eq!(hid_from_key(b'A', 0x1E, false), Some(0x04));
        assert_eq!(hid_from_key(0x25, 0x4B, true), Some(0x50)); // Left arrow
        assert_eq!(hid_from_key(0x0D, 0x1C, true), Some(0x58)); // numpad Enter
        assert_eq!(hid_from_key(0x0D, 0x1C, false), Some(0x28)); // Enter
        assert_eq!(hid_from_key(VK_RCONTROL, 0x1D, true), Some(0xE4));
        assert_eq!(hid_from_key(VK_RSHIFT, 0x36, false), Some(0xE5));
        assert_eq!(hid_from_key(VK_LWIN, 0x5B, true), Some(0xE3));
        assert_eq!(hid_from_key(0x70, 0x3B, false), Some(0x3A)); // F1
        assert_eq!(hid_from_key(0xFF, 0, false), None);
    }

    #[test]
    fn hid_from_key_numpad_without_numlock() {
        // NumLock off: the hook reports navigation VKs without the extended bit.
        assert_eq!(hid_from_key(0x24, 0x47, false), Some(0x5F)); // KP7 (Home)
        assert_eq!(hid_from_key(0x26, 0x48, false), Some(0x60)); // KP8 (Up)
        assert_eq!(hid_from_key(0x0C, 0x4C, false), Some(0x5D)); // KP5 (Clear)
        assert_eq!(hid_from_key(0x2D, 0x52, false), Some(0x62)); // KP0 (Insert)
        assert_eq!(hid_from_key(0x2E, 0x53, false), Some(0x63)); // KP. (Delete)
        // The dedicated navigation keys are extended and keep their own usages.
        assert_eq!(hid_from_key(0x24, 0x47, true), Some(0x4A));
        assert_eq!(hid_from_key(0x2E, 0x53, true), Some(0x4C));
    }

    #[test]
    fn hid_to_evdev_sample() {
        assert_eq!(hid_to_evdev(0x04), Some(30)); // A
        assert_eq!(hid_to_evdev(0x1D), Some(44)); // Z
        assert_eq!(hid_to_evdev(0x10), Some(50)); // M
        assert_eq!(hid_to_evdev(0x1E), Some(2)); // 1
        assert_eq!(hid_to_evdev(0x26), Some(10)); // 9
        assert_eq!(hid_to_evdev(0x27), Some(11)); // 0
        assert_eq!(hid_to_evdev(0x28), Some(28)); // Enter
        assert_eq!(hid_to_evdev(0x29), Some(1)); // Esc
        assert_eq!(hid_to_evdev(0x2C), Some(57)); // Space
        assert_eq!(hid_to_evdev(0x35), Some(41)); // grave
        // Function keys, including the F11/F12 gap and F13+.
        assert_eq!(hid_to_evdev(0x3A), Some(59)); // F1
        assert_eq!(hid_to_evdev(0x43), Some(68)); // F10
        assert_eq!(hid_to_evdev(0x44), Some(87)); // F11
        assert_eq!(hid_to_evdev(0x45), Some(88)); // F12
        assert_eq!(hid_to_evdev(0x68), Some(183)); // F13
        assert_eq!(hid_to_evdev(0x73), Some(194)); // F24
        // Navigation and arrows.
        assert_eq!(hid_to_evdev(0x4A), Some(102)); // Home
        assert_eq!(hid_to_evdev(0x4D), Some(107)); // End
        assert_eq!(hid_to_evdev(0x4C), Some(111)); // Delete
        assert_eq!(hid_to_evdev(0x4F), Some(106)); // Right
        assert_eq!(hid_to_evdev(0x50), Some(105)); // Left
        assert_eq!(hid_to_evdev(0x51), Some(108)); // Down
        assert_eq!(hid_to_evdev(0x52), Some(103)); // Up
        // Keypad.
        assert_eq!(hid_to_evdev(0x53), Some(69)); // NumLock
        assert_eq!(hid_to_evdev(0x54), Some(98)); // KP /
        assert_eq!(hid_to_evdev(0x58), Some(96)); // KP Enter
        assert_eq!(hid_to_evdev(0x59), Some(79)); // KP1
        assert_eq!(hid_to_evdev(0x5F), Some(71)); // KP7
        assert_eq!(hid_to_evdev(0x62), Some(82)); // KP0
        assert_eq!(hid_to_evdev(0x63), Some(83)); // KP .
        // Modifiers.
        assert_eq!(hid_to_evdev(0xE0), Some(29)); // LCtrl
        assert_eq!(hid_to_evdev(0xE1), Some(42)); // LShift
        assert_eq!(hid_to_evdev(0xE2), Some(56)); // LAlt
        assert_eq!(hid_to_evdev(0xE3), Some(125)); // LMeta
        assert_eq!(hid_to_evdev(0xE4), Some(97)); // RCtrl
        assert_eq!(hid_to_evdev(0xE5), Some(54)); // RShift
        assert_eq!(hid_to_evdev(0xE6), Some(100)); // RAlt
        assert_eq!(hid_to_evdev(0xE7), Some(126)); // RMeta
        assert_eq!(hid_to_evdev(0x00), None);
        assert_eq!(hid_to_evdev(0x1234), None);
    }

    #[test]
    fn hid_to_evdev_is_injective_on_distinct_keys() {
        let mut seen = std::collections::HashMap::new();
        for u in 0..=0xFFu16 {
            if let Some(c) = hid_to_evdev(u)
                && let Some(prev) = seen.insert(c, u)
            {
                // The two backslash usages share KEY_BACKSLASH.
                assert!(matches!((prev, u), (0x31, 0x32)), "{prev:#x} and {u:#x}");
            }
        }
        // Every key the Windows side can forward (those in `hid_key`) has an evdev code.
        for u in 0x04u16..=0xE7 {
            if hid_key(u).is_some() {
                assert!(hid_to_evdev(u).is_some(), "usage {u:#x} has no evdev code");
            }
        }
    }

    #[test]
    fn button_codes() {
        use wb_proto::Button;
        assert_eq!(button_to_evdev(Button::Left), 0x110);
        assert_eq!(button_to_evdev(Button::Right), 0x111);
        assert_eq!(button_to_evdev(Button::Middle), 0x112);
        assert_eq!(button_to_evdev(Button::X1), 0x113);
        assert_eq!(button_to_evdev(Button::X2), 0x114);
    }

    #[test]
    fn key_lparam_bits() {
        // 'A' down: scan 0x1E.
        assert_eq!(
            key_lparam(0x1E, false, true, false, false) as u32,
            0x001E_0001
        );
        // repeat sets bit 30.
        assert_eq!(
            key_lparam(0x1E, false, true, true, false) as u32,
            0x401E_0001
        );
        // up: previous state and transition.
        assert_eq!(
            key_lparam(0x1E, false, false, false, false) as u32,
            0xC01E_0001
        );
        // Extended arrow, Alt context.
        assert_eq!(
            key_lparam(0x4B, true, true, false, true) as u32,
            0x214B_0001
        );
        // Alt+F style SYSKEYUP.
        assert_eq!(
            key_lparam(0x21, false, false, false, true) as u32,
            0xE021_0001
        );
    }

    #[test]
    fn sys_keys_and_mods() {
        assert!(is_sys_key(b'F', true));
        assert!(!is_sys_key(b'F', false));
        assert!(is_sys_key(VK_MENU, false));
        assert!(is_sys_key(VK_F10, false));
        assert!(is_modifier_vk(VK_RCONTROL) && !is_modifier_vk(b'A'));
        assert_eq!(mod_vks(Mods::empty()), Vec::<usize>::new());
        assert_eq!(mod_vks(Mods::CTRL), vec![0x11, 0xA2]);
        assert_eq!(mod_vks(Mods::CTRL | Mods::ALT | Mods::SHIFT).len(), 6);
        assert!(mod_vks(Mods::META).is_empty());
    }

    #[test]
    fn text_units_keep_order_and_drop_controls() {
        let t = "Héllo ✓ 漢字 😀";
        let u = text_units(t);
        assert_eq!(u, t.encode_utf16().collect::<Vec<u16>>());
        assert_eq!(
            u.len(),
            t.chars().count() + 1,
            "the emoji is a surrogate pair"
        );
        assert_eq!(text_units("a\r\nb\t\u{7f}c"), vec![97, 98, 99]);
        assert_eq!(String::from_utf16(&text_units("😀")).unwrap(), "😀");
    }

    #[test]
    fn rate_limiter_caps_at_2000_per_second() {
        let mut r = RateLimiter::new(MAX_EVENTS_PER_SEC);
        let mut ok = 0;
        // 10 000 events inside one second.
        for i in 0..10_000u64 {
            if r.allow(i / 10, 1) {
                ok += 1;
            }
        }
        // One second of burst plus one second of refill.
        assert!((2000..=4100).contains(&ok), "{ok}");
        // After a pause the bucket refills.
        assert!(r.allow(5_000, 1));
        // 100 events/s sustained never trips.
        let mut r = RateLimiter::new(MAX_EVENTS_PER_SEC);
        assert!((0..1000u64).all(|i| r.allow(i * 10, 1)));
    }

    #[test]
    fn kinds_of_events() {
        assert_eq!(Kind::of(&InputEvent::PointerLeave), Kind::Mouse);
        assert_eq!(
            Kind::of(&InputEvent::Wheel {
                x: 0,
                y: 0,
                dx_v120: 0,
                dy_v120: 120
            }),
            Kind::Wheel
        );
        assert_eq!(
            Kind::of(&InputEvent::Text {
                utf8: String::new()
            }),
            Kind::Text
        );
        assert_eq!(
            Kind::of(&InputEvent::Key {
                hid_usage: 4,
                pressed: true,
                mods: Mods::empty(),
                repeat: false
            }),
            Kind::Key
        );
    }

    #[test]
    fn curated_and_interactive() {
        assert!(curated("chrome.exe", "Chrome_WidgetWin_1").is_some());
        assert!(curated("notepad.exe", "Notepad").is_none());
        assert!(is_interactive_class("Edit") && is_interactive_class("RICHEDIT50W"));
        assert!(!is_interactive_class("WbTestPattern") && !is_interactive_class("Static"));
        assert!(is_classic_control("SCROLLBAR"));
    }

    #[test]
    fn modifier_vk_normalization_handles_generic_and_non_extended() {
        assert_eq!(hid_from_key(VK_CONTROL, 0x1D, false), Some(0xE0));
        assert_eq!(hid_from_key(VK_CONTROL, 0x1D, true), Some(0xE4));
        assert_eq!(hid_from_key(VK_SHIFT, 0x2A, false), Some(0xE1));
        assert_eq!(hid_from_key(VK_SHIFT, 0x36, false), Some(0xE5));
        assert_eq!(hid_from_key(VK_MENU, 0x38, false), Some(0xE2));
        assert_eq!(hid_from_key(VK_MENU, 0x38, true), Some(0xE6));
        assert_eq!(hid_from_key(VK_RCONTROL, 0x1D, false), Some(0xE4));
        assert_eq!(hid_from_key(VK_RMENU, 0x38, false), Some(0xE6));
        assert_eq!(hid_from_key(VK_LWIN, 0x5B, false), Some(0xE3));
        assert_eq!(hid_from_key(VK_RWIN, 0x5C, false), Some(0xE7));
    }
}
