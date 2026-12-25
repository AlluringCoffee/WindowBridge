//! Viewer-side input capture: PiP pixels / winit-like events -> wire [`InputEvent`]s (M5,
//! `02 §2`/`§4`, `01 §7`). Pure (no window, no clock of its own: callers pass `now`), so every rule
//! is unit-testable and the debug `input` command drives exactly the same code as real winit events.
//!
//! Conventions on the wire (documented for the origin side):
//! * `PointerMove.buttons` bitmask: [`BTN_LEFT`] 1, [`BTN_RIGHT`] 2, [`BTN_MIDDLE`] 4, [`BTN_X1`] 8,
//!   [`BTN_X2`] 16 — only buttons whose press was forwarded.
//! * `Wheel`: `dy_v120 > 0` scrolls up / away from the user (`WM_MOUSEWHEEL` sign), `dx_v120 > 0`
//!   scrolls right (`WM_MOUSEHWHEEL` sign); 120 = one notch. `LineDelta` is multiplied by 120;
//!   `PixelDelta` counts [`PIXELS_PER_NOTCH`] pixels per notch; fractions carry over.
//! * Coordinates are source-capture pixels (`sx = floor((px - lx) * cap_w / lw)`, clamped).

use std::collections::HashSet;
use std::time::{Duration, Instant};

use wb_proto::msg::{Button, InputEvent, Mods};
use winit::keyboard::KeyCode;

use crate::layout::letterbox;

pub const BTN_LEFT: u8 = 1;
pub const BTN_RIGHT: u8 = 2;
pub const BTN_MIDDLE: u8 = 4;
pub const BTN_X1: u8 = 8;
pub const BTN_X2: u8 = 16;

/// `PixelDelta` scrolling (touchpads): this many pixels make one wheel notch (120 units).
pub const PIXELS_PER_NOTCH: f64 = 40.0;
/// Pointer moves are forwarded at most this often (60 Hz).
pub const MOVE_MIN_INTERVAL: Duration = Duration::from_micros(16_667);
/// Two presses of one button within this time and [`CLICK_SLOP_PX`] count as a multi-click.
pub const CLICK_WINDOW: Duration = Duration::from_millis(500);
pub const CLICK_SLOP_PX: f64 = 4.0;

fn button_bit(b: Button) -> u8 {
    match b {
        Button::Left => BTN_LEFT,
        Button::Right => BTN_RIGHT,
        Button::Middle => BTN_MIDDLE,
        Button::X1 => BTN_X1,
        Button::X2 => BTN_X2,
    }
}

fn button_idx(b: Button) -> usize {
    match b {
        Button::Left => 0,
        Button::Right => 1,
        Button::Middle => 2,
        Button::X1 => 3,
        Button::X2 => 4,
    }
}

/// A rectangle in PiP window pixels (`x0 <= x < x1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PxRect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl PxRect {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
}

/// Title bar height in logical pixels (multiplied by the output scale factor).
pub const BAR_LOGICAL_PX: f64 = 28.0;
/// Resize zone widths in logical pixels: edges, and corner squares (corners win).
pub const EDGE_LOGICAL_PX: f64 = 6.0;
pub const CORNER_LOGICAL_PX: f64 = 16.0;
/// Estimated width of one label character of the Return button (logical px) and its padding.
const BTN_CHAR_PX: f64 = 7.6;
const BTN_PAD_PX: f64 = 30.0;
const BTN_MIN_PX: f64 = 96.0;
/// Vertical gap between the bar and the Return button (logical px).
const BTN_GAP_PX: f64 = 3.0;

/// Title bar height in physical pixels for an output scale factor.
pub fn bar_height_px(scale: f64) -> u32 {
    (BAR_LOGICAL_PX * scale).round().max(1.0) as u32
}

/// Which edge or corner of the PiP window a resize drag grabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeZone {
    North,
    South,
    East,
    West,
    NorthEast,
    NorthWest,
    SouthEast,
    SouthWest,
}

/// What a PiP pixel is (window pixels, title bar included).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    /// A 6 px edge / 16 px corner resize zone around the whole PiP. Wins over everything else.
    Resize(ResizeZone),
    /// The `Return to <origin>` button in the title bar.
    ReturnButton,
    /// The rest of the title bar: dragging it moves the PiP.
    Bar,
    /// The source title-bar band above the client rect (or, for a view-only lease, the whole
    /// picture): dragging it moves the PiP.
    DragHandle,
    /// Inside the source window's client area, at this source pixel.
    Client { sx: u32, sy: u32 },
    /// Letterbox bars and non-client borders: nothing happens.
    Outside,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelUnit {
    Line,
    Pixel,
}

/// A winit-like event in PiP pixels (what [`InputMapper::feed`] consumes). The real winit path and
/// the debug `input` command both produce these.
#[derive(Clone, Debug, PartialEq)]
pub enum RawInput {
    Move {
        px: f64,
        py: f64,
    },
    /// A button at the last known cursor position.
    Button {
        button: Button,
        pressed: bool,
    },
    Wheel {
        dx: f64,
        dy: f64,
        unit: WheelUnit,
    },
    Key {
        /// USB HID usage (keyboard page) of the physical key, if known.
        hid: Option<u16>,
        pressed: bool,
        repeat: bool,
        /// winit `KeyEvent::text`.
        text: Option<String>,
        mods: Mods,
    },
    ImeCommit(String),
    /// The cursor left the window.
    Leave,
}

/// Result of feeding one event.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fed {
    pub events: Vec<InputEvent>,
    /// A press on the drag handle: the host should start `Window::drag_window()`.
    pub drag: bool,
    /// A press on a resize zone: the host should start `Window::drag_resize_window()`.
    pub resize: Option<ResizeZone>,
    /// The Return button was clicked (press and release on it).
    pub return_click: bool,
}

/// Is this a string a key press should deliver as `Text`? Non-empty and no control characters.
pub fn is_printable(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(char::is_control)
}

fn mod_bit(hid: u16) -> Option<Mods> {
    match hid {
        0xE0 | 0xE4 => Some(Mods::CTRL),
        0xE1 | 0xE5 => Some(Mods::SHIFT),
        0xE2 | 0xE6 => Some(Mods::ALT),
        0xE3 | 0xE7 => Some(Mods::META),
        _ => None,
    }
}

/// The Text-vs-Key rule (`02 §2`): `Some(text)` when the press types text.
///
/// Printable text without Ctrl/Alt/Meta -> text. Ctrl+Alt together without Meta is AltGr (Windows
/// reports it that way): its printable result is text too. Anything else is a `Key`.
pub fn text_for_press(text: Option<&str>, mods: Mods) -> Option<&str> {
    let t = text.filter(|t| is_printable(t))?;
    let altgr = mods.contains(Mods::CTRL | Mods::ALT) && !mods.contains(Mods::META);
    let chord = mods.intersects(Mods::CTRL | Mods::ALT | Mods::META);
    (!chord || altgr).then_some(t)
}

#[derive(Clone, Copy, Debug)]
struct Press {
    at: Instant,
    px: f64,
    py: f64,
    count: u8,
}

/// Maps PiP events to wire events. One per PiP.
#[derive(Debug)]
pub struct InputMapper {
    pip: (u32, u32),
    src: (u32, u32),
    /// Client rect `(x, y, w, h)` in source pixels; `None` until `WindowGeometry` arrives (the
    /// whole capture is client).
    client: Option<(u32, u32, u32, u32)>,
    /// Title bar height (physical px; 0 = no chrome) and the scale factor sizing the zones.
    bar_h: u32,
    ui_scale: f64,
    /// Characters in the Return button label (sizes the button).
    return_chars: u32,
    /// The left button went down on the Return button and has not been released.
    button_down: bool,
    view_only: bool,
    raw_keys: bool,
    cursor: Option<(f64, f64)>,
    /// A `PointerMove` was forwarded and no `PointerLeave` since.
    inside: bool,
    /// Forwarded, still held buttons.
    buttons: u8,
    last_sent: Option<(u32, u32, u8)>,
    last_move_at: Option<Instant>,
    pending_move: bool,
    presses: [Option<Press>; 5],
    /// Click count of the held press per button (for the release).
    held_count: [u8; 5],
    wheel_acc: [f64; 2],
    /// HID usages pressed as `Text` (their release is dropped).
    text_down: HashSet<u16>,
    /// HID usages pressed as `Key` (released on focus loss).
    keys_down: HashSet<u16>,
}

impl InputMapper {
    pub fn new(pip: (u32, u32), src: (u32, u32)) -> Self {
        Self {
            pip,
            src,
            client: None,
            bar_h: 0,
            ui_scale: 0.0,
            return_chars: 20,
            button_down: false,
            view_only: false,
            raw_keys: false,
            cursor: None,
            inside: false,
            buttons: 0,
            last_sent: None,
            last_move_at: None,
            pending_move: false,
            presses: [None; 5],
            held_count: [0; 5],
            wheel_acc: [0.0; 2],
            text_down: HashSet::new(),
            keys_down: HashSet::new(),
        }
    }

    pub fn set_pip_size(&mut self, w: u32, h: u32) {
        self.pip = (w.max(1), h.max(1));
    }

    pub fn pip_size(&self) -> (u32, u32) {
        self.pip
    }

    pub fn set_source_size(&mut self, w: u32, h: u32) {
        self.src = (w.max(1), h.max(1));
        // A rect that no longer fits the capture is stale: back to "all client".
        if let Some((x, y, cw, ch)) = self.client
            && (x.saturating_add(cw) > self.src.0 || y.saturating_add(ch) > self.src.1)
        {
            self.client = None;
        }
    }

    pub fn source_size(&self) -> (u32, u32) {
        self.src
    }

    /// `Control::WindowGeometry`: the client rect inside the capture. An empty rect resets.
    pub fn set_client(&mut self, x: u32, y: u32, w: u32, h: u32) {
        self.client = (w > 0 && h > 0).then_some((x, y, w, h));
    }

    pub fn client(&self) -> Option<(u32, u32, u32, u32)> {
        self.client
    }

    /// Title bar height in physical px and the scale factor for the resize zones. The default
    /// (`0`, `0.0`) means no chrome: no bar, no zones (the whole window is picture).
    pub fn set_chrome(&mut self, bar_h: u32, scale: f64) {
        self.bar_h = bar_h;
        self.ui_scale = scale.max(0.0);
    }

    /// Number of characters of the Return button label (the button is sized from it).
    pub fn set_return_chars(&mut self, n: u32) {
        self.return_chars = n;
    }

    /// The title bar (window px); empty without chrome.
    pub fn bar_rect(&self) -> PxRect {
        PxRect {
            x0: 0.0,
            y0: 0.0,
            x1: f64::from(self.pip.0),
            y1: f64::from(self.bar_h.min(self.pip.1)),
        }
    }

    /// The picture area below the bar `(x, y, w, h)` in window px.
    pub fn picture_rect(&self) -> (u32, u32, u32, u32) {
        let bar = self.bar_h.min(self.pip.1.saturating_sub(1));
        (0, bar, self.pip.0, self.pip.1 - bar)
    }

    /// The Return button, centred in the bar (`None` without a bar).
    pub fn return_button_rect(&self) -> Option<PxRect> {
        if self.bar_h == 0 {
            return None;
        }
        let sc = self.ui_scale;
        let bar_w = f64::from(self.pip.0);
        let logical = (f64::from(self.return_chars) * BTN_CHAR_PX + BTN_PAD_PX).max(BTN_MIN_PX);
        let w = (logical * sc).round().min((bar_w * 0.5).floor()).max(1.0);
        let gap = (BTN_GAP_PX * sc).round();
        let h = (f64::from(self.bar_h) - 2.0 * gap).max(1.0);
        let x0 = ((bar_w - w) / 2.0).floor();
        Some(PxRect {
            x0,
            y0: gap,
            x1: x0 + w,
            y1: gap + h,
        })
    }

    /// The resize zone under a window pixel (`None` away from the borders or without chrome).
    pub fn zone_at(&self, px: f64, py: f64) -> Option<ResizeZone> {
        if self.ui_scale <= 0.0 {
            return None;
        }
        let edge = (EDGE_LOGICAL_PX * self.ui_scale).round().max(1.0);
        let corner = (CORNER_LOGICAL_PX * self.ui_scale).round().max(edge);
        let (w, h) = (f64::from(self.pip.0), f64::from(self.pip.1));
        let in_x = |m: f64| (px < m, px >= w - m);
        let in_y = |m: f64| (py < m, py >= h - m);
        let (cl, cr) = in_x(corner);
        let (ct, cb) = in_y(corner);
        match (cl, cr, ct, cb) {
            (true, _, true, _) => return Some(ResizeZone::NorthWest),
            (_, true, true, _) => return Some(ResizeZone::NorthEast),
            (true, _, _, true) => return Some(ResizeZone::SouthWest),
            (_, true, _, true) => return Some(ResizeZone::SouthEast),
            _ => {}
        }
        let (el, er) = in_x(edge);
        let (et, eb) = in_y(edge);
        match (el, er, et, eb) {
            (true, ..) => Some(ResizeZone::West),
            (_, true, ..) => Some(ResizeZone::East),
            (_, _, true, _) => Some(ResizeZone::North),
            (.., true) => Some(ResizeZone::South),
            _ => None,
        }
    }

    /// Region under the last known cursor position (`None` before the first move / after leave).
    pub fn hover_region(&self) -> Option<Region> {
        self.region_now()
    }

    /// The Return button is held down (pressed look).
    pub fn button_pressed(&self) -> bool {
        self.button_down && self.region_now() == Some(Region::ReturnButton)
    }

    pub fn set_view_only(&mut self, v: bool) {
        self.view_only = v;
    }

    pub fn view_only(&self) -> bool {
        self.view_only
    }

    /// `SpawnFlags::RAW_KEYS`: keys with a HID usage are sent as `Key` down/up, never as `Text`.
    pub fn set_raw_keys(&mut self, v: bool) {
        self.raw_keys = v;
    }

    pub fn raw_keys(&self) -> bool {
        self.raw_keys
    }

    pub fn buttons(&self) -> u8 {
        self.buttons
    }

    /// The letterbox rect `(lx, ly, lw, lh)` the source occupies in the PiP window (inside the
    /// picture area below the title bar).
    pub fn letterbox(&self) -> (u32, u32, u32, u32) {
        let (px, py, pw, ph) = self.picture_rect();
        let (lx, ly, lw, lh) = letterbox(pw, ph, self.src.0, self.src.1);
        (px + lx, py + ly, lw, lh)
    }

    /// Source pixel under a PiP pixel, `None` outside the letterbox rect.
    fn to_source(&self, px: f64, py: f64) -> Option<(u32, u32)> {
        let (lx, ly, lw, lh) = self.letterbox();
        let (lx, ly, lw, lh) = (f64::from(lx), f64::from(ly), f64::from(lw), f64::from(lh));
        if px < lx || py < ly || px >= lx + lw || py >= ly + lh {
            return None;
        }
        Some(self.to_source_clamped(px, py))
    }

    /// Like [`Self::to_source`] but clamped into the capture (drags that leave the window).
    fn to_source_clamped(&self, px: f64, py: f64) -> (u32, u32) {
        let (lx, ly, lw, lh) = self.letterbox();
        let sx = ((px - f64::from(lx)) * f64::from(self.src.0) / f64::from(lw)).floor();
        let sy = ((py - f64::from(ly)) * f64::from(self.src.1) / f64::from(lh)).floor();
        (
            sx.clamp(0.0, f64::from(self.src.0 - 1)) as u32,
            sy.clamp(0.0, f64::from(self.src.1 - 1)) as u32,
        )
    }

    fn client_rect(&self) -> (u32, u32, u32, u32) {
        self.client.unwrap_or((0, 0, self.src.0, self.src.1))
    }

    /// Classify a PiP pixel (`02 §4`).
    pub fn classify_point(&self, px: f64, py: f64) -> Region {
        if let Some(z) = self.zone_at(px, py) {
            return Region::Resize(z);
        }
        if self.bar_h > 0 && py < f64::from(self.bar_h) {
            return match self.return_button_rect() {
                Some(r) if r.contains(px, py) => Region::ReturnButton,
                _ => Region::Bar,
            };
        }
        if self.view_only {
            // ViewOnly: no forwarding, the whole picture drags the PiP (M4 behaviour).
            return Region::DragHandle;
        }
        let Some((sx, sy)) = self.to_source(px, py) else {
            return Region::Outside;
        };
        let (cx, cy, cw, ch) = self.client_rect();
        if sx >= cx && sx < cx.saturating_add(cw) && sy >= cy && sy < cy.saturating_add(ch) {
            Region::Client { sx, sy }
        } else if sy < cy {
            Region::DragHandle
        } else {
            Region::Outside
        }
    }

    fn region_now(&self) -> Option<Region> {
        self.cursor.map(|(x, y)| self.classify_point(x, y))
    }

    /// Source position of the cursor for an event while a button is held (clamped), else only
    /// inside the client rect.
    fn forward_pos(&self) -> Option<(u32, u32)> {
        let (px, py) = self.cursor?;
        if self.buttons != 0 {
            return Some(self.to_source_clamped(px, py));
        }
        match self.classify_point(px, py) {
            Region::Client { sx, sy } => Some((sx, sy)),
            _ => None,
        }
    }

    fn emit_move(&mut self, out: &mut Vec<InputEvent>, now: Instant, force: bool) {
        let Some((x, y)) = self.forward_pos() else {
            self.pending_move = false;
            return;
        };
        let key = (x, y, self.buttons);
        if self.last_sent == Some(key) {
            self.pending_move = false;
            return;
        }
        let due = force
            || self
                .last_move_at
                .is_none_or(|t| now.saturating_duration_since(t) >= MOVE_MIN_INTERVAL);
        if !due {
            self.pending_move = true;
            return;
        }
        self.pending_move = false;
        self.last_sent = Some(key);
        self.last_move_at = Some(now);
        self.inside = true;
        out.push(InputEvent::PointerMove {
            x,
            y,
            buttons: self.buttons,
        });
    }

    fn emit_leave(&mut self, out: &mut Vec<InputEvent>) {
        if self.inside {
            self.inside = false;
            self.pending_move = false;
            self.last_sent = None;
            out.push(InputEvent::PointerLeave);
        }
    }

    /// When a coalesced move must be flushed (`None`: nothing parked).
    pub fn deadline(&self) -> Option<Instant> {
        if self.pending_move {
            self.last_move_at.map(|t| t + MOVE_MIN_INTERVAL)
        } else {
            None
        }
    }

    /// Flush a parked move if its time has come.
    pub fn tick(&mut self, now: Instant) -> Vec<InputEvent> {
        let mut out = Vec::new();
        if self.pending_move && self.deadline().is_some_and(|d| now >= d) {
            self.emit_move(&mut out, now, true);
        }
        out
    }

    /// Feed one event.
    pub fn feed(&mut self, raw: RawInput, now: Instant) -> Fed {
        let mut f = Fed::default();
        match raw {
            RawInput::Move { px, py } => {
                self.cursor = Some((px, py));
                if self.view_only {
                    return f;
                }
                match self.classify_point(px, py) {
                    Region::Client { .. } => {
                        // Entering: the first move goes out at once.
                        let force = !self.inside;
                        self.emit_move(&mut f.events, now, force);
                    }
                    _ if self.buttons != 0 => self.emit_move(&mut f.events, now, false),
                    _ => self.emit_leave(&mut f.events),
                }
            }
            RawInput::Button { button, pressed } => self.on_button(&mut f, button, pressed, now),
            RawInput::Wheel { dx, dy, unit } => self.on_wheel(&mut f, dx, dy, unit),
            RawInput::Key {
                hid,
                pressed,
                repeat,
                text,
                mods,
            } => self.on_key(&mut f, hid, pressed, repeat, text.as_deref(), mods),
            RawInput::ImeCommit(s) => {
                if !self.view_only && is_printable(&s) {
                    f.events.push(InputEvent::Text { utf8: s });
                }
            }
            RawInput::Leave => {
                self.cursor = None;
                self.button_down = false;
                // Buttons still held cannot be completed any more: release them.
                self.release_buttons(&mut f.events);
                self.emit_leave(&mut f.events);
            }
        }
        f
    }

    fn flush_before_click(&mut self, out: &mut Vec<InputEvent>, now: Instant) {
        if self.pending_move || !self.inside {
            self.emit_move(out, now, true);
        }
    }

    fn on_button(&mut self, f: &mut Fed, button: Button, pressed: bool, now: Instant) {
        let bit = button_bit(button);
        let i = button_idx(button);
        let Some((px, py)) = self.cursor else { return };
        if pressed {
            match self.region_now() {
                Some(Region::DragHandle | Region::Bar) if button == Button::Left => f.drag = true,
                Some(Region::Resize(z)) if button == Button::Left => f.resize = Some(z),
                Some(Region::ReturnButton) if button == Button::Left => self.button_down = true,
                Some(Region::Client { sx, sy }) if !self.view_only => {
                    self.flush_before_click(&mut f.events, now);
                    let count = match self.presses[i] {
                        Some(p)
                            if now.saturating_duration_since(p.at) <= CLICK_WINDOW
                                && (p.px - px).abs() <= CLICK_SLOP_PX
                                && (p.py - py).abs() <= CLICK_SLOP_PX =>
                        {
                            p.count.saturating_add(1)
                        }
                        _ => 1,
                    };
                    self.presses[i] = Some(Press {
                        at: now,
                        px,
                        py,
                        count,
                    });
                    self.held_count[i] = count;
                    self.buttons |= bit;
                    self.last_sent = Some((sx, sy, self.buttons));
                    f.events.push(InputEvent::PointerButton {
                        x: sx,
                        y: sy,
                        button,
                        pressed: true,
                        click_count: count,
                    });
                }
                _ => {}
            }
        } else if button == Button::Left && self.button_down {
            self.button_down = false;
            f.return_click = self.region_now() == Some(Region::ReturnButton);
        } else if self.buttons & bit != 0 {
            let (x, y) = self.to_source_clamped(px, py);
            self.buttons &= !bit;
            self.last_sent = Some((x, y, self.buttons));
            f.events.push(InputEvent::PointerButton {
                x,
                y,
                button,
                pressed: false,
                click_count: self.held_count[i].max(1),
            });
            // The drag may have ended outside the client area.
            if self.buttons == 0 && !matches!(self.region_now(), Some(Region::Client { .. })) {
                self.emit_leave(&mut f.events);
            }
        }
    }

    fn release_buttons(&mut self, out: &mut Vec<InputEvent>) {
        let (x, y) = self
            .cursor
            .map(|(px, py)| self.to_source_clamped(px, py))
            .or_else(|| self.last_sent.map(|(x, y, _)| (x, y)))
            .unwrap_or((0, 0));
        for b in [
            Button::Left,
            Button::Right,
            Button::Middle,
            Button::X1,
            Button::X2,
        ] {
            if self.buttons & button_bit(b) != 0 {
                out.push(InputEvent::PointerButton {
                    x,
                    y,
                    button: b,
                    pressed: false,
                    click_count: self.held_count[button_idx(b)].max(1),
                });
            }
        }
        self.buttons = 0;
    }

    fn on_wheel(&mut self, f: &mut Fed, dx: f64, dy: f64, unit: WheelUnit) {
        if self.view_only {
            return;
        }
        let Some((x, y)) = self.forward_pos() else {
            return;
        };
        let k = match unit {
            WheelUnit::Line => 120.0,
            WheelUnit::Pixel => 120.0 / PIXELS_PER_NOTCH,
        };
        let mut v = [0i32; 2];
        for (i, d) in [dx, dy].into_iter().enumerate() {
            self.wheel_acc[i] += d * k;
            let whole = self.wheel_acc[i].trunc();
            self.wheel_acc[i] -= whole;
            v[i] = whole as i32;
        }
        if v != [0, 0] {
            f.events.push(InputEvent::Wheel {
                x,
                y,
                dx_v120: v[0],
                dy_v120: v[1],
            });
        }
    }

    fn on_key(
        &mut self,
        f: &mut Fed,
        hid: Option<u16>,
        pressed: bool,
        repeat: bool,
        text: Option<&str>,
        mods: Mods,
    ) {
        if self.view_only {
            return;
        }
        let mut mods = mods;
        if let Some(b) = hid.and_then(mod_bit) {
            mods.set(b, pressed);
        }
        if pressed {
            // Raw-keys lease: a key with a HID usage always goes as real key events, so the
            // target sees it held; only usage-less text (IME, compose, dead keys) stays `Text`.
            let text_ok = !(self.raw_keys && hid.is_some());
            if let Some(t) = text_for_press(text, mods).filter(|_| text_ok) {
                if let Some(h) = hid {
                    self.text_down.insert(h);
                }
                f.events.push(InputEvent::Text { utf8: t.to_owned() });
                return;
            }
            if let Some(h) = hid {
                self.keys_down.insert(h);
                f.events.push(InputEvent::Key {
                    hid_usage: h,
                    pressed: true,
                    mods,
                    repeat,
                });
            }
        } else if let Some(h) = hid {
            if self.text_down.remove(&h) {
                return; // the press typed text: nothing to release
            }
            self.keys_down.remove(&h);
            f.events.push(InputEvent::Key {
                hid_usage: h,
                pressed: false,
                mods,
                repeat: false,
            });
        }
    }

    /// Keyboard focus was lost: release held keys and buttons so nothing sticks on the origin.
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let mut out = Vec::new();
        let mut keys: Vec<u16> = self.keys_down.drain().collect();
        keys.sort_unstable();
        for h in keys {
            out.push(InputEvent::Key {
                hid_usage: h,
                pressed: false,
                mods: Mods::empty(),
                repeat: false,
            });
        }
        self.text_down.clear();
        self.release_buttons(&mut out);
        out
    }
}

/// `(winit name, KeyCode, HID usage)` rows, one macro for both directions.
macro_rules! key_table {
    ($($name:ident = $hid:expr),* $(,)?) => {
        /// winit `KeyCode` <-> USB HID usage (keyboard/keypad page 0x07).
        pub const KEY_TABLE: &[(&str, KeyCode, u16)] =
            &[$((stringify!($name), KeyCode::$name, $hid)),*];
    };
}

key_table! {
    KeyA = 0x04, KeyB = 0x05, KeyC = 0x06, KeyD = 0x07, KeyE = 0x08, KeyF = 0x09, KeyG = 0x0A,
    KeyH = 0x0B, KeyI = 0x0C, KeyJ = 0x0D, KeyK = 0x0E, KeyL = 0x0F, KeyM = 0x10, KeyN = 0x11,
    KeyO = 0x12, KeyP = 0x13, KeyQ = 0x14, KeyR = 0x15, KeyS = 0x16, KeyT = 0x17, KeyU = 0x18,
    KeyV = 0x19, KeyW = 0x1A, KeyX = 0x1B, KeyY = 0x1C, KeyZ = 0x1D,
    Digit1 = 0x1E, Digit2 = 0x1F, Digit3 = 0x20, Digit4 = 0x21, Digit5 = 0x22, Digit6 = 0x23,
    Digit7 = 0x24, Digit8 = 0x25, Digit9 = 0x26, Digit0 = 0x27,
    Enter = 0x28, Escape = 0x29, Backspace = 0x2A, Tab = 0x2B, Space = 0x2C, Minus = 0x2D,
    Equal = 0x2E, BracketLeft = 0x2F, BracketRight = 0x30, Backslash = 0x31,
    Semicolon = 0x33, Quote = 0x34, Backquote = 0x35, Comma = 0x36, Period = 0x37, Slash = 0x38,
    CapsLock = 0x39,
    F1 = 0x3A, F2 = 0x3B, F3 = 0x3C, F4 = 0x3D, F5 = 0x3E, F6 = 0x3F, F7 = 0x40, F8 = 0x41,
    F9 = 0x42, F10 = 0x43, F11 = 0x44, F12 = 0x45,
    PrintScreen = 0x46, ScrollLock = 0x47, Pause = 0x48, Insert = 0x49, Home = 0x4A,
    PageUp = 0x4B, Delete = 0x4C, End = 0x4D, PageDown = 0x4E,
    ArrowRight = 0x4F, ArrowLeft = 0x50, ArrowDown = 0x51, ArrowUp = 0x52,
    NumLock = 0x53, NumpadDivide = 0x54, NumpadMultiply = 0x55, NumpadSubtract = 0x56,
    NumpadAdd = 0x57, NumpadEnter = 0x58,
    Numpad1 = 0x59, Numpad2 = 0x5A, Numpad3 = 0x5B, Numpad4 = 0x5C, Numpad5 = 0x5D,
    Numpad6 = 0x5E, Numpad7 = 0x5F, Numpad8 = 0x60, Numpad9 = 0x61, Numpad0 = 0x62,
    NumpadDecimal = 0x63, IntlBackslash = 0x64, ContextMenu = 0x65, Power = 0x66,
    NumpadEqual = 0x67,
    F13 = 0x68, F14 = 0x69, F15 = 0x6A, F16 = 0x6B, F17 = 0x6C, F18 = 0x6D, F19 = 0x6E,
    F20 = 0x6F, F21 = 0x70, F22 = 0x71, F23 = 0x72, F24 = 0x73,
    Help = 0x75, Again = 0x79, Undo = 0x7A, Cut = 0x7B, Copy = 0x7C, Paste = 0x7D, Find = 0x7E,
    NumpadComma = 0x85, IntlRo = 0x87, KanaMode = 0x88, IntlYen = 0x89, Convert = 0x8A,
    NonConvert = 0x8B, Lang1 = 0x90, Lang2 = 0x91, Lang3 = 0x92, Lang4 = 0x93, Lang5 = 0x94,
    ControlLeft = 0xE0, ShiftLeft = 0xE1, AltLeft = 0xE2, SuperLeft = 0xE3,
    ControlRight = 0xE4, ShiftRight = 0xE5, AltRight = 0xE6, SuperRight = 0xE7,
}

/// HID usage of a winit physical key.
pub fn hid_usage(code: KeyCode) -> Option<u16> {
    KEY_TABLE.iter().find(|r| r.1 == code).map(|r| r.2)
}

/// HID usage from a winit `KeyCode` variant name (`"KeyA"`, `"ArrowLeft"`), for the debug command.
pub fn hid_from_name(name: &str) -> Option<u16> {
    KEY_TABLE.iter().find(|r| r.0 == name).map(|r| r.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: (u32, u32) = (1282, 752);
    const CLIENT: (u32, u32, u32, u32) = (1, 31, 1280, 720);

    fn t0() -> Instant {
        Instant::now()
    }

    fn mapper(scale_pct: u32) -> InputMapper {
        let pip = (SRC.0 * scale_pct / 100, SRC.1 * scale_pct / 100);
        let mut m = InputMapper::new(pip, SRC);
        m.set_client(CLIENT.0, CLIENT.1, CLIENT.2, CLIENT.3);
        m
    }

    fn key(hid: u16, pressed: bool, text: Option<&str>, mods: Mods) -> RawInput {
        RawInput::Key {
            hid: Some(hid),
            pressed,
            repeat: false,
            text: text.map(Into::into),
            mods,
        }
    }

    fn texts(f: &Fed) -> Vec<String> {
        f.events
            .iter()
            .filter_map(|e| match e {
                InputEvent::Text { utf8 } => Some(utf8.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn source_pixels_round_trip_at_every_scale() {
        for pct in [50, 100, 150] {
            let m = mapper(pct);
            let (lx, ly, lw, lh) = m.letterbox();
            for sy in 0..SRC.1 {
                for sx in 0..SRC.0 {
                    // The PiP pixel containing the source pixel's centre.
                    let px =
                        f64::from(lx) + (f64::from(sx) + 0.5) * f64::from(lw) / f64::from(SRC.0);
                    let py =
                        f64::from(ly) + (f64::from(sy) + 0.5) * f64::from(lh) / f64::from(SRC.1);
                    let (rx, ry) = m
                        .to_source(px.floor() + 0.5, py.floor() + 0.5)
                        .unwrap_or_else(|| panic!("{pct}%: ({sx},{sy}) outside the letterbox"));
                    assert!(rx.abs_diff(sx) <= 1, "{pct}%: x {sx} -> {rx}");
                    assert!(ry.abs_diff(sy) <= 1, "{pct}%: y {sy} -> {ry}");
                }
            }
            // Interior client pixels classify as client at the matching source pixel.
            let (px, py) = (f64::from(lx) + 0.5 + 100.0, f64::from(ly) + 0.5 + 200.0);
            assert!(
                matches!(m.classify_point(px, py), Region::Client { .. }),
                "{pct}%"
            );
        }
    }

    #[test]
    fn exact_at_100_percent() {
        let m = mapper(100);
        assert_eq!(
            m.classify_point(1.0, 31.0),
            Region::Client { sx: 1, sy: 31 }
        );
        assert_eq!(
            m.classify_point(1280.0, 750.0),
            Region::Client { sx: 1280, sy: 750 }
        );
    }

    #[test]
    fn regions() {
        let mut m = mapper(100);
        // Title bar band above the client rect, any x inside the capture.
        assert_eq!(m.classify_point(600.0, 10.0), Region::DragHandle);
        assert_eq!(m.classify_point(0.0, 0.0), Region::DragHandle);
        // Left/right/bottom borders.
        assert_eq!(m.classify_point(0.0, 400.0), Region::Outside);
        assert_eq!(m.classify_point(1281.0, 400.0), Region::Outside);
        assert_eq!(m.classify_point(600.0, 751.0), Region::Outside);
        // Letterbox bars (window wider than the source aspect).
        let mut w = InputMapper::new((2000, 752), SRC);
        w.set_client(1, 31, 1280, 720);
        assert_eq!(w.classify_point(10.0, 400.0), Region::Outside);
        assert_eq!(w.classify_point(2000.0 - 10.0, 400.0), Region::Outside);
        assert!(matches!(
            w.classify_point(1000.0, 400.0),
            Region::Client { .. }
        ));
        // ViewOnly: the whole picture drags, nothing is forwarded.
        m.set_view_only(true);
        assert_eq!(m.classify_point(600.0, 400.0), Region::DragHandle);
        let f = m.feed(
            RawInput::Move {
                px: 600.0,
                py: 400.0,
            },
            t0(),
        );
        assert!(f.events.is_empty());
    }

    #[test]
    fn no_geometry_means_all_client() {
        let m = InputMapper::new((641, 376), SRC);
        assert!(matches!(m.classify_point(5.0, 2.0), Region::Client { .. }));
    }

    /// A mapper with the title bar: scale factor 1 (bar 28 px), picture = `pct` % of the source.
    fn chrome_mapper(pct: u32) -> InputMapper {
        let bar = bar_height_px(1.0);
        let pip = (SRC.0 * pct / 100, SRC.1 * pct / 100 + bar);
        let mut m = InputMapper::new(pip, SRC);
        m.set_chrome(bar, 1.0);
        m.set_client(CLIENT.0, CLIENT.1, CLIENT.2, CLIENT.3);
        m
    }

    #[test]
    fn chrome_regions_at_50_100_150_percent() {
        for pct in [50u32, 100, 150] {
            let m = chrome_mapper(pct);
            let (w, h) = m.pip_size();
            let (wf, hf) = (f64::from(w), f64::from(h));
            // Geometry: bar on top, picture below it, button centred in the bar.
            assert_eq!(m.bar_rect().y1, 28.0, "{pct}%");
            assert_eq!(m.picture_rect(), (0, 28, w, h - 28), "{pct}%");
            let btn = m.return_button_rect().expect("button");
            let cx = (btn.x0 + btn.x1) / 2.0;
            assert!((cx - wf / 2.0).abs() <= 1.0, "{pct}%: centred");
            assert!(btn.y0 >= 0.0 && btn.y1 <= 28.0 && btn.x0 > 6.0 && btn.x1 < wf);
            assert_eq!(
                m.classify_point(cx, 14.0),
                Region::ReturnButton,
                "{pct}% button"
            );
            // Drag area: bar left of the button, and right of it.
            assert_eq!(m.classify_point(btn.x0 - 3.0, 14.0), Region::Bar, "{pct}%");
            assert_eq!(m.classify_point(btn.x1 + 3.0, 14.0), Region::Bar, "{pct}%");
            assert_eq!(m.classify_point(30.0, 14.0), Region::Bar, "{pct}%");
            // Four edges (away from the corners).
            let (mx, my) = (wf / 2.0, hf / 2.0);
            assert_eq!(
                m.classify_point(mx, 2.0),
                Region::Resize(ResizeZone::North),
                "{pct}%"
            );
            assert_eq!(
                m.classify_point(mx, hf - 2.0),
                Region::Resize(ResizeZone::South)
            );
            assert_eq!(m.classify_point(2.0, my), Region::Resize(ResizeZone::West));
            assert_eq!(
                m.classify_point(wf - 2.0, my),
                Region::Resize(ResizeZone::East)
            );
            // Four corners (16 px squares) and the 6 px edge limit.
            assert_eq!(
                m.classify_point(10.0, 10.0),
                Region::Resize(ResizeZone::NorthWest)
            );
            assert_eq!(
                m.classify_point(wf - 10.0, 10.0),
                Region::Resize(ResizeZone::NorthEast)
            );
            assert_eq!(
                m.classify_point(10.0, hf - 10.0),
                Region::Resize(ResizeZone::SouthWest)
            );
            assert_eq!(
                m.classify_point(wf - 10.0, hf - 10.0),
                Region::Resize(ResizeZone::SouthEast)
            );
            assert_eq!(
                m.classify_point(6.0, my),
                Region::Client {
                    sx: 6 * 100 / pct,
                    sy: ((my - 28.0) * 100.0 / f64::from(pct)).floor() as u32
                }
            );
            assert!(matches!(
                m.classify_point(mx, hf - 7.0),
                Region::Client { .. } | Region::Outside
            ));
            // Zones beat the button/bar/title band even at the very top-left of the picture.
            assert_eq!(
                m.classify_point(0.0, 28.0),
                Region::Resize(ResizeZone::West)
            );
            // Source title band: client y starts at source row 31 -> window row 28 + 31*pct/100.
            let band_y = 28.0 + f64::from(CLIENT.1) * f64::from(pct) / 100.0 - 2.0;
            assert_eq!(m.classify_point(mx, band_y), Region::DragHandle, "{pct}%");
            // Client mapping honours the bar offset: picture pixel (px, 28 + k) -> source row.
            let (lx, ly, lw, lh) = m.letterbox();
            assert_eq!((lx, ly, lw, lh), (0, 28, w, h - 28), "{pct}%");
            let (px, py) = (
                mx.floor() + 0.5,
                28.0 + 400.0 * f64::from(pct) / 100.0 + 0.5,
            );
            match m.classify_point(px, py) {
                Region::Client { sx, sy } => {
                    assert!(sy.abs_diff(400) <= 1, "{pct}%: sy {sy}");
                    assert!(sx.abs_diff((px * 100.0 / f64::from(pct)).floor() as u32) <= 1);
                }
                r => panic!("{pct}%: {r:?}"),
            }
        }
    }

    #[test]
    fn chrome_letterbox_stays_below_the_bar() {
        // A window wider than the picture aspect: pillarbox inside the picture rect.
        let mut m = InputMapper::new((2000, 752 + 28), SRC);
        m.set_chrome(28, 1.0);
        let (lx, ly, lw, lh) = m.letterbox();
        assert_eq!((ly, lh), (28, 752));
        assert_eq!(lw, 1282);
        assert_eq!(lx, (2000 - 1282) / 2);
        assert!(matches!(m.classify_point(150.0, 400.0), Region::Outside));
    }

    #[test]
    fn chrome_zones_scale_with_the_output() {
        let mut m = InputMapper::new((600, 400), (600, 372));
        m.set_chrome(bar_height_px(1.5), 1.5);
        assert_eq!(m.bar_rect().y1, 42.0);
        // 6 px * 1.5 = 9 px edges, 16 * 1.5 = 24 px corners.
        assert_eq!(m.zone_at(8.0, 200.0), Some(ResizeZone::West));
        assert_eq!(m.zone_at(9.0, 200.0), None);
        assert_eq!(m.zone_at(20.0, 20.0), Some(ResizeZone::NorthWest));
        assert_eq!(m.zone_at(30.0, 30.0), None);
    }

    #[test]
    fn chrome_view_only_picture_drags_but_zones_and_button_stay() {
        let mut m = chrome_mapper(100);
        m.set_view_only(true);
        assert_eq!(m.classify_point(600.0, 400.0), Region::DragHandle);
        assert_eq!(
            m.classify_point(2.0, 400.0),
            Region::Resize(ResizeZone::West)
        );
        let btn = m.return_button_rect().expect("button");
        assert_eq!(
            m.classify_point((btn.x0 + btn.x1) / 2.0, 14.0),
            Region::ReturnButton
        );
    }

    #[test]
    fn chrome_presses_report_drag_resize_and_return_click() {
        let mut m = chrome_mapper(100);
        let t = t0();
        let click = |m: &mut InputMapper, x: f64, y: f64| {
            m.feed(RawInput::Move { px: x, py: y }, t);
            let down = m.feed(
                RawInput::Button {
                    button: Button::Left,
                    pressed: true,
                },
                t,
            );
            let up = m.feed(
                RawInput::Button {
                    button: Button::Left,
                    pressed: false,
                },
                t,
            );
            (down, up)
        };
        let (d, u) = click(&mut m, 40.0, 14.0);
        assert!(d.drag && d.events.is_empty() && !u.return_click);
        let (d, _) = click(&mut m, 1.0, 400.0);
        assert_eq!(d.resize, Some(ResizeZone::West));
        assert!(!d.drag && d.events.is_empty());
        let btn = m.return_button_rect().expect("button");
        let cx = (btn.x0 + btn.x1) / 2.0;
        let (d, u) = click(&mut m, cx, 14.0);
        assert!(!d.drag && d.resize.is_none() && d.events.is_empty());
        assert!(u.return_click && u.events.is_empty());
        // Press on the button, release elsewhere: no click.
        m.feed(RawInput::Move { px: cx, py: 14.0 }, t);
        m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: true,
            },
            t,
        );
        assert!(m.button_pressed());
        m.feed(RawInput::Move { px: 40.0, py: 14.0 }, t);
        assert!(!m.button_pressed());
        let up = m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: false,
            },
            t,
        );
        assert!(!up.return_click);
        // Nothing of the above reached the origin; a client click still does.
        let (d, _) = click(&mut m, 300.0, 300.0);
        assert!(!d.events.is_empty());
    }

    #[test]
    fn moves_enter_leave_and_coalesce() {
        let mut m = mapper(100);
        let t = t0();
        // Outside: nothing.
        assert!(
            m.feed(
                RawInput::Move {
                    px: 600.0,
                    py: 10.0
                },
                t
            )
            .events
            .is_empty()
        );
        // Enter: first move immediate.
        let f = m.feed(
            RawInput::Move {
                px: 100.0,
                py: 100.0,
            },
            t,
        );
        assert_eq!(
            f.events,
            vec![InputEvent::PointerMove {
                x: 100,
                y: 100,
                buttons: 0
            }]
        );
        // 5 ms later: parked.
        let f = m.feed(
            RawInput::Move {
                px: 105.0,
                py: 100.0,
            },
            t + Duration::from_millis(5),
        );
        assert!(f.events.is_empty());
        let d = m.deadline().expect("parked");
        assert!(m.tick(t + Duration::from_millis(5)).is_empty());
        assert_eq!(
            m.tick(d),
            vec![InputEvent::PointerMove {
                x: 105,
                y: 100,
                buttons: 0
            }]
        );
        assert!(m.deadline().is_none());
        // Same pixel again: nothing.
        let f = m.feed(
            RawInput::Move {
                px: 105.2,
                py: 100.4,
            },
            t + Duration::from_millis(100),
        );
        assert!(f.events.is_empty());
        // Into the title bar: leave once.
        let f = m.feed(
            RawInput::Move {
                px: 105.0,
                py: 10.0,
            },
            t + Duration::from_millis(200),
        );
        assert_eq!(f.events, vec![InputEvent::PointerLeave]);
        assert!(
            m.feed(
                RawInput::Move {
                    px: 106.0,
                    py: 10.0
                },
                t + Duration::from_millis(300)
            )
            .events
            .is_empty()
        );
        // Back in, then the window edge.
        m.feed(
            RawInput::Move {
                px: 300.0,
                py: 300.0,
            },
            t + Duration::from_millis(400),
        );
        let f = m.feed(RawInput::Leave, t + Duration::from_millis(410));
        assert_eq!(f.events, vec![InputEvent::PointerLeave]);
        assert!(
            m.feed(RawInput::Leave, t + Duration::from_millis(420))
                .events
                .is_empty()
        );
    }

    #[test]
    fn click_drag_and_counts() {
        let mut m = mapper(100);
        let t = t0();
        let f = m.feed(
            RawInput::Move {
                px: 200.0,
                py: 200.0,
            },
            t,
        );
        assert_eq!(f.events.len(), 1);
        let f = m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: true,
            },
            t,
        );
        assert_eq!(
            f.events,
            vec![InputEvent::PointerButton {
                x: 200,
                y: 200,
                button: Button::Left,
                pressed: true,
                click_count: 1
            }]
        );
        // Drag past the client area (below the capture): clamped, buttons held.
        let f = m.feed(
            RawInput::Move {
                px: 300.0,
                py: 900.0,
            },
            t + Duration::from_millis(20),
        );
        assert_eq!(
            f.events,
            vec![InputEvent::PointerMove {
                x: 300,
                y: 751,
                buttons: BTN_LEFT
            }]
        );
        let f = m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: false,
            },
            t + Duration::from_millis(30),
        );
        assert!(matches!(
            f.events[0],
            InputEvent::PointerButton {
                pressed: false,
                button: Button::Left,
                y: 751,
                ..
            }
        ));
        assert_eq!(f.events.last(), Some(&InputEvent::PointerLeave));
        assert_eq!(m.buttons(), 0);
        // Double click: two presses within 500 ms and 4 px.
        m.feed(
            RawInput::Move {
                px: 400.0,
                py: 400.0,
            },
            t + Duration::from_secs(1),
        );
        let at = t + Duration::from_secs(1);
        let c1 = m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: true,
            },
            at,
        );
        m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: false,
            },
            at + Duration::from_millis(50),
        );
        let c2 = m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: true,
            },
            at + Duration::from_millis(200),
        );
        let rel = m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: false,
            },
            at + Duration::from_millis(250),
        );
        let count = |f: &Fed| match f.events.last() {
            Some(InputEvent::PointerButton { click_count, .. }) => *click_count,
            e => panic!("{e:?}"),
        };
        assert_eq!((count(&c1), count(&c2), count(&rel)), (1, 2, 2));
        // Too slow -> 1 again.
        let c3 = m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: true,
            },
            at + Duration::from_millis(900),
        );
        assert_eq!(count(&c3), 1);
    }

    #[test]
    fn title_bar_press_drags_and_forwards_nothing() {
        let mut m = mapper(100);
        let t = t0();
        m.feed(
            RawInput::Move {
                px: 600.0,
                py: 10.0,
            },
            t,
        );
        let f = m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: true,
            },
            t,
        );
        assert!(f.drag && f.events.is_empty());
        let f = m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: false,
            },
            t,
        );
        assert!(!f.drag && f.events.is_empty());
        // Right button in the title bar: nothing at all.
        let f = m.feed(
            RawInput::Button {
                button: Button::Right,
                pressed: true,
            },
            t,
        );
        assert!(!f.drag && f.events.is_empty());
        // ViewOnly drags from anywhere.
        m.set_view_only(true);
        m.feed(
            RawInput::Move {
                px: 600.0,
                py: 400.0,
            },
            t,
        );
        assert!(
            m.feed(
                RawInput::Button {
                    button: Button::Left,
                    pressed: true
                },
                t
            )
            .drag
        );
    }

    #[test]
    fn wheel_lines_pixels_and_remainders() {
        let mut m = mapper(100);
        let t = t0();
        m.feed(
            RawInput::Move {
                px: 200.0,
                py: 200.0,
            },
            t,
        );
        let f = m.feed(
            RawInput::Wheel {
                dx: 0.0,
                dy: 1.0,
                unit: WheelUnit::Line,
            },
            t,
        );
        assert_eq!(
            f.events,
            vec![InputEvent::Wheel {
                x: 200,
                y: 200,
                dx_v120: 0,
                dy_v120: 120
            }]
        );
        let f = m.feed(
            RawInput::Wheel {
                dx: -2.0,
                dy: -3.0,
                unit: WheelUnit::Line,
            },
            t,
        );
        assert_eq!(
            f.events,
            vec![InputEvent::Wheel {
                x: 200,
                y: 200,
                dx_v120: -240,
                dy_v120: -360
            }]
        );
        // 40 px = one notch; 13 px = 39 units, remainders carried (13 * 3 = 39, no fraction), so
        // use 10.5 px = 31.5 units twice -> 31 then 32.
        let f1 = m.feed(
            RawInput::Wheel {
                dx: 0.0,
                dy: 10.5,
                unit: WheelUnit::Pixel,
            },
            t,
        );
        let f2 = m.feed(
            RawInput::Wheel {
                dx: 0.0,
                dy: 10.5,
                unit: WheelUnit::Pixel,
            },
            t,
        );
        let dy = |f: &Fed| match f.events.first() {
            Some(InputEvent::Wheel { dy_v120, .. }) => *dy_v120,
            e => panic!("{e:?}"),
        };
        assert_eq!((dy(&f1), dy(&f2)), (31, 32));
        // Outside the client area: dropped.
        m.feed(
            RawInput::Move {
                px: 600.0,
                py: 10.0,
            },
            t,
        );
        assert!(
            m.feed(
                RawInput::Wheel {
                    dx: 0.0,
                    dy: 1.0,
                    unit: WheelUnit::Line
                },
                t
            )
            .events
            .is_empty()
        );
    }

    #[test]
    fn text_vs_key_rule() {
        let mut m = mapper(100);
        let t = t0();
        // Mixed-script string typed as individual presses: each is Text.
        let mut typed = String::new();
        for (i, c) in "Héllo ✓ 漢字".chars().enumerate() {
            let s = c.to_string();
            let f = m.feed(key(0x04 + i as u16 % 20, true, Some(&s), Mods::empty()), t);
            typed.push_str(&texts(&f).concat());
            m.feed(key(0x04 + i as u16 % 20, false, Some(&s), Mods::empty()), t);
        }
        assert_eq!(typed, "Héllo ✓ 漢字");
        // Releases of Text keys are dropped; a lone release of an unknown key passes.
        assert!(
            m.feed(key(0x04, false, None, Mods::empty()), t)
                .events
                .len()
                == 1
        );
        // Shift+a -> Text "A" (the Shift press itself is a Key).
        let sh = m.feed(key(0xE1, true, None, Mods::SHIFT), t);
        assert_eq!(
            sh.events,
            vec![InputEvent::Key {
                hid_usage: 0xE1,
                pressed: true,
                mods: Mods::SHIFT,
                repeat: false
            }]
        );
        let f = m.feed(key(0x04, true, Some("A"), Mods::SHIFT), t);
        assert_eq!(f.events, vec![InputEvent::Text { utf8: "A".into() }]);
        // Ctrl+A: control char text -> Key chord.
        m.feed(key(0xE0, true, None, Mods::CTRL), t);
        let f = m.feed(key(0x04, true, Some("\u{1}"), Mods::CTRL), t);
        assert_eq!(
            f.events,
            vec![InputEvent::Key {
                hid_usage: 0x04,
                pressed: true,
                mods: Mods::CTRL,
                repeat: false
            }]
        );
        // Ctrl+A with printable text still a chord.
        let f = m.feed(key(0x04, true, Some("a"), Mods::CTRL), t);
        assert!(matches!(f.events[0], InputEvent::Key { .. }));
        // Alt+x and Meta+x chords.
        assert!(matches!(
            m.feed(key(0x1B, true, Some("x"), Mods::ALT), t).events[0],
            InputEvent::Key { .. }
        ));
        assert!(matches!(
            m.feed(key(0x1B, true, Some("x"), Mods::META), t).events[0],
            InputEvent::Key { .. }
        ));
        // AltGr (Ctrl+Alt on Windows, or none on Linux): printable result is Text.
        let f = m.feed(key(0x14, true, Some("@"), Mods::CTRL | Mods::ALT), t);
        assert_eq!(f.events, vec![InputEvent::Text { utf8: "@".into() }]);
        let f = m.feed(key(0x14, true, Some("€"), Mods::empty()), t);
        assert_eq!(f.events, vec![InputEvent::Text { utf8: "€".into() }]);
        // Enter / Backspace / Tab / Escape carry control text: Key.
        for (hid, txt) in [
            (0x28, "\r"),
            (0x2A, "\u{8}"),
            (0x2B, "\t"),
            (0x29, "\u{1b}"),
            (0x4C, "\u{7f}"),
        ] {
            let f = m.feed(key(hid, true, Some(txt), Mods::empty()), t);
            assert!(
                matches!(f.events[0], InputEvent::Key { hid_usage, pressed: true, .. } if hid_usage == hid)
            );
            let r = m.feed(key(hid, false, None, Mods::empty()), t);
            assert!(matches!(
                r.events[0],
                InputEvent::Key { pressed: false, .. }
            ));
        }
        // Arrows, F-keys, Home: no text at all.
        for hid in [0x50, 0x3A, 0x73, 0x4A, 0x4B, 0x4E, 0x49] {
            let f = m.feed(key(hid, true, None, Mods::empty()), t);
            assert!(matches!(f.events[0], InputEvent::Key { .. }));
        }
        // Repeat of a text key is Text again.
        let f = m.feed(
            RawInput::Key {
                hid: Some(0x05),
                pressed: true,
                repeat: true,
                text: Some("b".into()),
                mods: Mods::empty(),
            },
            t,
        );
        assert_eq!(f.events, vec![InputEvent::Text { utf8: "b".into() }]);
        // Space is printable.
        let f = m.feed(key(0x2C, true, Some(" "), Mods::empty()), t);
        assert_eq!(f.events, vec![InputEvent::Text { utf8: " ".into() }]);
        // IME commit.
        let f = m.feed(RawInput::ImeCommit("漢字".into()), t);
        assert_eq!(
            f.events,
            vec![InputEvent::Text {
                utf8: "漢字".into()
            }]
        );
        assert!(
            m.feed(RawInput::ImeCommit(String::new()), t)
                .events
                .is_empty()
        );
        // ViewOnly: nothing.
        m.set_view_only(true);
        assert!(
            m.feed(key(0x04, true, Some("a"), Mods::empty()), t)
                .events
                .is_empty()
        );
    }

    #[test]
    fn focus_loss_releases_held_input() {
        let mut m = mapper(100);
        let t = t0();
        m.feed(key(0x28, true, Some("\r"), Mods::empty()), t);
        m.feed(
            RawInput::Move {
                px: 200.0,
                py: 200.0,
            },
            t,
        );
        m.feed(
            RawInput::Button {
                button: Button::Left,
                pressed: true,
            },
            t,
        );
        let out = m.release_all();
        assert_eq!(out.len(), 2);
        assert!(matches!(
            out[0],
            InputEvent::Key {
                hid_usage: 0x28,
                pressed: false,
                ..
            }
        ));
        assert!(matches!(
            out[1],
            InputEvent::PointerButton { pressed: false, .. }
        ));
        assert!(m.release_all().is_empty());
    }

    fn kev(hid: u16, pressed: bool, mods: Mods, repeat: bool) -> InputEvent {
        InputEvent::Key {
            hid_usage: hid,
            pressed,
            mods,
            repeat,
        }
    }

    #[test]
    fn raw_keys_mode_sends_key_down_and_up_not_text() {
        let mut m = mapper(100);
        m.set_raw_keys(true);
        assert!(m.raw_keys());
        let t = t0();
        // W down / repeat / up.
        let f = m.feed(key(0x1A, true, Some("w"), Mods::empty()), t);
        assert_eq!(f.events, vec![kev(0x1A, true, Mods::empty(), false)]);
        let f = m.feed(
            RawInput::Key {
                hid: Some(0x1A),
                pressed: true,
                repeat: true,
                text: Some("w".into()),
                mods: Mods::empty(),
            },
            t,
        );
        assert_eq!(f.events, vec![kev(0x1A, true, Mods::empty(), true)]);
        let f = m.feed(key(0x1A, false, None, Mods::empty()), t);
        assert_eq!(f.events, vec![kev(0x1A, false, Mods::empty(), false)]);
        // Shift+W is still Key events (no text shortcut).
        m.feed(key(0xE1, true, None, Mods::SHIFT), t);
        let f = m.feed(key(0x1A, true, Some("W"), Mods::SHIFT), t);
        assert_eq!(f.events, vec![kev(0x1A, true, Mods::SHIFT, false)]);
        // Held keys are released on focus loss.
        let out = m.release_all();
        assert_eq!(
            out,
            vec![
                kev(0x1A, false, Mods::empty(), false),
                kev(0xE1, false, Mods::empty(), false)
            ]
        );
        assert!(m.release_all().is_empty());
        // Text without a HID usage (IME, compose, dead key) is still Text.
        let f = m.feed(
            RawInput::Key {
                hid: None,
                pressed: true,
                repeat: false,
                text: Some("é".into()),
                mods: Mods::empty(),
            },
            t,
        );
        assert_eq!(f.events, vec![InputEvent::Text { utf8: "é".into() }]);
        assert_eq!(
            m.feed(RawInput::ImeCommit("漢".into()), t).events,
            vec![InputEvent::Text { utf8: "漢".into() }]
        );
    }

    #[test]
    fn non_raw_mode_still_types_text() {
        let mut m = mapper(100);
        assert!(!m.raw_keys());
        let t = t0();
        let f = m.feed(key(0x1A, true, Some("w"), Mods::empty()), t);
        assert_eq!(f.events, vec![InputEvent::Text { utf8: "w".into() }]);
        assert!(
            m.feed(key(0x1A, false, None, Mods::empty()), t)
                .events
                .is_empty()
        );
        assert!(m.release_all().is_empty());
    }

    #[test]
    fn key_table_is_consistent() {
        let mut names = HashSet::new();
        let mut hids = HashSet::new();
        for (n, c, h) in KEY_TABLE {
            assert!(names.insert(*n), "dup name {n}");
            assert!(hids.insert(*h), "dup hid {h:#x}");
            assert_eq!(hid_usage(*c), Some(*h));
            assert_eq!(hid_from_name(n), Some(*h));
        }
        // Spot checks against the HID usage tables.
        assert_eq!(hid_usage(KeyCode::KeyA), Some(0x04));
        assert_eq!(hid_usage(KeyCode::KeyZ), Some(0x1D));
        assert_eq!(hid_usage(KeyCode::Digit1), Some(0x1E));
        assert_eq!(hid_usage(KeyCode::Digit0), Some(0x27));
        assert_eq!(hid_usage(KeyCode::Enter), Some(0x28));
        assert_eq!(hid_usage(KeyCode::Space), Some(0x2C));
        assert_eq!(hid_usage(KeyCode::F1), Some(0x3A));
        assert_eq!(hid_usage(KeyCode::F12), Some(0x45));
        assert_eq!(hid_usage(KeyCode::F13), Some(0x68));
        assert_eq!(hid_usage(KeyCode::F24), Some(0x73));
        assert_eq!(hid_usage(KeyCode::ArrowUp), Some(0x52));
        assert_eq!(hid_usage(KeyCode::Numpad0), Some(0x62));
        assert_eq!(hid_usage(KeyCode::NumpadEnter), Some(0x58));
        assert_eq!(hid_usage(KeyCode::ControlLeft), Some(0xE0));
        assert_eq!(hid_usage(KeyCode::SuperRight), Some(0xE7));
        assert_eq!(hid_usage(KeyCode::Backquote), Some(0x35));
        // F1..F24 contiguous per half, all 24 present.
        for i in 1..=24 {
            assert!(hid_from_name(&format!("F{i}")).is_some(), "F{i}");
        }
        assert_eq!(hid_from_name("Nope"), None);
        assert_eq!(hid_usage(KeyCode::Fn), None);
    }

    #[test]
    fn printable_and_chord_helpers() {
        assert!(is_printable("a") && is_printable("漢") && is_printable(" "));
        assert!(!is_printable("") && !is_printable("\r") && !is_printable("a\u{7f}"));
        assert_eq!(text_for_press(Some("a"), Mods::empty()), Some("a"));
        assert_eq!(text_for_press(Some("A"), Mods::SHIFT), Some("A"));
        assert_eq!(text_for_press(Some("a"), Mods::CTRL), None);
        assert_eq!(
            text_for_press(Some("a"), Mods::CTRL | Mods::ALT | Mods::META),
            None
        );
        assert_eq!(text_for_press(None, Mods::empty()), None);
    }
}
