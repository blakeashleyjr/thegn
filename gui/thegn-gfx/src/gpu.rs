//! Device, surface and offscreen setup.
//!
//! Nothing here knows about winit: a surface is created from anything that
//! implements raw-window-handle's `HasWindowHandle + HasDisplayHandle`.
//!
//! **Colour pipeline.** Every target is rendered through an **sRGB view**
//! (`*Srgb` format), chosen explicitly: shaders convert the sRGB-encoded
//! [`crate::Rgba`] inputs to linear, blending (including glyph coverage)
//! happens in linear light, and the hardware encodes back to sRGB on store.
//! When a surface offers no sRGB format (WebGL2 canvases), the swapchain is
//! configured non-sRGB with an sRGB *view format*, which gives the same result.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

use crate::pacing::{LatencyMode, choose_present_mode, frame_latency};

/// Why GPU setup failed.
#[derive(Debug)]
pub enum GfxError {
    /// No adapter matched (no GPU, no software rasteriser, or no driver).
    NoAdapter(String),
    /// Only a software adapter exists and [`SoftwarePolicy::Refuse`] is set.
    SoftwareOnly(String),
    /// The adapter refused to open a device.
    Device(String),
    /// Surface creation or configuration failed.
    Surface(String),
}

impl fmt::Display for GfxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAdapter(e) => write!(f, "no GPU adapter: {e}"),
            Self::SoftwareOnly(e) => write!(
                f,
                "only a software rasteriser is available ({e}); refusing to run on it \
                 (set THEGN_GUI_ALLOW_SOFTWARE=1 to override)"
            ),
            Self::Device(e) => write!(f, "GPU device: {e}"),
            Self::Surface(e) => write!(f, "GPU surface: {e}"),
        }
    }
}

impl std::error::Error for GfxError {}

/// What to do when the only adapter is a CPU rasteriser (lavapipe, llvmpipe,
/// WARP, SwiftShader).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SoftwarePolicy {
    /// Fail with [`GfxError::SoftwareOnly`]. The app default.
    #[default]
    Refuse,
    /// Use it, logging an error-level warning (an explicit user override).
    WarnAndUse,
    /// Use it quietly. Tests only.
    Allow,
}

/// Adapter selection.
#[derive(Clone, Copy, Debug)]
pub struct GpuOptions {
    /// Discrete vs integrated preference.
    pub power: wgpu::PowerPreference,
    /// Software-adapter policy.
    pub software: SoftwarePolicy,
}

impl Default for GpuOptions {
    fn default() -> Self {
        Self {
            power: wgpu::PowerPreference::HighPerformance,
            software: SoftwarePolicy::Refuse,
        }
    }
}

/// The device and queue, plus the instance and adapter they came from.
#[derive(Debug)]
pub struct Gpu {
    /// The wgpu instance.
    pub instance: wgpu::Instance,
    /// The chosen adapter.
    pub adapter: wgpu::Adapter,
    /// The logical device.
    pub device: wgpu::Device,
    /// Its queue.
    pub queue: wgpu::Queue,
    /// Errors and device-loss signals from wgpu.
    pub health: Arc<GpuHealth>,
}

/// Thread-safe status reported by a device's wgpu callbacks.
pub struct GpuHealth {
    lost: AtomicBool,
    oom: AtomicBool,
    validation_errors: AtomicU32,
    lost_reason: Mutex<Option<String>>,
    waker: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl Default for GpuHealth {
    fn default() -> Self {
        Self {
            lost: AtomicBool::new(false),
            oom: AtomicBool::new(false),
            validation_errors: AtomicU32::new(0),
            lost_reason: Mutex::new(None),
            waker: OnceLock::new(),
        }
    }
}

impl fmt::Debug for GpuHealth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GpuHealth")
            .field("lost", &self.is_lost())
            .field("oom", &self.oom.load(Ordering::Relaxed))
            .field(
                "validation_errors",
                &self.validation_errors.load(Ordering::Relaxed),
            )
            .field("lost_reason", &self.lost_reason())
            .finish_non_exhaustive()
    }
}

impl GpuHealth {
    /// Whether wgpu reported that the device was lost.
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    /// Take the pending out-of-memory signal, if any.
    pub fn take_oom(&self) -> bool {
        self.oom.swap(false, Ordering::AcqRel)
    }

    /// The reason wgpu gave for the most recent device-loss signal.
    pub fn lost_reason(&self) -> Option<String> {
        self.lost_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Install the event-loop wake callback once.
    pub fn set_waker(&self, f: Box<dyn Fn() + Send + Sync>) {
        self.waker.get_or_init(|| f);
    }

    /// Record device loss and wake the event loop.
    pub fn mark_lost(&self, reason: String) {
        *self.lost_reason.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
        self.lost.store(true, Ordering::Release);
        if let Some(waker) = self.waker.get() {
            waker();
        }
    }

    /// Record an uncaptured wgpu error without allowing it to abort the GUI.
    pub fn record_error(&self, error: &wgpu::Error) {
        match error {
            wgpu::Error::OutOfMemory { .. } => {
                self.oom.store(true, Ordering::Release);
                log::error!("GPU out of memory: {error}");
            }
            wgpu::Error::Validation { .. } | wgpu::Error::Internal { .. } => {
                // Keep the first error and power-of-two samples visible without flooding logs.
                let n = self.validation_errors.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n.is_power_of_two() {
                    log::error!("wgpu error #{n}: {error}");
                }
            }
        }
    }
}

impl Gpu {
    /// An instance bound to a display connection (required for GLES on
    /// Wayland). Backend and flags honour the usual `WGPU_*` env vars.
    pub fn instance_for_display<D>(display: D) -> wgpu::Instance
    where
        D: HasDisplayHandle + fmt::Debug + Send + Sync + 'static,
    {
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle_from_env(
            Box::new(display),
        ))
    }

    /// An instance with no display (offscreen rendering and tests).
    pub fn instance_headless() -> wgpu::Instance {
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env())
    }

    /// A browser instance: WebGPU when the browser can actually create an
    /// adapter, else WebGL2 (the `webgl` feature). `navigator.gpu` existing is
    /// not enough, so this probes asynchronously.
    #[cfg(target_arch = "wasm32")]
    pub async fn instance_web() -> wgpu::Instance {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::BROWSER_WEBGPU | wgpu::Backends::GL;
        wgpu::util::new_instance_with_webgpu_detection(desc).await
    }

    /// Pick an adapter (compatible with `surface` when given), apply the
    /// software policy, and open a device.
    pub async fn new(
        instance: wgpu::Instance,
        surface: Option<&wgpu::Surface<'_>>,
        opts: GpuOptions,
    ) -> Result<Self, GfxError> {
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: opts.power,
                compatible_surface: surface,
                ..Default::default()
            })
            .await
            .map_err(|e| GfxError::NoAdapter(e.to_string()))?;
        let info = adapter.get_info();
        if info.device_type == wgpu::DeviceType::Cpu {
            let what = format!("{} ({:?})", info.name, info.backend);
            match opts.software {
                SoftwarePolicy::Refuse => return Err(GfxError::SoftwareOnly(what)),
                SoftwarePolicy::WarnAndUse => log::error!(
                    "RUNNING ON A SOFTWARE RASTERISER: {what}. Expect high CPU use and \
                     dropped frames; this is not a supported configuration."
                ),
                SoftwarePolicy::Allow => {}
            }
        }
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("thegn-gfx"),
                // Both pipelines fit WebGL2's limits; take the adapter's
                // texture-size limits so large windows work.
                required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                    .using_resolution(adapter.limits()),
                ..Default::default()
            })
            .await
            .map_err(|e| GfxError::Device(e.to_string()))?;
        let health = Arc::new(GpuHealth::default());
        let error_health = health.clone();
        device.on_uncaptured_error(Arc::new(move |error| error_health.record_error(&error)));
        let lost_health = health.clone();
        device.set_device_lost_callback(move |reason, message| {
            lost_health.mark_lost(format!("{reason:?}: {message}"));
        });
        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            health,
        })
    }

    /// A headless device that accepts any adapter (software included): for
    /// offscreen rendering and tests.
    pub async fn headless() -> Result<Self, GfxError> {
        Self::new(
            Self::instance_headless(),
            None,
            GpuOptions {
                software: SoftwarePolicy::Allow,
                ..Default::default()
            },
        )
        .await
    }

    /// One-line adapter description (name, backend, type), for logs and tests.
    pub fn describe(&self) -> String {
        let i = self.adapter.get_info();
        format!("{} ({:?}, {:?})", i.name, i.backend, i.device_type)
    }
}

/// What the renderer asks of a device, checked against its limits.
///
/// Every pipeline uses only: instanced triangle strips, `Float32x4` and
/// `Uint32x4` vertex attributes, two bind groups (one with a dynamic-offset
/// uniform), `R8Unorm` and `Rgba8UnormSrgb` textures read with `textureLoad`
/// (no samplers, no storage buffers, no compute), and one render pass with
/// premultiplied-alpha blending. All of that is inside WebGPU's defaults and
/// WebGL2's downlevel limits; [`requirement_problems`] pins it.
pub const REQUIRED_LIMITS: RequiredLimits = RequiredLimits {
    uniform_binding_bytes: 64,
    uniform_offset_alignment_max: 256,
    texture_dimension_2d: 2048,
    vertex_attributes: 4,
    bind_groups: 2,
    dynamic_uniform_buffers: 1,
    vertex_stride_bytes: 64,
};

/// See [`REQUIRED_LIMITS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequiredLimits {
    /// Largest uniform binding needed (the per-list uniform is 64 bytes).
    pub uniform_binding_bytes: u32,
    /// The device's dynamic uniform offset alignment must not exceed this.
    pub uniform_offset_alignment_max: u32,
    /// Atlas pages start at 1024² and may grow to 2048² in the colour page.
    pub texture_dimension_2d: u32,
    /// Vertex attributes in the widest pipeline.
    pub vertex_attributes: u32,
    /// Bind groups: globals+atlas, per-list uniform.
    pub bind_groups: u32,
    /// Dynamic uniform buffers per pipeline layout.
    pub dynamic_uniform_buffers: u32,
    /// Largest instance stride.
    pub vertex_stride_bytes: u32,
}

/// Human-readable reasons `limits` cannot run the renderer (empty: fine).
pub fn requirement_problems(limits: &wgpu::Limits) -> Vec<String> {
    let r = REQUIRED_LIMITS;
    let mut out = Vec::new();
    let mut need = |what: &str, have: u64, want: u32, at_least: bool| {
        let want = u64::from(want);
        if (at_least && have < want) || (!at_least && have > want) {
            out.push(format!(
                "{what}: device has {have}, renderer needs {}{want}",
                if at_least { ">= " } else { "<= " }
            ));
        }
    };
    need(
        "max_uniform_buffer_binding_size",
        limits.max_uniform_buffer_binding_size,
        r.uniform_binding_bytes,
        true,
    );
    need(
        "min_uniform_buffer_offset_alignment",
        u64::from(limits.min_uniform_buffer_offset_alignment),
        r.uniform_offset_alignment_max,
        false,
    );
    need(
        "max_texture_dimension_2d",
        u64::from(limits.max_texture_dimension_2d),
        r.texture_dimension_2d,
        true,
    );
    need(
        "max_vertex_attributes",
        u64::from(limits.max_vertex_attributes),
        r.vertex_attributes,
        true,
    );
    need(
        "max_bind_groups",
        u64::from(limits.max_bind_groups),
        r.bind_groups,
        true,
    );
    need(
        "max_dynamic_uniform_buffers_per_pipeline_layout",
        u64::from(limits.max_dynamic_uniform_buffers_per_pipeline_layout),
        r.dynamic_uniform_buffers,
        true,
    );
    need(
        "max_vertex_buffer_array_stride",
        u64::from(limits.max_vertex_buffer_array_stride),
        r.vertex_stride_bytes,
        true,
    );
    out
}

impl Gpu {
    /// Multi-line adapter and limits report (name, backend, driver, the
    /// limits the renderer relies on, texture-format support), for the
    /// startup log and bug reports. Logged at info by [`Self::log_adapter`].
    pub fn adapter_report(&self) -> String {
        use std::fmt::Write as _;
        let i = self.adapter.get_info();
        let l = self.device.limits();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "adapter: {} ({:?}, {:?})",
            i.name, i.backend, i.device_type
        );
        let _ = writeln!(out, "driver: {} {}", i.driver, i.driver_info);
        let _ = writeln!(
            out,
            "limits: texture_2d={} uniform_binding={} uniform_align={} vertex_attrs={} bind_groups={} dyn_uniforms={}",
            l.max_texture_dimension_2d,
            l.max_uniform_buffer_binding_size,
            l.min_uniform_buffer_offset_alignment,
            l.max_vertex_attributes,
            l.max_bind_groups,
            l.max_dynamic_uniform_buffers_per_pipeline_layout
        );
        for f in [
            wgpu::TextureFormat::R8Unorm,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            OFFSCREEN_FORMAT,
        ] {
            let caps = self.adapter.get_texture_format_features(f);
            let _ = writeln!(
                out,
                "format {f:?}: usages {:?}, flags {:?}",
                caps.allowed_usages, caps.flags
            );
        }
        let problems = self.requirement_problems();
        if problems.is_empty() {
            let _ = writeln!(
                out,
                "requirements: ok (WebGPU / WebGL2 compatible feature set)"
            );
        }
        for p in problems {
            let _ = writeln!(out, "requirement NOT met: {p}");
        }
        out
    }

    /// Log [`Self::adapter_report`] at info (one record per line).
    pub fn log_adapter(&self) {
        for line in self.adapter_report().lines() {
            log::info!("gpu: {line}");
        }
    }

    /// Why this device cannot run the renderer: limits below
    /// [`REQUIRED_LIMITS`] and atlas formats that cannot be sampled or
    /// written. Empty when it can.
    pub fn requirement_problems(&self) -> Vec<String> {
        let mut out = requirement_problems(&self.device.limits());
        for (f, what) in [
            (wgpu::TextureFormat::R8Unorm, "atlas mask page"),
            (wgpu::TextureFormat::Rgba8UnormSrgb, "atlas colour page"),
        ] {
            let u = self.adapter.get_texture_format_features(f).allowed_usages;
            if !u.contains(wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST) {
                out.push(format!(
                    "{what}: {f:?} cannot be sampled and written (usages {u:?})"
                ));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webgpu_defaults_and_webgl2_downlevel_limits_both_run_the_renderer() {
        assert_eq!(
            requirement_problems(&wgpu::Limits::default()),
            Vec::<String>::new()
        );
        assert_eq!(
            requirement_problems(&wgpu::Limits::downlevel_webgl2_defaults()),
            Vec::<String>::new()
        );
        assert_eq!(
            requirement_problems(&wgpu::Limits::downlevel_defaults()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_device_below_the_requirements_is_described() {
        let mut l = wgpu::Limits::downlevel_webgl2_defaults();
        l.max_texture_dimension_2d = 1024;
        l.max_bind_groups = 1;
        let p = requirement_problems(&l);
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p[0].contains("max_texture_dimension_2d") && p[1].contains("max_bind_groups"));
    }

    #[test]
    fn the_per_list_uniform_fits_the_required_binding() {
        assert!(size_of::<crate::ListUniform>() as u32 <= REQUIRED_LIMITS.uniform_binding_bytes);
        assert!(size_of::<crate::QuadInstance>() as u32 <= REQUIRED_LIMITS.vertex_stride_bytes);
    }
}

/// Create a surface for any raw-window-handle window. The `'w` lifetime ties
/// the surface to the window; pass an `Arc<Window>` for `'static`.
pub fn create_surface<'w, W>(
    instance: &wgpu::Instance,
    window: W,
) -> Result<wgpu::Surface<'w>, GfxError>
where
    W: HasWindowHandle + HasDisplayHandle + Send + Sync + 'w,
{
    instance
        .create_surface(window)
        .map_err(|e| GfxError::Surface(e.to_string()))
}

/// A configured window surface.
#[derive(Debug)]
pub struct SurfaceTarget<'w> {
    surface: wgpu::Surface<'w>,
    config: wgpu::SurfaceConfiguration,
    view_format: wgpu::TextureFormat,
    present_modes: Vec<wgpu::PresentMode>,
}

impl<'w> SurfaceTarget<'w> {
    /// Configure `surface` for `width × height` physical pixels in `mode`
    /// (present mode and frame latency per [`crate::pacing`]).
    pub fn new(
        gpu: &Gpu,
        surface: wgpu::Surface<'w>,
        width: u32,
        height: u32,
        mode: LatencyMode,
    ) -> Result<Self, GfxError> {
        let caps = surface.get_capabilities(&gpu.adapter);
        // Prefer a native 8-bit sRGB format; else a non-sRGB one viewed as sRGB.
        let native = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb() && f.components() == 4 && f.block_copy_size(None) == Some(4));
        let (format, view_format) = match native {
            Some(f) => (f, f),
            None => {
                let f = caps
                    .formats
                    .first()
                    .copied()
                    .ok_or_else(|| GfxError::Surface("surface reports no formats".into()))?;
                (f, f.add_srgb_suffix())
            }
        };
        let mut config = surface
            .get_default_config(&gpu.adapter, width.max(1), height.max(1))
            .ok_or_else(|| GfxError::Surface("surface unsupported by adapter".into()))?;
        config.format = format;
        config.view_formats = if view_format == format {
            vec![]
        } else {
            vec![view_format]
        };
        config.present_mode = choose_present_mode(mode, &caps.present_modes);
        config.desired_maximum_frame_latency = frame_latency(mode);
        surface.configure(&gpu.device, &config);
        log::info!(
            "surface {}x{} {format:?} (view {view_format:?}), {:?}, frame latency {}",
            config.width,
            config.height,
            config.present_mode,
            config.desired_maximum_frame_latency
        );
        Ok(Self {
            surface,
            config,
            view_format,
            present_modes: caps.present_modes,
        })
    }

    /// The colour format the renderer must target (always sRGB).
    pub fn format(&self) -> wgpu::TextureFormat {
        self.view_format
    }

    /// The present mode in use.
    pub fn present_mode(&self) -> wgpu::PresentMode {
        self.config.present_mode
    }

    /// Switch latency mode (present mode + frame latency) and reconfigure.
    pub fn set_latency_mode(&mut self, gpu: &Gpu, mode: LatencyMode) {
        self.config.present_mode = choose_present_mode(mode, &self.present_modes);
        self.config.desired_maximum_frame_latency = frame_latency(mode);
        self.surface.configure(&gpu.device, &self.config);
    }

    /// Current size in physical pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// Reconfigure for a new size (no-op when unchanged or zero).
    pub fn resize(&mut self, gpu: &Gpu, width: u32, height: u32) {
        if width == 0 || height == 0 || (width, height) == self.size() {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&gpu.device, &self.config);
    }

    /// The next frame to draw into. Reconfigures and retries once when the
    /// surface is outdated or lost; every other outcome is returned as the
    /// reason no texture was acquired, so the caller can apply the right
    /// policy (retry, wait for visibility, give up) instead of guessing.
    /// A suboptimal texture is still returned, flagged via
    /// [`SurfaceFrame::suboptimal`]; the caller reconfigures after presenting
    /// it (never while the texture is held).
    pub fn acquire(&mut self, gpu: &Gpu) -> Result<SurfaceFrame, AcquireFailure> {
        let view_format = self.view_format;
        let frame = |t: wgpu::SurfaceTexture, suboptimal: bool| {
            let view = t.texture.create_view(&wgpu::TextureViewDescriptor {
                format: Some(view_format),
                ..Default::default()
            });
            let size = (t.texture.width(), t.texture.height());
            SurfaceFrame {
                texture: t,
                view,
                size,
                suboptimal,
            }
        };
        let mut last = AcquireFailure::Lost;
        for _ in 0..2 {
            match self.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(t) => return Ok(frame(t, false)),
                wgpu::CurrentSurfaceTexture::Suboptimal(t) => return Ok(frame(t, true)),
                wgpu::CurrentSurfaceTexture::Outdated => {
                    last = AcquireFailure::Outdated;
                    self.surface.configure(&gpu.device, &self.config);
                }
                wgpu::CurrentSurfaceTexture::Lost => {
                    last = AcquireFailure::Lost;
                    self.surface.configure(&gpu.device, &self.config);
                }
                wgpu::CurrentSurfaceTexture::Timeout => return Err(AcquireFailure::Timeout),
                wgpu::CurrentSurfaceTexture::Occluded => return Err(AcquireFailure::Occluded),
                wgpu::CurrentSurfaceTexture::Validation => return Err(AcquireFailure::Validation),
            }
        }
        Err(last)
    }
}

/// Why [`SurfaceTarget::acquire`] returned no texture. Mirrors the failing
/// variants of `wgpu::CurrentSurfaceTexture`; out-of-memory and device-loss
/// signals are reported separately through [`Gpu::health`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcquireFailure {
    /// The compositor or GPU did not hand a frame back in time; try later.
    Timeout,
    /// The window is covered or minimised; nothing can be shown until it is not.
    Occluded,
    /// The surface no longer matches the window, and one reconfigure did not fix it.
    Outdated,
    /// The surface was lost, and one reconfigure did not bring it back.
    Lost,
    /// wgpu raised a validation error inside the call.
    Validation,
}

/// Something the renderer can draw a frame into: a view plus its size, so the
/// viewport can never disagree with the target (a larger viewport than the
/// target produces out-of-bounds scissor rects, a validation error).
pub trait RenderTarget {
    /// The (sRGB) view to render into.
    fn view(&self) -> &wgpu::TextureView;
    /// The target's size in physical pixels.
    fn size(&self) -> (u32, u32);
}

/// An acquired surface frame: present it with [`wgpu::Queue::present`].
#[derive(Debug)]
pub struct SurfaceFrame {
    /// The texture to present.
    pub texture: wgpu::SurfaceTexture,
    view: wgpu::TextureView,
    size: (u32, u32),
    suboptimal: bool,
}

impl SurfaceFrame {
    /// The surface said this texture is suboptimal: present it, then
    /// reconfigure.
    pub fn suboptimal(&self) -> bool {
        self.suboptimal
    }
}

impl RenderTarget for SurfaceFrame {
    fn view(&self) -> &wgpu::TextureView {
        &self.view
    }
    fn size(&self) -> (u32, u32) {
        self.size
    }
}

impl RenderTarget for OffscreenTarget {
    fn view(&self) -> &wgpu::TextureView {
        &self.view
    }
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

/// The offscreen colour format (and the one tests render into).
pub const OFFSCREEN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// An offscreen render target with CPU readback, for tests and snapshots.
#[derive(Debug)]
pub struct OffscreenTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
}

impl OffscreenTarget {
    /// A `width × height` [`OFFSCREEN_FORMAT`] texture.
    pub fn new(gpu: &Gpu, width: u32, height: u32) -> Self {
        let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("thegn-gfx offscreen"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            texture,
            view,
            width,
            height,
        }
    }

    /// The view to render into.
    pub fn view(&self) -> &wgpu::TextureView {
        &self.view
    }

    /// Size in pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Copy the texture back as tightly packed sRGB-encoded RGBA8 rows
    /// (blocks until the GPU is done).
    pub fn read_rgba(&self, gpu: &Gpu) -> Vec<u8> {
        let row = self.width * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded = row.div_ceil(align) * align;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("thegn-gfx readback"),
            size: u64::from(padded) * u64::from(self.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit([enc.finish()]);
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |r| {
            if let Err(e) = r {
                log::error!("readback map failed: {e}");
            }
        });
        // best-effort: a failed poll surfaces as the mapped-range error below.
        let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        let mapped = slice.get_mapped_range().expect("readback buffer mapped");
        let mut out = Vec::with_capacity((row * self.height) as usize);
        for y in 0..self.height as usize {
            let start = y * padded as usize;
            out.extend_from_slice(&mapped[start..start + row as usize]);
        }
        drop(mapped);
        buffer.unmap();
        out
    }
}

#[cfg(test)]
mod health_tests {
    use super::GpuHealth;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn health_marks_lost_and_wakes_once_set() {
        let health = GpuHealth::default();
        let wakes = Arc::new(AtomicU32::new(0));
        let waker_count = wakes.clone();
        health.set_waker(Box::new(move || {
            waker_count.fetch_add(1, Ordering::Relaxed);
        }));
        let ignored_wakes = Arc::new(AtomicU32::new(0));
        let ignored_count = ignored_wakes.clone();
        health.set_waker(Box::new(move || {
            ignored_count.fetch_add(1, Ordering::Relaxed);
        }));

        health.mark_lost("Destroyed: x".into());

        assert!(health.is_lost());
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert_eq!(ignored_wakes.load(Ordering::Relaxed), 0);
        assert_eq!(health.lost_reason().as_deref(), Some("Destroyed: x"));
    }

    #[test]
    fn oom_is_taken_once() {
        let health = GpuHealth::default();
        let error = wgpu::Error::OutOfMemory {
            source: Box::new(std::io::Error::other("mock out of memory")),
        };

        health.record_error(&error);

        assert!(health.take_oom());
        assert!(!health.take_oom());
    }
}
