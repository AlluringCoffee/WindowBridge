//! winit + wgpu picture-in-picture renderer and egui HUD, shared by both OSes.
//!
//! Embed [`Pip`] in an app's own `ApplicationHandler`; the event loop should run with
//! `ControlFlow::Wait` (plus `WaitUntil(pip.next_deadline())` while a HUD change is parked) so a
//! frozen PiP costs ~0 CPU/GPU.

mod demo;
mod hud;
mod input;
mod layout;
mod pip;
mod resize;

pub use demo::run_demo;
pub use hud::{
    HUD_MIN_INTERVAL, HudState, HudTracker, accent_rgb, contrast_ratio, over as composite_over,
    pill_text,
};
pub use input::{
    BAR_LOGICAL_PX, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_X1, BTN_X2, CLICK_SLOP_PX, CLICK_WINDOW,
    CORNER_LOGICAL_PX, EDGE_LOGICAL_PX, Fed, InputMapper, KEY_TABLE, MOVE_MIN_INTERVAL,
    PIXELS_PER_NOTCH, PxRect, RawInput, Region, ResizeZone, WheelUnit, bar_height_px,
    hid_from_name, hid_usage, is_printable, text_for_press,
};
pub use layout::{
    MAX_HEIGHT_FRACTION, MonitorRect, Placement, cascade, fit_in, fit_size, fit_window, letterbox,
    placement, placement_in_work_area,
};
pub use pip::{
    ChromeInfo, Gpu, PIP_APP_ID, Pip, PipConfig, PipError, PipResponse, all_tiles, pip_app_id,
    pip_title,
};
pub use resize::{
    FRAME_RESIZE_HOLDOFF, RESIZE_FINAL_DELAY, RESIZE_REQ_INTERVAL, ResizeTracker,
    desired_source_size, zoom_of,
};
