use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// Integer rectangle in KWin global (logical) coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// True if every component differs from `other` by at most `tol`.
    pub fn approx_eq(&self, other: &Rect, tol: i32) -> bool {
        (self.x - other.x).abs() <= tol
            && (self.y - other.y).abs() <= tol
            && (self.width - other.width).abs() <= tol
            && (self.height - other.height).abs() <= tol
    }
}

/// Identity guard: every field must match for a window to be selected, and a script acts only if
/// exactly one window matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSelector {
    pub pid: u32,
    /// Matched case-insensitively against `resourceClass` OR `desktopFileName` (the Wayland app_id).
    pub resource_class_or_app_id: String,
    /// The window caption must start with this (non-empty).
    pub caption_prefix: String,
}

impl WindowSelector {
    pub fn new(pid: u32, class: impl Into<String>, caption_prefix: impl Into<String>) -> Self {
        Self {
            pid,
            resource_class_or_app_id: class.into(),
            caption_prefix: caption_prefix.into(),
        }
    }

    /// Selectors must be fully specified: an empty field would widen the match.
    pub fn validate(&self) -> Result<()> {
        if self.pid == 0 {
            bail!("window selector: pid must be non-zero");
        }
        if self.resource_class_or_app_id.is_empty() {
            bail!("window selector: resource_class_or_app_id must be non-empty");
        }
        if self.caption_prefix.is_empty() {
            bail!("window selector: caption_prefix must be non-empty");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowRef {
    pub uuid: String,
    pub pid: u32,
    pub caption: String,
    pub resource_class: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputInfo {
    pub name: String,
    pub geometry: Rect,
    /// `clientArea(KWin.MaximizeArea, output, currentDesktop)`: excludes panels.
    pub work_area: Rect,
    pub scale: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacedWindow {
    pub uuid: String,
    /// Frame geometry read back inside the same script after the move.
    pub geometry: Rect,
    pub keep_above: bool,
}

/// Result of [`crate::KwinBridge::place_when_mapped`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MappedPlacement {
    pub uuid: String,
    pub geometry: Rect,
    pub keep_above: bool,
    /// KWin had made the new window active when it was placed.
    pub stole_focus: bool,
    /// ... and focus was handed back to the recorded previous window.
    pub handed_back: bool,
    pub prev: Option<WindowRef>,
    pub active_after: Option<WindowRef>,
}

/// A `Report` call that was not the answer to a `run_script` (e.g. from a persistent watcher).
#[derive(Debug, Clone)]
pub struct AgentEvent {
    pub kind: String,
    pub payload: serde_json::Value,
}
