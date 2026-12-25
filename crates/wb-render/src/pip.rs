//! The PiP window: winit window + wgpu surface + source texture + egui title bar. The window is
//! `title bar + picture`: the bar never covers a source pixel (`03 §5`, `01 §7`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use wb_proto::msg::{Button, Edge, InputEvent, Mods, Os};
use wb_proto::{BPP, FrameRef, tile_rect};
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::PhysicalKey;
use winit::window::{CursorIcon, ResizeDirection, Window, WindowId, WindowLevel};

use crate::hud::{
    HudState, HudTracker, PILL_ALPHA_HOVER, PILL_BG_RGB, TEXT_RGB, accent_rgb, pill_text,
};
use crate::input::{
    BAR_LOGICAL_PX, Fed, InputMapper, PxRect, RawInput, Region, ResizeZone, WheelUnit,
    bar_height_px, hid_usage,
};
use crate::layout::{MonitorRect, Placement, fit_in, fit_window, placement};
use crate::resize::ResizeTracker;

/// Resizes of the window that follow a programmatic size request (debug `pip-size`, source
/// refit) for this long are not the user's: they never produce a `ResizeRequest`.
const PROGRAMMATIC_WINDOW: Duration = Duration::from_millis(2500);

/// Geometry of the title bar and picture in window pixels (`x, y, w, h`), for status / debug.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChromeInfo {
    pub window: (u32, u32),
    pub bar: (u32, u32, u32, u32),
    pub picture: (u32, u32, u32, u32),
    pub button: Option<(u32, u32, u32, u32)>,
}

/// Everything needed to create a PiP.
#[derive(Clone, Debug)]
pub struct PipConfig {
    /// Window title of the source app; the PiP is titled `"<title> — from <origin_name>"`.
    pub title: String,
    pub src_w: u32,
    pub src_h: u32,
    /// Origin device name as shown to the user (DNS hostname, case kept).
    pub origin_name: String,
    pub process_name: String,
    /// Origin OS (selects the HUD accent colour). Addition to the plan's struct.
    pub origin_os: Os,
    /// Vertical position of the PiP centre as a fraction of monitor height.
    pub y_ratio: f32,
    /// Monitor edge to dock against (`Left` -> left, anything else -> right).
    pub edge: Edge,
    /// Wayland `app_id` / X11 class (Linux viewer: [`pip_app_id`] of the lease, so KWin scripts
    /// can identify exactly this PiP). Ignored on Windows.
    pub app_id: Option<String>,
    /// Inner size in logical pixels chosen by the host (Linux: fitted to the KWin work area; the
    /// position is then applied by the KWin bridge). `None`: fit to the winit monitor.
    pub size: Option<(u32, u32)>,
    /// Exact `(x, y, w, h)` in physical pixels chosen by the host (Linux X11: fitted to the RandR
    /// + `_NET_WORKAREA` output and cascaded). Overrides `size` when set.
    pub physical_rect: Option<(i32, i32, u32, u32)>,
    /// The lease is view-only (`SpawnFlags::VIEW_ONLY`): no input is forwarded and the whole
    /// picture drags the PiP.
    pub view_only: bool,
    /// The lease has `SpawnFlags::RAW_KEYS`: keys are sent as real key down/up, not text.
    pub raw_keys: bool,
}

/// Graphics objects that outlive single PiPs: create once at viewer start so a teleport only pays
/// for a window and a surface (`docs/plans/M4.md`, <= 300 ms budget).
pub struct Gpu {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
}

impl Gpu {
    /// Backends used for the PiP: DX12 on Windows, Vulkan (GL fallback) elsewhere.
    pub fn backends() -> wgpu::Backends {
        if cfg!(windows) {
            wgpu::Backends::DX12
        } else {
            wgpu::Backends::VULKAN | wgpu::Backends::GL
        }
    }

    fn instance() -> wgpu::Instance {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = Self::backends();
        wgpu::Instance::new(desc)
    }

    fn open(
        instance: wgpu::Instance,
        surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Gpu, PipError> {
        let power_preference = if std::env::var("WB_GPU_PREF")
            .ok()
            .is_some_and(|v| v.eq_ignore_ascii_case("high"))
        {
            wgpu::PowerPreference::HighPerformance
        } else {
            wgpu::PowerPreference::LowPower
        };
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: surface,
            power_preference,
            ..Default::default()
        }))
        .map_err(|e| {
            PipError::Gfx(format!(
                "no suitable GPU adapter ({:?}): {e}",
                Self::backends()
            ))
        })?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .map_err(|e| PipError::Gfx(format!("request device: {e}")))?;
        Ok(Gpu {
            instance,
            adapter,
            device,
            queue,
        })
    }

    /// Instance + adapter + device without a window (the surface is checked per PiP).
    pub fn new() -> Result<Gpu, PipError> {
        Self::open(Self::instance(), None)
    }

    /// Adapter description for logs.
    pub fn adapter_name(&self) -> String {
        let i = self.adapter.get_info();
        format!("{} ({:?})", i.name, i.backend)
    }
}

/// What the embedding app must do after [`Pip::handle_window_event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipResponse {
    /// Nothing for the app to do.
    None,
    /// The user asked to close the PiP (close button / Alt-F4): end the lease, drop the `Pip`.
    Close,
    /// A `RedrawRequested` was rendered; the instant is right after `present` (latency sampling).
    Presented(Instant),
}

#[derive(Debug, thiserror::Error)]
pub enum PipError {
    #[error("create window: {0}")]
    Window(String),
    #[error("graphics init: {0}")]
    Gfx(String),
}

const SHADER: &str = r#"
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VOut {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: VOut;
    o.pos = vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2<f32>(p.x, 1.0 - p.y);
    return o;
}

@fragment
fn fs(in: VOut) -> @location(0) vec4<f32> {
    return vec4<f32>(textureSample(tex, samp, in.uv).rgb, 1.0);
}
"#;

/// BT.709 NV12 -> RGB (same maths as `wb_codec::video::nv12_to_rgb`), in 0..255 units. The
/// params uniform is `x` = 1.0 for full range, `y` = 1.0 when the target is sRGB (the target
/// re-encodes, so the gamma-space result is converted to linear first).
const NV12_SHADER: &str = r#"
@group(0) @binding(0) var ytex: texture_2d<f32>;
@group(0) @binding(1) var uvtex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> params: vec4<f32>;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VOut {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var o: VOut;
    o.pos = vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2<f32>(p.x, 1.0 - p.y);
    return o;
}

fn nv12_rgb(y: f32, u: f32, v: f32, full: bool) -> vec3<f32> {
    var yf = y;
    var cb = u - 128.0;
    var cr = v - 128.0;
    if (!full) {
        yf = (y - 16.0) * (255.0 / 219.0);
        cb = (u - 128.0) * (255.0 / 224.0);
        cr = (v - 128.0) * (255.0 / 224.0);
    }
    let r = yf + 1.5748 * cr;
    let g = yf - 0.187324 * cb - 0.468124 * cr;
    let b = yf + 1.8556 * cb;
    return clamp(floor(vec3<f32>(r, g, b) + 0.5), vec3<f32>(0.0), vec3<f32>(255.0));
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let lo = c / 12.92;
    let hi = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, lo, c <= vec3<f32>(0.04045));
}

@fragment
fn fs_nv12(in: VOut) -> @location(0) vec4<f32> {
    let y = textureSample(ytex, samp, in.uv).r * 255.0;
    let c = textureSample(uvtex, samp, in.uv).rg * 255.0;
    var rgb = nv12_rgb(y, c.x, c.y, params.x > 0.5) / 255.0;
    if (params.y > 0.5) {
        rgb = srgb_to_linear(rgb);
    }
    return vec4<f32>(rgb, 1.0);
}
"#;

fn nv12_params_bytes(full_range: bool, srgb_target: bool) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0..4].copy_from_slice(&f32::from(full_range).to_le_bytes());
    b[4..8].copy_from_slice(&f32::from(srgb_target).to_le_bytes());
    b
}

struct VideoTex {
    y_tex: wgpu::Texture,
    uv_tex: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    w: u32,
    h: u32,
    chroma_444: bool,
}

struct SourceTex {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    w: u32,
    h: u32,
}

/// A live PiP window. Embed it in your own `ApplicationHandler`: create it in `resumed`, route
/// this window's events to [`Pip::handle_window_event`], and wake on [`Pip::next_deadline`].
pub struct Pip {
    window: Arc<Window>,
    /// Keeps the instance/adapter alive for the surface (shared when pre-created).
    _gpu: Arc<Gpu>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bgl: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    tex_format: wgpu::TextureFormat,
    src: SourceTex,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    origin_name: String,
    process_name: String,
    accent: egui::Color32,
    hud: HudTracker,
    /// Greyed out after a connection loss (`03 §4`): dim overlay, no more content updates.
    dimmed: bool,
    /// The PiP window has keyboard focus.
    focused: bool,
    /// Last cursor position in physical pixels (from `CursorMoved`).
    cursor: Option<PhysicalPosition<f64>>,
    /// Return button look currently on screen (redraw only when it changes).
    btn_hover: bool,
    btn_pressed: bool,
    cursor_icon: CursorIcon,
    /// User-resize semantics: zoom, throttled requests, hold-off for `Frame::Resize`.
    resize: ResizeTracker,
    /// Window resizes before this instant are ours (programmatic), not the user's.
    programmatic_until: Option<Instant>,
    /// Newest `ResizeRequest` size due (taken by [`Pip::take_resize_request`]).
    resize_out: Option<(u32, u32)>,
    monitor: Option<MonitorRect>,
    y_ratio: f32,
    edge: Edge,
    /// Host-chosen size: no self-placement on source resize (the host re-places).
    host_sized: bool,
    /// The title bar's Return button was clicked (taken by [`Pip::take_return_click`]).
    return_clicked: bool,
    /// Creation time per stage (cumulative ms), for logs/evidence.
    stages: Vec<(&'static str, f64)>,
    /// PiP pixel -> source pixel mapping and the Text/Key rule (`02 §2`, `§4`).
    mapper: InputMapper,
    /// Wire events produced since the last [`Pip::take_input`].
    input_q: Vec<InputEvent>,
    /// Current keyboard modifiers (winit `ModifiersChanged`).
    mods: Mods,
    /// NV12 video path (M7 motion mode): pipeline, layout, `vec4` params (x = full range,
    /// y = sRGB target), and the plane textures once a picture was uploaded.
    nv12_pipeline: wgpu::RenderPipeline,
    nv12_bgl: wgpu::BindGroupLayout,
    nv12_params: wgpu::Buffer,
    video: Option<VideoTex>,
    /// The picture shows `video` instead of the mirror texture.
    show_video: bool,
    video_warned: bool,
}

fn monitor_rect(event_loop: &ActiveEventLoop) -> Option<MonitorRect> {
    let m = event_loop
        .primary_monitor()
        .or_else(|| event_loop.available_monitors().next())?;
    let (pos, size) = (m.position(), m.size());
    Some(MonitorRect {
        x: pos.x,
        y: pos.y,
        w: size.width,
        h: size.height,
    })
}

fn monitor_scale(event_loop: &ActiveEventLoop) -> f64 {
    event_loop
        .primary_monitor()
        .or_else(|| event_loop.available_monitors().next())
        .map_or(1.0, |m| m.scale_factor())
}

fn make_source(
    device: &wgpu::Device,
    bgl: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    format: wgpu::TextureFormat,
    w: u32,
    h: u32,
) -> SourceTex {
    let (w, h) = (w.max(1), h.max(1));
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("pip-source"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("pip-source"),
        layout: bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    SourceTex {
        texture,
        bind_group,
        w,
        h,
    }
}

/// The PiP window title: `"<title> — from <origin>"` (`03 §5`).
pub fn pip_title(title: &str, origin_name: &str) -> String {
    format!("{title} \u{2014} from {origin_name}")
}

/// Common prefix of every PiP's Wayland app id / X11 class.
pub const PIP_APP_ID: &str = "io.windowbridge.pip";

/// The Wayland `app_id` of one lease's PiP: [`PIP_APP_ID`] + `.lease_<16 hex digits>` (M7).
///
/// Unique per lease, so the KWin bridge selects exactly this PiP even when several PiPs carry
/// the same caption (two windows titled "New Tab" from one origin), and the return shortcut
/// identifies the focused PiP without comparing titles. Not shown to the user (KWin uses it as
/// `resourceClass`/`desktopFileName`; there is no `.desktop` file for either form).
pub fn pip_app_id(lease_id: u64) -> String {
    format!("{PIP_APP_ID}.lease_{lease_id:016x}")
}

impl Pip {
    /// Create a PiP with its own instance/adapter/device (slow path; see [`Pip::new_with`]).
    pub fn new(event_loop: &ActiveEventLoop, cfg: PipConfig) -> Result<Pip, PipError> {
        Self::new_with(event_loop, cfg, None)
    }

    /// Create a PiP, reusing a pre-created [`Gpu`] when given (only the window and surface are
    /// new then).
    pub fn new_with(
        event_loop: &ActiveEventLoop,
        cfg: PipConfig,
        gpu: Option<&Arc<Gpu>>,
    ) -> Result<Pip, PipError> {
        let t0 = Instant::now();
        let mut stages: Vec<(&'static str, f64)> = Vec::new();
        let mut lap = |name: &'static str| {
            stages.push((name, t0.elapsed().as_secs_f64() * 1e3));
        };
        let monitor = monitor_rect(event_loop);
        let host_sized = cfg.size.is_some() || cfg.physical_rect.is_some();
        let mut attrs = Window::default_attributes()
            .with_title(pip_title(&cfg.title, &cfg.origin_name))
            .with_decorations(false)
            .with_resizable(true)
            .with_window_level(WindowLevel::AlwaysOnTop)
            // Never steal focus: a focus change on the origin would repaint the captured window.
            .with_active(false);
        match (cfg.physical_rect, cfg.size, monitor) {
            (Some((x, y, w, h)), _, _) => {
                attrs = attrs
                    .with_inner_size(PhysicalSize::new(w, h))
                    .with_position(PhysicalPosition::new(x, y));
            }
            (None, Some((w, h)), _) => attrs = attrs.with_inner_size(LogicalSize::new(w, h)),
            (None, None, Some(m)) => {
                let bar = bar_height_px(monitor_scale(event_loop));
                let p = placement(m, (cfg.src_w, cfg.src_h), cfg.y_ratio, cfg.edge, bar);
                attrs = attrs
                    .with_inner_size(PhysicalSize::new(p.w, p.h))
                    .with_position(PhysicalPosition::new(p.x, p.y));
            }
            (None, None, None) => {
                let (w, h) = fit_window(cfg.src_w, cfg.src_h, 1920, 1080, BAR_LOGICAL_PX as u32);
                attrs = attrs.with_inner_size(PhysicalSize::new(w, h));
            }
        }
        // Keep the bar and a sliver of picture: never a degenerate window.
        attrs = attrs.with_min_inner_size(LogicalSize::new(120.0, BAR_LOGICAL_PX + 60.0));
        #[cfg(target_os = "linux")]
        if let Some(id) = &cfg.app_id {
            use winit::platform::wayland::WindowAttributesExtWayland;
            use winit::platform::x11::WindowAttributesExtX11;
            attrs = WindowAttributesExtWayland::with_name(attrs, id.clone(), "");
            attrs = WindowAttributesExtX11::with_name(attrs, id.clone(), PIP_APP_ID);
        }
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .map_err(|e| PipError::Window(e.to_string()))?,
        );

        lap("window");
        let (gpu, surface) = match gpu {
            Some(g) => {
                let surface = g
                    .instance
                    .create_surface(Arc::clone(&window))
                    .map_err(|e| PipError::Gfx(format!("create surface: {e}")))?;
                if !g.adapter.is_surface_supported(&surface) {
                    return Err(PipError::Gfx(
                        "pre-created adapter cannot present to this surface".into(),
                    ));
                }
                (Arc::clone(g), surface)
            }
            None => {
                let instance = Gpu::instance();
                let surface = instance
                    .create_surface(Arc::clone(&window))
                    .map_err(|e| PipError::Gfx(format!("create surface: {e}")))?;
                let g = Gpu::open(instance, Some(&surface))?;
                (Arc::new(g), surface)
            }
        };
        let (adapter, device, queue) = (&gpu.adapter, gpu.device.clone(), gpu.queue.clone());

        lap("surface");
        let caps = surface.get_capabilities(adapter);
        // Non-sRGB surface + non-sRGB texture: bytes pass through unchanged (egui also wants a
        // gamma-space target). Fall back to an sRGB pair only if nothing else exists.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| *f == wgpu::TextureFormat::Bgra8Unorm)
            .or_else(|| caps.formats.iter().copied().find(|f| !f.is_srgb()))
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| PipError::Gfx("surface reports no formats".into()))?;
        let tex_format = if format.is_srgb() {
            wgpu::TextureFormat::Bgra8UnormSrgb
        } else {
            wgpu::TextureFormat::Bgra8Unorm
        };
        let present_mode = [wgpu::PresentMode::Mailbox, wgpu::PresentMode::Immediate]
            .into_iter()
            .find(|m| caps.present_modes.contains(m))
            .unwrap_or(wgpu::PresentMode::Fifo);
        let alpha_mode = if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
            wgpu::CompositeAlphaMode::Opaque
        } else {
            caps.alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto)
        };
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            desired_maximum_frame_latency: 1,
            alpha_mode,
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &config);
        lap("configure");

        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pip-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("pip-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("pip-blit"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pip-blit"),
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
        let nv12_params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pip-nv12-params"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(
            &nv12_params,
            0,
            &nv12_params_bytes(false, tex_format.is_srgb()),
        );
        let float_tex = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let nv12_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pip-nv12-bgl"),
            entries: &[
                float_tex(0),
                float_tex(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let nv12_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("pip-nv12"),
            source: wgpu::ShaderSource::Wgsl(NV12_SHADER.into()),
        });
        let nv12_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&nv12_bgl)],
            immediate_size: 0,
        });
        let nv12_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pip-nv12"),
            layout: Some(&nv12_layout),
            vertex: wgpu::VertexState {
                module: &nv12_shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &nv12_shader,
                entry_point: Some("fs_nv12"),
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
        lap("pipeline");
        let src = make_source(&device, &bgl, &sampler, tex_format, cfg.src_w, cfg.src_h);

        let egui_ctx = egui::Context::default();
        egui_ctx.set_visuals(egui::Visuals::dark());
        // No animations: nothing may keep asking for repaints while idle.
        egui_ctx.global_style_mut(|s| s.animation_time = 0.0);
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(device.limits().max_texture_dimension_2d as usize),
        );
        let egui_renderer = egui_wgpu::Renderer::new(
            &device,
            format,
            egui_wgpu::RendererOptions {
                dithering: false,
                ..Default::default()
            },
        );

        lap("egui");
        let [r, g, b] = accent_rgb(cfg.origin_os);
        let mut pip = Pip {
            window,
            _gpu: gpu,
            surface,
            device,
            queue,
            config,
            pipeline,
            bgl,
            sampler,
            tex_format,
            src,
            egui_ctx,
            egui_state,
            egui_renderer,
            origin_name: cfg.origin_name,
            process_name: cfg.process_name,
            accent: egui::Color32::from_rgb(r, g, b),
            hud: HudTracker::new(HudState {
                state_label: "FROZEN".into(),
                rate_text: "0 KB/s".into(),
                view_only: None,
            }),
            dimmed: false,
            focused: false,
            cursor: None,
            btn_hover: false,
            btn_pressed: false,
            cursor_icon: CursorIcon::Default,
            resize: ResizeTracker::default(),
            programmatic_until: None,
            resize_out: None,
            monitor,
            y_ratio: cfg.y_ratio,
            edge: cfg.edge,
            host_sized,
            return_clicked: false,
            stages,
            mapper: InputMapper::new((1, 1), (1, 1)),
            input_q: Vec::new(),
            mods: Mods::empty(),
            nv12_pipeline,
            nv12_bgl,
            nv12_params,
            video: None,
            show_video: false,
            video_warned: false,
        };
        pip.mapper.set_view_only(cfg.view_only);
        pip.mapper.set_raw_keys(cfg.raw_keys);
        let label_chars = format!("\u{21A9} Return to {}", pip.origin_name)
            .chars()
            .count();
        pip.mapper.set_return_chars(label_chars as u32);
        pip.sync_mapper();
        // Needed for `Ime::Commit` (CJK, compose); plain typing keeps arriving as key events.
        pip.window.set_ime_allowed(true);
        pip.window.request_redraw();
        Ok(pip)
    }

    pub fn window_id(&self) -> WindowId {
        self.window.id()
    }

    /// Underlying X11 window ID when running on an X11 display (`None` on Wayland / Windows).
    #[allow(clippy::useless_conversion)] // `c_ulong` is `u64` on LP64 Linux and `u32` on LLP64 Windows.
    pub fn x11_window(&self) -> Option<u32> {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match self.window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Xlib(h) => u32::try_from(h.window).ok(),
            RawWindowHandle::Xcb(h) => Some(h.window.get()),
            _ => None,
        }
    }

    /// Underlying Win32 `HWND` when running on Windows (`None` on Linux).
    pub fn win32_hwnd(&self) -> Option<u64> {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match self.window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get() as usize as u64),
            _ => None,
        }
    }

    /// Cumulative creation time (ms) after each stage of [`Pip::new_with`].
    pub fn creation_stages(&self) -> &[(&'static str, f64)] {
        &self.stages
    }

    /// The window title (`"<title> — from <origin>"`).
    pub fn title(&self) -> String {
        self.window.title()
    }

    /// The badge text currently on screen (`⚡ <origin> • <process> | <state> · <rate>`).
    pub fn badge_text(&self) -> String {
        pill_text(&self.origin_name, &self.process_name, self.hud.shown())
    }

    /// `true` once after the user clicked the hover row's Return button (`03 §5`): the host ends
    /// the lease with `LeaseEnd { UserReturn }`.
    pub fn take_return_click(&mut self) -> bool {
        std::mem::take(&mut self.return_clicked)
    }

    /// Source texture size in pixels.
    pub fn source_size(&self) -> (u32, u32) {
        (self.src.w, self.src.h)
    }

    /// Upload the given tiles from the CPU mirror (`queue.write_texture` per tile) and schedule a
    /// redraw. If the mirror size differs from the texture, the texture is recreated and the whole
    /// mirror is uploaded.
    pub fn upload_tiles(&mut self, mirror: &FrameRef, tiles: &[(u16, u16)]) {
        if mirror.width != self.src.w || mirror.height != self.src.h {
            self.resize_source(mirror.width, mirror.height);
            self.upload_full(mirror);
            return;
        }
        if tiles.is_empty() {
            return;
        }
        for &(tx, ty) in tiles {
            let r = tile_rect(mirror.width, mirror.height, u32::from(tx), u32::from(ty));
            if r.is_empty() {
                continue;
            }
            let start = r.y as usize * mirror.stride() + r.x as usize * BPP;
            self.write_rect(mirror, start, r.x, r.y, r.w, r.h);
        }
        self.window.request_redraw();
    }

    fn upload_full(&mut self, mirror: &FrameRef) {
        self.write_rect(mirror, 0, 0, 0, mirror.width, mirror.height);
        self.window.request_redraw();
    }

    fn write_rect(&self, mirror: &FrameRef, start: usize, x: u32, y: u32, w: u32, h: u32) {
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.src.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            &mirror.data[start..],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(mirror.stride() as u32),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
    }

    /// Upload every tile of the mirror (e.g. the first batch).
    pub fn upload_all(&mut self, mirror: &FrameRef) {
        if mirror.width != self.src.w || mirror.height != self.src.h {
            self.resize_source(mirror.width, mirror.height);
        }
        self.upload_full(mirror);
    }

    /// The source window changed size: recreate the texture (contents are undefined until the
    /// caller uploads all tiles) and, unless the user is resizing the PiP right now (or just did),
    /// re-fit the PiP window to the new aspect ratio.
    pub fn resize_source(&mut self, w: u32, h: u32) {
        let (w, h) = (w.max(1), h.max(1));
        if (w, h) == (self.src.w, self.src.h) {
            return;
        }
        self.mapper.set_source_size(w, h);
        self.src = make_source(
            &self.device,
            &self.bgl,
            &self.sampler,
            self.tex_format,
            w,
            h,
        );
        let now = Instant::now();
        if self.resize.holding_off(now) {
            // The origin answered the user's resize: the window stays as the user left it and the
            // picture simply re-letterboxes.
            self.window.request_redraw();
            return;
        }
        let bar = self.bar_px();
        let fit = match self.monitor {
            // The host chose the size (Linux: KWin work area) and re-places the window itself:
            // keep the current height budget, follow the new aspect ratio.
            _ if self.host_sized => {
                let s = self.window.inner_size();
                let (pw, ph) = fit_in(w, h, u32::MAX / 2, s.height.saturating_sub(bar));
                (pw, ph + bar)
            }
            Some(m) => {
                let Placement { x, y, w, h } = placement(m, (w, h), self.y_ratio, self.edge, bar);
                self.window.set_outer_position(PhysicalPosition::new(x, y));
                (w, h)
            }
            None => fit_window(w, h, 1920, 1080, bar),
        };
        self.programmatic_until = Some(now + PROGRAMMATIC_WINDOW);
        // A `Resized` event follows and reconfigures the surface.
        let _ = self
            .window
            .request_inner_size(PhysicalSize::new(fit.0, fit.1));
        self.window.request_redraw();
    }

    /// Upload one decoded NV12 picture (BT.709; `full_range` false = limited 16-235) and show it in
    /// the picture rect (same letterbox as the mirror) from the next render on. `y` has `height`
    /// rows of `y_stride` bytes (>= width); `uv` has `height / 2` rows of `uv_stride` bytes
    /// (interleaved Cb,Cr; >= width rounded up to even). The Y (R8Unorm) and CbCr (Rg8Unorm,
    /// (width+1)/2 x (height+1)/2) textures are recreated only when the size changes. Requests a redraw.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_video(
        &mut self,
        width: u32,
        height: u32,
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
        full_range: bool,
    ) {
        self.upload_video_with_chroma(width, height, y, y_stride, uv, uv_stride, full_range, false);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upload_video_with_chroma(
        &mut self,
        width: u32,
        height: u32,
        y: &[u8],
        y_stride: usize,
        uv: &[u8],
        uv_stride: usize,
        full_range: bool,
        chroma_444: bool,
    ) {
        let (w, h) = (width as usize, height as usize);
        let (cw, ch) = if chroma_444 {
            (w, h)
        } else {
            (w.div_ceil(2), h.div_ceil(2))
        };
        let ok = w > 0
            && h > 0
            && y_stride >= w
            && uv_stride >= cw * 2
            && y.len() >= y_stride * (h - 1) + w
            && uv.len() >= uv_stride * (ch - 1) + cw * 2
            && u32::try_from(y_stride).is_ok()
            && u32::try_from(uv_stride).is_ok();
        if !ok {
            if !self.video_warned {
                self.video_warned = true;
                tracing::warn!(
                    width,
                    height,
                    y_stride,
                    uv_stride,
                    y_len = y.len(),
                    uv_len = uv.len(),
                    "upload_video: invalid NV12 planes, ignored"
                );
            }
            return;
        }
        if self
            .video
            .as_ref()
            .is_none_or(|v| (v.w, v.h, v.chroma_444) != (width, height, chroma_444))
        {
            self.video = Some(self.make_video(width, height, chroma_444));
        }
        let Some(v) = self.video.as_ref() else {
            return;
        };
        let extent = |w: u32, h: u32| wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        };
        let plane = |tex: &wgpu::Texture, data: &[u8], stride: usize, rows: usize, size| {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride as u32),
                    rows_per_image: Some(rows as u32),
                },
                size,
            );
        };
        plane(&v.y_tex, y, y_stride, h, extent(width, height));
        plane(&v.uv_tex, uv, uv_stride, ch, extent(cw as u32, ch as u32));
        self.queue.write_buffer(
            &self.nv12_params,
            0,
            &nv12_params_bytes(full_range, self.tex_format.is_srgb()),
        );
        self.show_video = true;
        self.window.request_redraw();
    }

    fn make_video(&self, width: u32, height: u32, chroma_444: bool) -> VideoTex {
        let tex = |label, format, w: u32, h: u32| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let y_tex = tex("pip-video-y", wgpu::TextureFormat::R8Unorm, width, height);
        let (uv_w, uv_h) = if chroma_444 {
            (width, height)
        } else {
            (width.div_ceil(2), height.div_ceil(2))
        };
        let uv_tex = tex("pip-video-uv", wgpu::TextureFormat::Rg8Unorm, uv_w, uv_h);
        let yv = y_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let uvv = uv_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("pip-video"),
            layout: &self.nv12_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&yv),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&uvv),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.nv12_params.as_entire_binding(),
                },
            ],
        });
        VideoTex {
            y_tex,
            uv_tex,
            bind_group,
            w: width,
            h: height,
            chroma_444,
        }
    }

    /// Show the mirror (tile) texture again from the next render on (no-op if already). Requests a redraw.
    pub fn show_mirror(&mut self) {
        if self.show_video {
            self.show_video = false;
            self.window.request_redraw();
        }
    }

    /// True while the picture shows video (after `upload_video`, until `show_mirror`).
    pub fn showing_video(&self) -> bool {
        self.show_video
    }

    /// Update the HUD text. Repaints only if the text actually changed (and at most 2 Hz: a change
    /// inside the limit is parked until [`Pip::tick`]).
    pub fn set_hud(&mut self, hud: HudState) {
        if self.hud.set(Instant::now(), hud) {
            self.window.request_redraw();
        }
    }

    /// The connection to the origin was lost: freeze the picture, grey it out and show the
    /// `DISCONNECTED` badge immediately (not rate limited). Irreversible for this `Pip`; the app
    /// closes it shortly after (`03 §4`: 2 s after detection).
    pub fn set_disconnected(&mut self) {
        self.dimmed = true;
        let view_only = self.hud.shown().view_only.clone();
        self.hud.force(
            Instant::now(),
            HudState {
                state_label: "DISCONNECTED".into(),
                rate_text: "0 KB/s".into(),
                view_only,
            },
        );
        self.window.request_redraw();
    }

    /// Has [`Pip::set_disconnected`] been called?
    pub fn is_disconnected(&self) -> bool {
        self.dimmed
    }

    /// When the app should wake to apply a parked HUD change; `None` while nothing is waiting.
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.hud.deadline(),
            self.mapper.deadline(),
            self.resize.deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Call when [`Pip::next_deadline`] has passed (e.g. from `about_to_wait`).
    pub fn tick(&mut self) {
        let now = Instant::now();
        if self.hud.poll(now) {
            self.window.request_redraw();
        }
        let parked = self.mapper.tick(now);
        self.input_q.extend(parked);
        self.poll_resize(now);
    }

    /// Move a due `ResizeRequest` size to the outbox (dropped for view-only leases and after a
    /// connection loss: the picture just scales).
    fn poll_resize(&mut self, now: Instant) {
        if let Some(r) = self.resize.poll(now)
            && !self.mapper.view_only()
            && !self.dimmed
        {
            self.resize_out = Some(r);
        }
    }

    /// A `ResizeRequest` is due: the desired source capture size in source pixels, at most every
    /// 50 ms during a user resize plus a final one 150 ms after the last resize event.
    pub fn take_resize_request(&mut self) -> Option<(u32, u32)> {
        self.resize_out.take()
    }

    /// Is a user resize still in flight (events seen, final request not yet sent)?
    pub fn resize_in_progress(&self) -> bool {
        self.resize.active() || self.resize_out.is_some()
    }

    /// The window is about to be resized by us (debug `pip-size`, host placement): resizes of the
    /// next moments are not the user's and never produce a `ResizeRequest`.
    pub fn expect_programmatic_resize(&mut self) {
        self.programmatic_until = Some(Instant::now() + PROGRAMMATIC_WINDOW);
    }

    /// The window is about to be resized as if by the user (debug `pip-resize`): the resulting
    /// resize events take the interactive path (constant zoom, throttled `ResizeRequest`s).
    pub fn begin_user_resize(&mut self) {
        self.programmatic_until = None;
        self.resize.arm(Instant::now());
    }

    /// Route a `WindowEvent` for this window here.
    pub fn handle_window_event(&mut self, event: &WindowEvent) -> PipResponse {
        // egui needs the events for its input state; its repaint requests are deliberately ignored
        // (cursor movement over a frozen PiP must cost nothing).
        let _ = self.egui_state.on_window_event(&self.window, event);
        match event {
            WindowEvent::CloseRequested => return PipResponse::Close,
            WindowEvent::Resized(size) => {
                let now = Instant::now();
                let prev = self.picture_size();
                self.reconfigure(size.width, size.height);
                let cur = self.picture_size();
                let ours = self.programmatic_until.is_some_and(|t| now < t);
                if !ours && prev != cur {
                    self.resize
                        .on_resized(now, prev, cur, (self.src.w, self.src.h));
                    self.poll_resize(now);
                }
                self.window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => self.window.request_redraw(),
            WindowEvent::CursorEntered { .. } => tracing::info!("PiP: CursorEntered"),
            WindowEvent::CursorLeft { .. } => {
                tracing::info!("PiP: CursorLeft");
                self.route(RawInput::Leave);
            }
            WindowEvent::Focused(f) => {
                tracing::info!(focused = *f, "PiP: Focused");
                if !*f {
                    // Nothing may stay pressed on the origin.
                    let ev = self.mapper.release_all();
                    self.input_q.extend(ev);
                }
                if self.focused != *f {
                    self.focused = *f;
                    self.window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Some(*position);
                self.route(RawInput::Move {
                    px: position.x,
                    py: position.y,
                });
            }
            WindowEvent::MouseInput { state, button, .. } => {
                tracing::info!(?button, ?state, cursor = ?self.cursor, "PiP: MouseInput");
                if let Some(b) = map_button(*button) {
                    let fed = self.route(RawInput::Button {
                        button: b,
                        pressed: *state == ElementState::Pressed,
                    });
                    if fed.drag
                        && let Err(e) = self.window.drag_window()
                    {
                        tracing::info!("PiP: drag_window failed: {e}");
                    }
                    if let Some(z) = fed.resize {
                        self.resize.arm(Instant::now());
                        if let Err(e) = self.window.drag_resize_window(resize_direction(z)) {
                            tracing::info!("PiP: drag_resize_window failed: {e}");
                        }
                    }
                }
                // egui sees a click only in a frame: render on press and release.
                self.window.request_redraw();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let raw = match *delta {
                    MouseScrollDelta::LineDelta(x, y) => RawInput::Wheel {
                        dx: f64::from(x),
                        dy: f64::from(y),
                        unit: WheelUnit::Line,
                    },
                    MouseScrollDelta::PixelDelta(p) => RawInput::Wheel {
                        dx: p.x,
                        dy: p.y,
                        unit: WheelUnit::Pixel,
                    },
                };
                self.route(raw);
            }
            WindowEvent::ModifiersChanged(m) => {
                let st = m.state();
                let mut mods = Mods::empty();
                mods.set(Mods::SHIFT, st.shift_key());
                mods.set(Mods::CTRL, st.control_key());
                mods.set(Mods::ALT, st.alt_key());
                mods.set(Mods::META, st.super_key());
                self.mods = mods;
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                // Keys go to the origin only while the PiP has keyboard focus. Values are never
                // logged (`05` security rule).
                if self.focused && !*is_synthetic {
                    let hid = match event.physical_key {
                        PhysicalKey::Code(c) => hid_usage(c),
                        PhysicalKey::Unidentified(_) => None,
                    };
                    self.route(RawInput::Key {
                        hid,
                        pressed: event.state == ElementState::Pressed,
                        repeat: event.repeat,
                        text: event.text.as_ref().map(|t| t.to_string()),
                        mods: self.mods,
                    });
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if self.focused {
                    self.route(RawInput::ImeCommit(text.clone()));
                }
            }
            WindowEvent::RedrawRequested => {
                if let Some(t) = self.render() {
                    return PipResponse::Presented(t);
                }
            }
            _ => {}
        }
        PipResponse::None
    }

    /// Title bar height in physical pixels at the window's scale factor.
    fn bar_px(&self) -> u32 {
        bar_height_px(self.window.scale_factor())
    }

    /// Size of the picture area (window minus title bar) in physical pixels.
    fn picture_size(&self) -> (u32, u32) {
        let bar = self.bar_px().min(self.config.height.saturating_sub(1));
        (self.config.width, self.config.height - bar)
    }

    /// Refresh the mapper's view of the window: size, source size, title bar (physical px).
    fn sync_mapper(&mut self) {
        self.mapper
            .set_pip_size(self.config.width, self.config.height);
        self.mapper.set_source_size(self.src.w, self.src.h);
        let sf = self.window.scale_factor();
        self.mapper.set_chrome(bar_height_px(sf), sf);
    }

    /// Hover/pressed look of the Return button and the cursor shape follow the mapper's cursor.
    fn refresh_ui(&mut self) {
        let region = self.mapper.hover_region();
        let hover = region == Some(Region::ReturnButton) && !self.dimmed;
        let pressed = hover && self.mapper.button_pressed();
        if (hover, pressed) != (self.btn_hover, self.btn_pressed) {
            self.btn_hover = hover;
            self.btn_pressed = pressed;
            self.window.request_redraw();
        }
        let icon = match region {
            Some(Region::Resize(z)) => cursor_for(z),
            _ => CursorIcon::Default,
        };
        if icon != self.cursor_icon {
            self.cursor_icon = icon;
            self.window.set_cursor(icon);
        }
    }

    /// One event through the mapper; resulting wire events are queued for [`Pip::take_input`].
    fn route(&mut self, raw: RawInput) -> Fed {
        self.sync_mapper();
        let fed = self.mapper.feed(raw, Instant::now());
        self.input_q.extend(fed.events.iter().cloned());
        if fed.return_click && !self.dimmed {
            tracing::info!("PiP: title bar Return clicked");
            self.return_clicked = true;
        }
        self.refresh_ui();
        fed
    }

    /// Bar, picture and Return button rectangles in window pixels.
    pub fn chrome_info(&mut self) -> ChromeInfo {
        self.sync_mapper();
        let r = |p: PxRect| {
            (
                p.x0 as u32,
                p.y0 as u32,
                (p.x1 - p.x0) as u32,
                (p.y1 - p.y0) as u32,
            )
        };
        ChromeInfo {
            window: (self.config.width, self.config.height),
            bar: r(self.mapper.bar_rect()),
            picture: self.mapper.picture_rect(),
            button: self.mapper.return_button_rect().map(r),
        }
    }

    /// Debug/test hook (`windowbridge input`): feed a synthetic PiP-window-pixel event through exactly
    /// the mapper and queue the real events use. Returns what it produced; a drag request is
    /// reported in [`Fed::drag`] / [`Fed::resize`] but never started (no compositor drag from a
    /// synthetic press); a Return click does set [`Pip::take_return_click`].
    pub fn inject(&mut self, raw: RawInput) -> Fed {
        self.route(raw)
    }

    /// Wire events produced since the last call (pointer, wheel, keys, text).
    pub fn take_input(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut self.input_q)
    }

    /// `Control::WindowGeometry`: the client rect inside the capture (source pixels).
    pub fn set_client_rect(&mut self, x: u32, y: u32, w: u32, h: u32) {
        self.mapper.set_client(x, y, w, h);
    }

    /// The client rect the mapper uses (`None` until the origin reported one).
    pub fn client_rect(&self) -> Option<(u32, u32, u32, u32)> {
        self.mapper.client()
    }

    /// Stop forwarding input (the origin rejected it / the lease is view-only): the whole
    /// picture then drags the PiP.
    pub fn set_view_only(&mut self) {
        self.mapper.set_view_only(true);
    }

    pub fn is_view_only(&self) -> bool {
        self.mapper.view_only()
    }

    /// Current PiP window size in physical pixels (title bar included; the surface size input is
    /// mapped against).
    pub fn pip_size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    pub fn scale_factor(&self) -> f64 {
        self.window.scale_factor()
    }

    /// Picture area (window minus bar) in physical pixels.
    pub fn picture_px(&self) -> (u32, u32) {
        self.picture_size()
    }

    /// Title bar height in physical pixels.
    pub fn bar_height(&self) -> u32 {
        self.bar_px()
    }

    /// Debug (`pip-size`, Windows viewer): resize the WINDOW to `w` x `h` physical pixels keeping the right
    /// edge and vertical centre where they are. Where the platform cannot position (Wayland) only
    /// the size is requested.
    pub fn request_size(&self, w: u32, h: u32) {
        let (w, h) = (w.max(1), h.max(1));
        if let Ok(pos) = self.window.outer_position() {
            let old = self.window.outer_size();
            let x = pos.x + old.width as i32 - w as i32;
            let y = pos.y + (old.height as i32 - h as i32) / 2;
            self.window.set_outer_position(PhysicalPosition::new(x, y));
        }
        let _ = self.window.request_inner_size(PhysicalSize::new(w, h));
    }

    fn reconfigure(&mut self, w: u32, h: u32) {
        if w == 0 || h == 0 {
            return; // minimised
        }
        self.config.width = w;
        self.config.height = h;
        self.surface.configure(&self.device, &self.config);
    }

    /// Draw the texture (letterboxed into the picture area) and the title bar, present, and return the instant right after
    /// `present`. `None` if the surface was not available this time (a redraw is re-requested).
    pub fn render(&mut self) -> Option<Instant> {
        let (win_w, win_h) = (self.config.width, self.config.height);
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f)
            | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                self.window.request_redraw();
                return None;
            }
            _ => return None,
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        // Title bar via egui (drawing only: hit-testing is the mapper's, so synthetic and real
        // events agree).
        self.sync_mapper();
        let sf = self.window.scale_factor() as f32;
        let to_pts = |r: PxRect| {
            egui::Rect::from_min_max(
                egui::pos2(r.x0 as f32 / sf, r.y0 as f32 / sf),
                egui::pos2(r.x1 as f32 / sf, r.y1 as f32 / sf),
            )
        };
        let bar = to_pts(self.mapper.bar_rect());
        let btn = self.mapper.return_button_rect().map(to_pts);
        let hud = self.hud.shown().clone();
        let [br, bg, bb] = PILL_BG_RGB;
        let [tr, tg, tb] = TEXT_RGB;
        let (accent, bar_col, text_col) = (
            self.accent,
            egui::Color32::from_rgba_unmultiplied(br, bg, bb, PILL_ALPHA_HOVER),
            egui::Color32::from_rgb(tr, tg, tb),
        );
        let provenance = format!("{} \u{00B7} from {}", self.process_name, self.origin_name);
        let return_label = format!("\u{21A9} Return to {}", self.origin_name);
        let (dimmed, hover, pressed) = (self.dimmed, self.btn_hover, self.btn_pressed);
        let input = self.egui_state.take_egui_input(&self.window);
        let mut full = self.egui_ctx.run_ui(input, |ui| {
            let ctx = ui.ctx().clone();
            let area = ctx.content_rect();
            if dimmed {
                // Grey-out: a translucent dark layer over the (frozen) picture, below the bar.
                ctx.layer_painter(egui::LayerId::new(
                    egui::Order::Background,
                    egui::Id::unique("dim"),
                ))
                .rect_filled(
                    egui::Rect::from_min_max(egui::pos2(area.min.x, bar.max.y), area.max),
                    0.0,
                    egui::Color32::from_black_alpha(170),
                );
            }
            let p = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("bar"),
            ));
            p.rect_filled(bar, 0.0, bar_col);
            p.rect_filled(
                egui::Rect::from_min_size(bar.min, egui::vec2(3.0, bar.height())),
                0.0,
                accent,
            );
            p.line_segment(
                [bar.left_bottom(), bar.right_bottom()],
                egui::Stroke::new(1.0, accent.gamma_multiply(0.55)),
            );
            let centre_y = bar.center().y;
            let (left_edge, right_edge) = match btn {
                Some(b) => (b.min.x - 8.0, b.max.x + 8.0),
                None => (bar.max.x * 0.5, bar.max.x * 0.5),
            };
            // Left: provenance, then the VIEW-ONLY badge.
            let mut x = 12.0;
            let mut room = (left_edge - x).max(0.0);
            if let Some(reason) = &hud.view_only {
                let g = fit_galley(
                    &p,
                    &format!("VIEW-ONLY ({reason})"),
                    11.0,
                    egui::Color32::from_rgb(20, 16, 4),
                    (room * 0.6 - 12.0).max(1.0),
                );
                let w = g.size().x + 12.0;
                let prov_room = (room - w - 6.0).max(0.0);
                let g_prov = fit_galley(&p, &provenance, 12.5, text_col, prov_room.max(1.0));
                if prov_room > 8.0 {
                    p.galley(
                        egui::pos2(x, centre_y - g_prov.size().y / 2.0),
                        g_prov.clone(),
                        text_col,
                    );
                }
                x += if prov_room > 8.0 {
                    g_prov.size().x + 6.0
                } else {
                    0.0
                };
                let r =
                    egui::Rect::from_min_size(egui::pos2(x, centre_y - 8.0), egui::vec2(w, 16.0));
                p.rect_filled(r, 4.0, egui::Color32::from_rgb(255, 196, 64));
                p.galley(
                    egui::pos2(x + 6.0, centre_y - g.size().y / 2.0),
                    g,
                    text_col,
                );
                room = 0.0;
            }
            if room > 8.0 {
                let g = fit_galley(&p, &provenance, 12.5, text_col, room);
                p.galley(egui::pos2(x, centre_y - g.size().y / 2.0), g, text_col);
            }
            // Right: state and rate, dim, only if there is room.
            let state = format!("{} \u{00B7} {}", hud.state_label, hud.rate_text);
            let room_r = bar.max.x - 10.0 - right_edge;
            if room_r > 60.0 {
                let col = if dimmed {
                    egui::Color32::from_rgb(255, 120, 100)
                } else {
                    egui::Color32::from_rgb(150, 158, 170)
                };
                let g = fit_galley(&p, &state, 11.5, col, room_r);
                p.galley(
                    egui::pos2(bar.max.x - 10.0 - g.size().x, centre_y - g.size().y / 2.0),
                    g,
                    col,
                );
            }
            // Centre: the Return button.
            if let Some(b) = btn {
                let fill = if dimmed {
                    egui::Color32::from_rgb(46, 49, 56)
                } else if pressed {
                    egui::Color32::from_rgb(30, 92, 104)
                } else if hover {
                    egui::Color32::from_rgb(86, 98, 118)
                } else {
                    egui::Color32::from_rgb(58, 64, 76)
                };
                p.rect_filled(b, 5.0, fill);
                let edge = if hover && !dimmed {
                    accent
                } else {
                    egui::Color32::from_rgb(92, 100, 114)
                };
                p.rect_stroke(
                    b,
                    5.0,
                    egui::Stroke::new(1.0, edge),
                    egui::StrokeKind::Inside,
                );
                let col = if dimmed {
                    egui::Color32::from_rgb(130, 134, 142)
                } else {
                    text_col
                };
                let g = fit_galley(&p, &return_label, 13.0, col, b.width() - 12.0);
                p.galley(b.center() - g.size() / 2.0, g, col);
            }
        });
        let ppp = full.pixels_per_point;
        self.egui_state
            .handle_platform_output(&self.window, full.platform_output);
        for (id, deltas) in &full.textures_delta.set {
            for delta in deltas {
                self.egui_renderer
                    .update_texture(&self.device, &self.queue, *id, delta);
            }
        }
        let jobs = self.egui_ctx.tessellate(full.shapes, ppp);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [win_w, win_h],
            pixels_per_point: ppp,
        };

        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let extra =
            self.egui_renderer
                .update_buffers(&self.device, &self.queue, &mut enc, &jobs, &screen);
        {
            let mut pass = enc
                .begin_render_pass(&wgpu::RenderPassDescriptor {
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
                })
                .forget_lifetime();
            let (lx, ly, lw, lh) = self.mapper.letterbox();
            pass.set_viewport(lx as f32, ly as f32, lw as f32, lh as f32, 0.0, 1.0);
            match self.video.as_ref().filter(|_| self.show_video) {
                Some(v) => {
                    pass.set_pipeline(&self.nv12_pipeline);
                    pass.set_bind_group(0, &v.bind_group, &[]);
                }
                None => {
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(0, &self.src.bind_group, &[]);
                }
            }
            pass.draw(0..3, 0..1);
            // egui resets viewport/scissor itself.
            self.egui_renderer.render(&mut pass, &jobs, &screen);
        }
        self.queue.submit(extra.into_iter().chain([enc.finish()]));
        for id in &full.textures_delta.free {
            self.egui_renderer.free_texture(id);
        }
        full.textures_delta.clear();
        self.window.pre_present_notify();
        self.queue.present(frame);
        Some(Instant::now())
    }
}

fn map_button(b: MouseButton) -> Option<Button> {
    match b {
        MouseButton::Left => Some(Button::Left),
        MouseButton::Right => Some(Button::Right),
        MouseButton::Middle => Some(Button::Middle),
        MouseButton::Back => Some(Button::X1),
        MouseButton::Forward => Some(Button::X2),
        MouseButton::Other(_) => None,
    }
}

/// A single-row galley truncated with an ellipsis to `max_w` points.
fn fit_galley(
    painter: &egui::Painter,
    text: &str,
    size: f32,
    color: egui::Color32,
    max_w: f32,
) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.to_owned(),
        egui::FontId::proportional(size),
        color,
    );
    job.wrap.max_width = max_w.max(1.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    painter.layout_job(job)
}

/// winit direction of a resize zone.
fn resize_direction(z: ResizeZone) -> ResizeDirection {
    match z {
        ResizeZone::North => ResizeDirection::North,
        ResizeZone::South => ResizeDirection::South,
        ResizeZone::East => ResizeDirection::East,
        ResizeZone::West => ResizeDirection::West,
        ResizeZone::NorthEast => ResizeDirection::NorthEast,
        ResizeZone::NorthWest => ResizeDirection::NorthWest,
        ResizeZone::SouthEast => ResizeDirection::SouthEast,
        ResizeZone::SouthWest => ResizeDirection::SouthWest,
    }
}

/// Cursor shape of a resize zone.
fn cursor_for(z: ResizeZone) -> CursorIcon {
    match z {
        ResizeZone::North | ResizeZone::South => CursorIcon::NsResize,
        ResizeZone::East | ResizeZone::West => CursorIcon::EwResize,
        ResizeZone::NorthEast | ResizeZone::SouthWest => CursorIcon::NeswResize,
        ResizeZone::NorthWest | ResizeZone::SouthEast => CursorIcon::NwseResize,
    }
}

/// Tiles covering a whole `w` x `h` source (helper for callers uploading a full frame tile-wise).
pub fn all_tiles(w: u32, h: u32) -> Vec<(u16, u16)> {
    let (cols, rows) = wb_proto::tile_grid(w, h);
    (0..rows)
        .flat_map(|ty| (0..cols).map(move |tx| (tx as u16, ty as u16)))
        .collect()
}

#[cfg(test)]
mod app_id_tests {
    use super::*;

    #[test]
    fn app_ids_are_unique_per_lease_and_never_contain_the_title() {
        let a = pip_app_id(0x0123_4567_89ab_cdef);
        let b = pip_app_id(0x0123_4567_89ab_cdee);
        assert_eq!(a, "io.windowbridge.pip.lease_0123456789abcdef");
        assert_ne!(a, b);
        assert!(a.starts_with(PIP_APP_ID) && b.starts_with(PIP_APP_ID));
        // Same caption, different leases -> different identities.
        assert_eq!(
            pip_title("New Tab", "PC-Tim"),
            pip_title("New Tab", "PC-Tim")
        );
        assert_ne!(pip_app_id(1), pip_app_id(2));
        // Lowercase ASCII, dots and underscores only (KWin compares case-insensitively).
        assert!(
            a.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_')
        );
        assert_eq!(pip_app_id(0).len(), PIP_APP_ID.len() + ".lease_".len() + 16);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_map_to_directions_and_cursors() {
        assert_eq!(cursor_for(ResizeZone::North), CursorIcon::NsResize);
        assert_eq!(cursor_for(ResizeZone::West), CursorIcon::EwResize);
        assert_eq!(cursor_for(ResizeZone::SouthWest), CursorIcon::NeswResize);
        assert_eq!(cursor_for(ResizeZone::SouthEast), CursorIcon::NwseResize);
        assert_eq!(
            resize_direction(ResizeZone::NorthEast),
            ResizeDirection::NorthEast
        );
    }

    #[test]
    fn all_tiles_covers_partial_edges() {
        let t = all_tiles(1283, 719);
        assert_eq!(t.len(), 21 * 12);
        assert_eq!(t.last(), Some(&(20, 11)));
    }

    /// Line-for-line mirror of `nv12_rgb` in [`NV12_SHADER`] (after the unorm -> 0..255 scale).
    fn nv12_shader_ref(y: u8, u: u8, v: u8, full: bool) -> [u8; 3] {
        let (y, u, v) = (f32::from(y), f32::from(u), f32::from(v));
        let (yf, cb, cr) = if full {
            (y, u - 128.0, v - 128.0)
        } else {
            (
                (y - 16.0) * (255.0 / 219.0),
                (u - 128.0) * (255.0 / 224.0),
                (v - 128.0) * (255.0 / 224.0),
            )
        };
        let r = yf + 1.5748 * cr;
        let g = yf - 0.187324 * cb - 0.468124 * cr;
        let b = yf + 1.8556 * cb;
        [r, g, b].map(|c| (c + 0.5).floor().clamp(0.0, 255.0) as u8)
    }

    #[test]
    fn nv12_shader_maths_matches_cpu_reference() {
        for full in [false, true] {
            for y in 0..=255u8 {
                for u in (0..=255u8).step_by(5) {
                    for v in (0..=255u8).step_by(5) {
                        assert_eq!(
                            nv12_shader_ref(y, u, v, full),
                            wb_codec::video::nv12_to_rgb(y, u, v, full),
                            "y={y} u={u} v={v} full={full}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn nv12_params_layout() {
        let b = nv12_params_bytes(true, false);
        assert_eq!(f32::from_le_bytes(b[0..4].try_into().unwrap()), 1.0);
        assert_eq!(f32::from_le_bytes(b[4..8].try_into().unwrap()), 0.0);
    }
}
