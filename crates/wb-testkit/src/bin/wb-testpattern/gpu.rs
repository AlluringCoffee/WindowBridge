//! winit + wgpu backend. Windows: forced DX12 (DXGI flip-model swap chain). Linux: Vulkan | GL.
//!
//! The canvas is uploaded to a `Bgra8Unorm` texture and drawn 1:1 (top-left anchored) with a
//! fullscreen triangle. `PresentMode::Fifo`.

use std::sync::Arc;
use std::time::Instant;

use wb_testkit::fixture::{Fixture, Mode, Schedule};
use wb_testkit::inputlog::{InputLog, Mods, Record};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::PhysicalKey;
use winit::window::{Window, WindowId};

use crate::{Config, RunStats};

const SHADER: &str = r#"
@group(0) @binding(0) var tex: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fs(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let d = textureDimensions(tex);
    let c = vec2<i32>(pos.xy);
    if (c.x >= i32(d.x) || c.y >= i32(d.y)) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    return textureLoad(tex, c, 0);
}
"#;

struct Gfx {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    texture: wgpu::Texture,
}

struct App<'a> {
    cfg: &'a Config,
    fixture: Fixture,
    sched: Schedule,
    log: Option<InputLog>,
    gfx: Option<Gfx>,
    dirty: bool,
    paints: u64,
    mods: Mods,
    cursor: (f64, f64),
    error: Option<String>,
}

fn init_gfx(cfg: &Config, event_loop: &ActiveEventLoop) -> Result<Gfx, String> {
    let mut attrs = Window::default_attributes()
        .with_title(cfg.title.clone())
        .with_inner_size(PhysicalSize::new(cfg.width, cfg.height));
    if let Some((x, y)) = cfg.pos {
        attrs = attrs.with_position(PhysicalPosition::new(x, y));
    }
    let window = Arc::new(
        event_loop
            .create_window(attrs)
            .map_err(|e| format!("create window: {e}"))?,
    );
    window.set_ime_allowed(true);

    let backends = if cfg!(windows) {
        wgpu::Backends::DX12
    } else {
        wgpu::Backends::VULKAN | wgpu::Backends::GL
    };
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = backends;
    let instance = wgpu::Instance::new(desc);
    let surface = instance
        .create_surface(Arc::clone(&window))
        .map_err(|e| format!("create surface: {e}"))?;
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        compatible_surface: Some(&surface),
        ..Default::default()
    }))
    .map_err(|e| format!("no suitable GPU adapter ({backends:?}): {e}"))?;
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .map_err(|e| format!("request device: {e}"))?;

    let caps = surface.get_capabilities(&adapter);
    let format = caps
        .formats
        .iter()
        .copied()
        .find(|f| *f == wgpu::TextureFormat::Bgra8Unorm)
        .or_else(|| caps.formats.iter().copied().find(|f| !f.is_srgb()))
        .or_else(|| caps.formats.first().copied())
        .ok_or("surface reports no formats")?;
    let size = window.inner_size();
    let config = wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format,
        width: size.width.max(1),
        height: size.height.max(1),
        present_mode: wgpu::PresentMode::Fifo,
        desired_maximum_frame_latency: 2,
        alpha_mode: caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Auto),
        view_formats: vec![],
        color_space: wgpu::SurfaceColorSpace::Auto,
    };
    surface.configure(&device, &config);

    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("canvas"),
        size: wgpu::Extent3d {
            width: cfg.width,
            height: cfg.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: None,
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        }],
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &bgl,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(&view),
        }],
    });
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("blit"),
        source: wgpu::ShaderSource::Wgsl(SHADER.into()),
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(&bgl)],
        immediate_size: 0,
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("blit"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });
    Ok(Gfx {
        window,
        surface,
        device,
        queue,
        config,
        pipeline,
        bind_group,
        texture,
    })
}

fn pixel_bytes(px: &[u32]) -> &[u8] {
    // SAFETY: u32 has no padding and every byte pattern is a valid u8; the length is scaled by 4.
    unsafe { std::slice::from_raw_parts(px.as_ptr().cast::<u8>(), std::mem::size_of_val(px)) }
}

#[cfg(windows)]
fn hwnd_of(window: &Window) -> Option<u64> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get() as u64),
        _ => None,
    }
}

#[cfg(not(windows))]
fn hwnd_of(_window: &Window) -> Option<u64> {
    None
}

impl App<'_> {
    fn fail(&mut self, event_loop: &ActiveEventLoop, msg: String) {
        self.error = Some(msg);
        event_loop.exit();
    }

    fn write_log(&mut self, mut rec: Record, msg: &str) {
        if let Some(log) = self.log.as_mut() {
            rec.mods = Some(self.mods);
            rec.msg = Some(msg.into());
            rec.target = Some("winit".into());
            let _ = log.log(&rec);
        }
    }

    fn upload_and_present(&mut self) {
        let Some(g) = self.gfx.as_mut() else { return };
        if self.dirty {
            let c = &self.fixture.canvas;
            g.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &g.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                pixel_bytes(&c.pixels),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(c.width * 4),
                    rows_per_image: Some(c.height),
                },
                wgpu::Extent3d {
                    width: c.width,
                    height: c.height,
                    depth_or_array_layers: 1,
                },
            );
            self.dirty = false;
        }
        let frame = match g.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f)
            | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                g.surface.configure(&g.device, &g.config);
                g.window.request_redraw();
                return;
            }
            _ => return,
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut enc = g
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&g.pipeline);
            pass.set_bind_group(0, &g.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        g.queue.submit([enc.finish()]);
        g.window.pre_present_notify();
        g.queue.present(frame);
        self.paints += 1;
    }

    fn input_event(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x, position.y);
                let mut r = Record::new("mouse_move");
                (r.x, r.y) = (Some(position.x as i32), Some(position.y as i32));
                self.write_log(r, "CursorMoved");
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let mut r = Record::new("button");
                (r.x, r.y) = (Some(self.cursor.0 as i32), Some(self.cursor.1 as i32));
                r.button = Some(match button {
                    MouseButton::Left => "left".into(),
                    MouseButton::Right => "right".into(),
                    MouseButton::Middle => "middle".into(),
                    MouseButton::Back => "x1".into(),
                    MouseButton::Forward => "x2".into(),
                    MouseButton::Other(n) => format!("other{n}"),
                });
                r.pressed = Some(*state == ElementState::Pressed);
                self.write_log(r, "MouseInput");
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => ((x * 120.0) as i32, (y * 120.0) as i32),
                    MouseScrollDelta::PixelDelta(p) => (p.x as i32, p.y as i32),
                };
                let origin = self
                    .gfx
                    .as_ref()
                    .and_then(|g| g.window.inner_position().ok())
                    .unwrap_or_default();
                for (kind, d) in [("wheel", dy), ("hwheel", dx)] {
                    if d != 0 {
                        let mut r = Record::new(kind);
                        (r.x, r.y) = (Some(self.cursor.0 as i32), Some(self.cursor.1 as i32));
                        (r.screen_x, r.screen_y) = (
                            Some(origin.x + self.cursor.0 as i32),
                            Some(origin.y + self.cursor.1 as i32),
                        );
                        r.delta = Some(d);
                        self.write_log(r, "MouseWheel");
                    }
                }
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        physical_key,
                        text,
                        state,
                        repeat,
                        ..
                    },
                ..
            } => {
                let mut r = Record::new("key");
                r.pressed = Some(*state == ElementState::Pressed);
                r.repeat = Some(*repeat);
                r.code = Some(match physical_key {
                    PhysicalKey::Code(c) => format!("{c:?}"),
                    PhysicalKey::Unidentified(u) => format!("Unidentified({u:?})"),
                });
                r.ch = text.as_ref().map(ToString::to_string);
                self.write_log(r, "KeyboardInput");
            }
            WindowEvent::Ime(Ime::Commit(s)) => {
                let mut r = Record::new("char");
                r.ch = Some(s.clone());
                self.write_log(r, "Ime::Commit");
            }
            WindowEvent::CursorLeft { .. } => {
                self.write_log(Record::new("mouse_leave"), "CursorLeft");
            }
            WindowEvent::Focused(f) => {
                let mut r = Record::new("focus");
                r.pressed = Some(*f);
                self.write_log(r, "Focused");
            }
            _ => {}
        }
    }
}

impl ApplicationHandler for App<'_> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.is_some() {
            return;
        }
        match init_gfx(self.cfg, event_loop) {
            Ok(g) => {
                self.fixture.render();
                self.dirty = true;
                g.window.request_redraw();
                let hwnd = hwnd_of(&g.window);
                self.gfx = Some(g);
                self.cfg.emit_ready(hwnd);
                // Deadlines are anchored to the moment the window is ready.
                let t_start = Instant::now();
                self.sched = Schedule::new(
                    t_start,
                    self.cfg.mode.fps(),
                    self.cfg.mode == Mode::Caret,
                    self.cfg.exit_after,
                )
                .with_frame_limit(t_start, self.cfg.animate_for);
            }
            Err(e) => self.fail(event_loop, e),
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match &event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(g) = self.gfx.as_mut()
                    && size.width > 0
                    && size.height > 0
                {
                    g.config.width = size.width;
                    g.config.height = size.height;
                    g.surface.configure(&g.device, &g.config);
                    g.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.upload_and_present(),
            WindowEvent::ModifiersChanged(m) => {
                let s = m.state();
                self.mods = Mods {
                    ctrl: s.control_key(),
                    shift: s.shift_key(),
                    alt: s.alt_key(),
                };
            }
            _ => {}
        }
        self.input_event(&event);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.is_none() {
            return;
        }
        let due = self.sched.due(Instant::now());
        if due.frame {
            self.fixture.render();
            self.dirty = true;
        }
        if due.caret {
            self.fixture.toggle_caret();
            self.dirty = true;
        }
        if self.dirty
            && let Some(g) = &self.gfx
        {
            g.window.request_redraw();
        }
        if due.exit {
            event_loop.exit();
            return;
        }
        event_loop.set_control_flow(match self.sched.next_deadline() {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        });
    }
}

pub fn run(cfg: &Config) -> Result<RunStats, String> {
    let log = match &cfg.input_log {
        Some(p) => {
            Some(InputLog::create(p).map_err(|e| format!("input log {}: {e}", p.display()))?)
        }
        None => None,
    };
    let event_loop = EventLoop::new().map_err(|e| format!("event loop: {e}"))?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App {
        cfg,
        fixture: {
            let mut f = Fixture::new(cfg.width, cfg.height, cfg.mode, cfg.barcode);
            f.patches = cfg.patches;
            f
        },
        sched: Schedule::new(Instant::now(), None, false, None),
        log,
        gfx: None,
        dirty: false,
        paints: 0,
        mods: Mods::default(),
        cursor: (0.0, 0.0),
        error: None,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("event loop: {e}"))?;
    if let Some(e) = app.error {
        return Err(e);
    }
    Ok(RunStats {
        frames_rendered: app.fixture.frames_rendered,
        paints: app.paints,
    })
}
