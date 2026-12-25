//! Self-contained demo used by `examples/pip_demo.rs`.

use std::time::{Duration, Instant};

use wb_proto::msg::{Edge, Os};
use wb_proto::{FrameRef, TILE, tile_rect};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::WindowId;

use crate::{HudState, Pip, PipConfig, PipResponse, all_tiles};

const W: u32 = 1280;
const H: u32 = 720;

fn test_image() -> Vec<u8> {
    let mut px = vec![0u8; (W * H * 4) as usize];
    for y in 0..H {
        for x in 0..W {
            let i = ((y * W + x) * 4) as usize;
            let grid = x % TILE == 0 || y % TILE == 0;
            // BGRA
            let (b, g, r) = if grid {
                (0x40, 0x40, 0x40)
            } else {
                ((y * 255 / H) as u8, (x * 255 / W) as u8, 0x80)
            };
            px[i..i + 4].copy_from_slice(&[b, g, r, 0xFF]);
        }
    }
    px
}

fn fill_tile(px: &mut [u8], tx: u32, ty: u32, bgra: [u8; 4]) {
    let r = tile_rect(W, H, tx, ty);
    for y in r.y..r.y + r.h {
        for x in r.x..r.x + r.w {
            let i = ((y * W + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&bgra);
        }
    }
}

struct Demo {
    pip: Option<Pip>,
    mirror: Vec<u8>,
    start: Instant,
    /// Number of tile updates done so far (one per second at t = 1, 2, 3 s).
    updates: u32,
    idle: bool,
}

impl Demo {
    fn next_update(&self) -> Option<Instant> {
        (!self.idle && self.updates < 3)
            .then(|| self.start + Duration::from_secs(u64::from(self.updates) + 1))
    }

    fn end(&self) -> Instant {
        self.start + Duration::from_millis(if self.idle { 5000 } else { 3500 })
    }
}

impl ApplicationHandler for Demo {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.pip.is_some() {
            return;
        }
        let cfg = PipConfig {
            title: "Demo window".into(),
            src_w: W,
            src_h: H,
            origin_name: "PC-Tim".into(),
            process_name: "pip_demo.exe".into(),
            origin_os: Os::Windows,
            y_ratio: 0.5,
            edge: Edge::Right,
            app_id: None,
            size: None,
            physical_rect: None,
            view_only: false,
            raw_keys: false,
        };
        match Pip::new(event_loop, cfg) {
            Ok(mut pip) => {
                if let Some(f) = FrameRef::new(W, H, &self.mirror) {
                    pip.upload_tiles(&f, &all_tiles(W, H));
                }
                self.start = Instant::now();
                self.pip = Some(pip);
            }
            Err(e) => {
                eprintln!("pip_demo: {e}");
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(pip) = self.pip.as_mut() else { return };
        if pip.window_id() != id {
            return;
        }
        if pip.handle_window_event(&event) == PipResponse::Close {
            event_loop.exit();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if self.pip.is_none() {
            return;
        }
        if now >= self.end() {
            event_loop.exit();
            return;
        }
        if self.next_update().is_some_and(|t| now >= t) {
            self.updates += 1;
            let n = self.updates;
            let colours = [
                [0x20, 0x20, 0xFF, 0xFF],
                [0x20, 0xFF, 0x20, 0xFF],
                [0xFF, 0x80, 0x20, 0xFF],
            ];
            let c = colours[(n as usize - 1) % colours.len()];
            let tiles: Vec<(u16, u16)> = (0..3u16).map(|i| (2 + i + n as u16 * 3, 3)).collect();
            for &(tx, ty) in &tiles {
                fill_tile(&mut self.mirror, u32::from(tx), u32::from(ty), c);
            }
            if let (Some(pip), Some(f)) = (self.pip.as_mut(), FrameRef::new(W, H, &self.mirror)) {
                pip.upload_tiles(&f, &tiles);
                pip.set_hud(HudState {
                    state_label: format!("LIVE {n} fps"),
                    rate_text: format!("{} KB/s", n * 3),
                    view_only: None,
                });
            }
        }
        if let Some(pip) = self.pip.as_mut()
            && pip.next_deadline().is_some_and(|d| now >= d)
        {
            pip.tick();
        }
        // Sleep until the next thing that needs us; nothing else wakes the loop.
        let mut wake = self.end();
        if let Some(t) = self.next_update() {
            wake = wake.min(t);
        }
        if let Some(d) = self.pip.as_ref().and_then(Pip::next_deadline) {
            wake = wake.min(d);
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
    }
}

/// Open a PiP with a generated image. Normal mode updates a few tiles once per second for 3 s and
/// exits; `idle` mode shows the static image for 5 s (for CPU measurement). Blocks until done.
pub fn run_demo(idle: bool) -> Result<(), String> {
    let event_loop = EventLoop::new().map_err(|e| e.to_string())?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = Demo {
        pip: None,
        mirror: test_image(),
        start: Instant::now(),
        updates: 0,
        idle,
    };
    event_loop.run_app(&mut app).map_err(|e| e.to_string())
}
