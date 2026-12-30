//! The [`Renderer`]: executes the [`UploadPlan`] and encodes a [`Scene`].
//!
//! Work shape per frame (asserted by tests, not timed):
//!
//! - **one** render pass;
//! - per display list, at most **one** instanced draw per non-empty channel
//!   (free quads, cell backgrounds / highlights / decorations, free glyphs,
//!   cell glyphs) — never a draw per glyph, and only occupied instances;
//! - instance bytes only for lists whose generation moved, and only their
//!   dirty ranges (several per channel); a scroll, a fade or a pane move is
//!   one 64-byte uniform write;
//! - atlas pixels as at most [`MAX_UPLOAD_STRIPS`] `write_texture`s per page,
//!   one strip per shelf that gained glyphs (a grown page re-uploads whole,
//!   once);
//! - no heap allocation once warm (the plan, draw order and per-list
//!   bookkeeping vectors are reused).

use std::borrow::Cow;
use std::collections::HashMap;

use crate::atlas::{AtlasPage, AtlasRegion, GlyphAtlas, MAX_UPLOAD_STRIPS};
use crate::gpu::{Gpu, RenderTarget};
use crate::scene::{
    CellGlyph, CellQuad, Channel, GlyphInstance, ListId, ListUniform, QuadInstance, Rect, Rgba,
    Scene,
};
use crate::upload::{PinTracker, UploadPlan, UploadTracker};

/// Default of [`Renderer::set_text_contrast`].
pub const DEFAULT_TEXT_CONTRAST: f32 = 0.5;

/// What one [`Renderer::prepare`] uploaded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrepareStats {
    /// Lists with instance writes.
    pub lists_uploaded: u32,
    /// Lists skipped because their generation was unchanged.
    pub lists_skipped: u32,
    /// Instance bytes written.
    pub instance_bytes: u64,
    /// Per-list uniform writes (scrolls, fades, moves, ring rotations).
    pub transform_writes: u32,
    /// `write_texture` calls into the atlas (≤ [`MAX_UPLOAD_STRIPS`] per page).
    pub atlas_writes: u32,
    /// Atlas bytes covered by those writes.
    pub atlas_bytes: u64,
    /// Atlas pages re-created because the atlas grew.
    pub atlas_resizes: u32,
}

impl PrepareStats {
    /// Every byte sent to the GPU this frame.
    pub fn total_bytes(&self) -> u64 {
        self.instance_bytes
            + self.atlas_bytes
            + u64::from(self.transform_writes) * size_of::<ListUniform>() as u64
    }
}

/// What one [`Renderer::render`] encoded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    /// Render passes begun (always 1).
    pub passes: u32,
    /// Draw calls.
    pub draw_calls: u32,
    /// Instances across those draws.
    pub instances: u32,
}

#[derive(Debug, Default)]
struct ListBufs {
    bufs: [Option<wgpu::Buffer>; 6],
    counts: [u32; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct Globals {
    viewport: [f32; 2],
    contrast: f32,
    _pad: f32,
}

/// Draws a [`Scene`]: four instanced pipelines (free quads and glyphs, cell
/// quads and glyphs), persistent per-list instance buffers, a per-list
/// uniform, and the two atlas page textures.
#[derive(Debug)]
pub struct Renderer {
    pipelines: [wgpu::RenderPipeline; 4],
    globals: wgpu::Buffer,
    globals_value: Globals,
    globals_written: Option<Globals>,
    bind_layout: wgpu::BindGroupLayout,
    bind_group: wgpu::BindGroup,
    list_layout: wgpu::BindGroupLayout,
    transforms: wgpu::Buffer,
    transform_slots: u32,
    transform_stride: u64,
    list_group: wgpu::BindGroup,
    mask_page: wgpu::Texture,
    color_page: wgpu::Texture,
    page_sizes: [u32; 2],
    max_texture: u32,
    buffers: HashMap<ListId, ListBufs>,
    tracker: UploadTracker,
    pins: PinTracker,
    plan: UploadPlan,
    order: Vec<ListId>,
    strips: Vec<AtlasRegion>,
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn make_transforms(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    slots: u32,
    stride: u64,
) -> (wgpu::Buffer, wgpu::BindGroup) {
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("thegn-gfx list uniforms"),
        size: u64::from(slots) * stride,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("thegn-gfx list uniform"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &buf,
                offset: 0,
                size: wgpu::BufferSize::new(size_of::<ListUniform>() as u64),
            }),
        }],
    });
    (buf, group)
}

fn page_texture(
    device: &wgpu::Device,
    label: &str,
    format: wgpu::TextureFormat,
    size: u32,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: size,
            height: size,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn make_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    globals: &wgpu::Buffer,
    mask: &wgpu::Texture,
    color: &wgpu::Texture,
) -> wgpu::BindGroup {
    let mask_view = mask.create_view(&wgpu::TextureViewDescriptor::default());
    let color_view = color.create_view(&wgpu::TextureViewDescriptor::default());
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("thegn-gfx globals+atlas"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: globals.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&mask_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&color_view),
            },
        ],
    })
}

impl Renderer {
    /// Build the pipelines for the (sRGB) `format` and allocate the atlas
    /// pages at `atlas_size` (the atlas's current size; pages that grow later
    /// are re-created by [`Self::prepare`]).
    pub fn new(gpu: &Gpu, format: wgpu::TextureFormat, atlas_size: u32) -> Self {
        let device = &gpu.device;
        if !format.is_srgb() {
            log::warn!(
                "renderer target {format:?} is not sRGB; blending will not be gamma-correct"
            );
        }
        let mask_page = page_texture(
            device,
            "thegn-gfx atlas mask",
            wgpu::TextureFormat::R8Unorm,
            atlas_size,
        );
        let color_page = page_texture(
            device,
            "thegn-gfx atlas color",
            wgpu::TextureFormat::Rgba8UnormSrgb,
            atlas_size,
        );
        let globals = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("thegn-gfx globals"),
            size: size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let uniform = |binding, dynamic| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: dynamic,
                min_binding_size: None,
            },
            count: None,
        };
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("thegn-gfx globals+atlas"),
            entries: &[uniform(0, false), tex_entry(1), tex_entry(2)],
        });
        let list_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("thegn-gfx list uniform"),
            entries: &[uniform(0, true)],
        });
        let bind_group = make_bind_group(device, &bind_layout, &globals, &mask_page, &color_page);
        let align = u64::from(device.limits().min_uniform_buffer_offset_alignment);
        let transform_stride = (size_of::<ListUniform>() as u64).div_ceil(align) * align;
        let transform_slots = 16;
        let (transforms, list_group) =
            make_transforms(device, &list_layout, transform_slots, transform_stride);
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("thegn-gfx"),
            bind_group_layouts: &[Some(&bind_layout), Some(&list_layout)],
            immediate_size: 0,
        });
        let free_quad = wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4];
        let free_glyph =
            wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Uint32x4];
        let cell = wgpu::vertex_attr_array![0 => Uint32x4];
        let pipeline = |label: &str, source: &str, stride: u64, attrs: &[wgpu::VertexAttribute]| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(Cow::Owned(format!(
                    "{}\n{source}",
                    crate::shaders::COMMON
                ))),
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: stride,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: attrs,
                    })],
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let pipelines = [
            pipeline(
                "thegn-gfx quads",
                crate::shaders::QUAD,
                size_of::<QuadInstance>() as u64,
                &free_quad,
            ),
            pipeline(
                "thegn-gfx glyphs",
                crate::shaders::GLYPH,
                size_of::<GlyphInstance>() as u64,
                &free_glyph,
            ),
            pipeline(
                "thegn-gfx cell quads",
                crate::shaders::CELL_QUAD,
                size_of::<CellQuad>() as u64,
                &cell,
            ),
            pipeline(
                "thegn-gfx cell glyphs",
                crate::shaders::CELL_GLYPH,
                size_of::<CellGlyph>() as u64,
                &cell,
            ),
        ];
        let globals_value = Globals {
            viewport: [0.0; 2],
            contrast: DEFAULT_TEXT_CONTRAST,
            _pad: 0.0,
        };
        Self {
            pipelines,
            globals,
            globals_value,
            globals_written: None,
            bind_layout,
            bind_group,
            list_layout,
            transforms,
            transform_slots,
            transform_stride,
            list_group,
            mask_page,
            color_page,
            page_sizes: [atlas_size; 2],
            max_texture: device.limits().max_texture_dimension_2d,
            buffers: HashMap::new(),
            tracker: UploadTracker::default(),
            pins: PinTracker::default(),
            plan: UploadPlan::default(),
            order: Vec::new(),
            strips: Vec::new(),
        }
    }

    /// Set the glyph contrast: `0.0` blends coverage in pure linear light;
    /// `1.0` shapes it like sRGB-space blending (thinner light-on-dark text,
    /// heavier dark-on-light). [`DEFAULT_TEXT_CONTRAST`] by default. Takes
    /// effect on the next [`Self::prepare`]; glyphs flagged exact (box
    /// drawing, shades) are never affected.
    pub fn set_text_contrast(&mut self, contrast: f32) {
        self.globals_value.contrast = contrast.clamp(0.0, 2.0);
    }

    /// The current glyph contrast.
    pub fn text_contrast(&self) -> f32 {
        self.globals_value.contrast
    }

    fn sync_pages(&mut self, gpu: &Gpu, atlas: &GlyphAtlas, stats: &mut PrepareStats) {
        let want = [
            atlas.page_size(AtlasPage::Mask),
            atlas.page_size(AtlasPage::Color),
        ];
        if want == self.page_sizes {
            return;
        }
        if want[0] != self.page_sizes[0] {
            self.mask_page = page_texture(
                &gpu.device,
                "thegn-gfx atlas mask",
                wgpu::TextureFormat::R8Unorm,
                want[0],
            );
            stats.atlas_resizes += 1;
        }
        if want[1] != self.page_sizes[1] {
            self.color_page = page_texture(
                &gpu.device,
                "thegn-gfx atlas color",
                wgpu::TextureFormat::Rgba8UnormSrgb,
                want[1],
            );
            stats.atlas_resizes += 1;
        }
        self.page_sizes = want;
        self.bind_group = make_bind_group(
            &gpu.device,
            &self.bind_layout,
            &self.globals,
            &self.mask_page,
            &self.color_page,
        );
    }

    /// Write the viewport uniform for a `viewport` (physical px) target; no write
    /// when unchanged. [`Self::prepare`] calls it; call it again with the
    /// acquired texture's size when that differs.
    pub fn set_viewport(&mut self, gpu: &Gpu, viewport: (u32, u32)) {
        let g = Globals {
            viewport: [viewport.0 as f32, viewport.1 as f32],
            ..self.globals_value
        };
        self.globals_value = g;
        if self.globals_written != Some(g) {
            gpu.queue
                .write_buffer(&self.globals, 0, bytemuck::bytes_of(&g));
            self.globals_written = Some(g);
        }
    }

    /// The viewport last written to the globals uniform, `None` before the first
    /// write.
    pub fn viewport(&self) -> Option<(u32, u32)> {
        self.globals_written
            .map(|g| (g.viewport[0] as u32, g.viewport[1] as u32))
    }

    /// Upload what changed: the atlas pages' dirty strips (one write per shelf
    /// that gained glyphs, at most [`MAX_UPLOAD_STRIPS`] per page), the viewport
    /// uniform ([`Self::set_viewport`] can correct it after acquire), list
    /// uniforms, and the instance ranges of lists whose generation moved. Then
    /// publish which atlas shelves retained lists still draw from and start the
    /// atlas's next frame.
    pub fn prepare(
        &mut self,
        gpu: &Gpu,
        scene: &mut Scene,
        atlas: &mut GlyphAtlas,
        viewport: (u32, u32),
    ) -> PrepareStats {
        let mut stats = PrepareStats::default();
        atlas.clamp_max_size(self.max_texture);
        self.sync_pages(gpu, atlas, &mut stats);
        for page in [AtlasPage::Mask, AtlasPage::Color] {
            atlas.drain_dirty(page, MAX_UPLOAD_STRIPS, &mut self.strips);
            let (bytes, stride) = atlas.page_bytes(page);
            let bpp = atlas.bytes_per_texel(page);
            let tex = match page {
                AtlasPage::Mask => &self.mask_page,
                AtlasPage::Color => &self.color_page,
            };
            for r in &self.strips {
                let offset = (r.y * stride + r.x * bpp) as usize;
                gpu.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: r.x,
                            y: r.y,
                            z: 0,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    &bytes[offset..],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(stride),
                        rows_per_image: Some(r.h),
                    },
                    wgpu::Extent3d {
                        width: r.w,
                        height: r.h,
                        depth_or_array_layers: 1,
                    },
                );
                stats.atlas_writes += 1;
                stats.atlas_bytes += u64::from(r.w * r.h * bpp);
            }
        }
        self.set_viewport(gpu, viewport);

        self.tracker.plan(scene, &mut self.plan);
        for id in &self.plan.removed {
            self.buffers.remove(id);
            self.pins.remove(*id);
        }
        if self.tracker.slot_count() > self.transform_slots {
            self.transform_slots = self.tracker.slot_count().next_power_of_two();
            (self.transforms, self.list_group) = make_transforms(
                &gpu.device,
                &self.list_layout,
                self.transform_slots,
                self.transform_stride,
            );
            self.plan.transforms.clear();
            self.plan.transforms.extend(self.tracker.all_transforms());
        }
        for (slot, u) in &self.plan.transforms {
            gpu.queue.write_buffer(
                &self.transforms,
                u64::from(*slot) * self.transform_stride,
                bytemuck::bytes_of(u),
            );
            stats.transform_writes += 1;
        }
        for op in &self.plan.ops {
            let Some(list) = scene.list(op.list) else {
                continue;
            };
            let bufs = self.buffers.entry(op.list).or_default();
            let slot = &mut bufs.bufs[op.which.index()];
            let stride = op.which.stride();
            if let Some(cap) = op.realloc {
                *slot = Some(gpu.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("thegn-gfx instances"),
                    size: cap,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
            }
            if let Some(buf) = slot {
                let src =
                    &list.channel_bytes(op.which)[op.range.start * stride..op.range.end * stride];
                gpu.queue
                    .write_buffer(buf, (op.range.start * stride) as u64, src);
            }
        }
        // Counts track the list as it is now (a shrink writes no bytes).
        for (id, list) in scene.lists() {
            if let Some(b) = self.buffers.get_mut(&id) {
                for ch in Channel::ALL {
                    b.counts[ch.index()] = list.channel_len(ch) as u32;
                }
            }
        }
        for id in &self.plan.lists_changed {
            if let Some(list) = scene.list(*id) {
                self.pins.refresh(*id, list);
            }
        }
        if let Some([mask, color]) = self.pins.take_merged() {
            atlas.set_pins(mask, color);
        }
        atlas.advance_frame();
        stats.lists_uploaded = self.plan.lists_uploaded;
        stats.lists_skipped = self.plan.lists_skipped;
        stats.instance_bytes = self.plan.instance_bytes;
        stats
    }

    /// [`Self::render`] into `target`, with the viewport taken from the target
    /// itself so the two cannot disagree. Prefer this over passing a size.
    pub fn render_target(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &dyn RenderTarget,
        scene: &Scene,
        clear: Rgba,
    ) -> RenderStats {
        self.render(encoder, target.view(), scene, clear, target.size())
    }

    /// Encode one frame into `view` in a single render pass: clear, then
    /// every list in painter's order (its non-empty channels in order), each
    /// under its clip. Call [`Self::prepare`] first. `clear` is sRGB-encoded.
    /// `viewport` MUST be the size of `view`'s texture (a larger one makes the
    /// scissor rects out of bounds, a validation error); [`Self::render_target`]
    /// guarantees it.
    pub fn render(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        scene: &Scene,
        clear: Rgba,
        viewport: (u32, u32),
    ) -> RenderStats {
        let mut stats = RenderStats {
            passes: 1,
            ..Default::default()
        };
        let [r, g, b, a] = clear.0;
        let lin = |c: f32| f64::from(srgb_to_linear(c) * a);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("thegn-gfx frame"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: lin(r),
                        g: lin(g),
                        b: lin(b),
                        a: f64::from(a),
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_bind_group(0, &self.bind_group, &[]);
        scene.draw_order_into(&mut self.order);
        for id in &self.order {
            let (Some(list), Some(bufs), Some(slot)) = (
                scene.list(*id),
                self.buffers.get(id),
                self.tracker.slot(*id),
            ) else {
                continue;
            };
            if list.opacity <= 0.0 {
                continue;
            }
            let Some((x, y, w, h)) = scissor(list.clip, viewport) else {
                continue;
            };
            pass.set_scissor_rect(x, y, w, h);
            let offset = (u64::from(slot) * self.transform_stride) as u32;
            pass.set_bind_group(1, &self.list_group, &[offset]);
            for ch in Channel::ALL {
                let (Some(buf), count) = (&bufs.bufs[ch.index()], bufs.counts[ch.index()]) else {
                    continue;
                };
                if count == 0 {
                    continue;
                }
                pass.set_pipeline(&self.pipelines[pipeline_index(ch)]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..4, 0..count);
                stats.draw_calls += 1;
                stats.instances += count;
            }
        }
        stats
    }
}

/// Which of the four pipelines draws `ch`.
fn pipeline_index(ch: Channel) -> usize {
    match ch {
        Channel::Quads => 0,
        Channel::Glyphs => 1,
        Channel::CellBack | Channel::CellSel | Channel::CellFront => 2,
        Channel::CellGlyphs => 3,
    }
}

/// Clip ∩ viewport as an integer scissor; `None` when empty.
pub(crate) fn scissor(clip: Option<Rect>, (vw, vh): (u32, u32)) -> Option<(u32, u32, u32, u32)> {
    let c = clip.unwrap_or(Rect::new(0.0, 0.0, vw as f32, vh as f32));
    let x0 = c.x.floor().clamp(0.0, vw as f32) as u32;
    let y0 = c.y.floor().clamp(0.0, vh as f32) as u32;
    let x1 = (c.x + c.w).ceil().clamp(0.0, vw as f32) as u32;
    let y1 = (c.y + c.h).ceil().clamp(0.0, vh as f32) as u32;
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scissor_clamps_and_rejects_empty() {
        assert_eq!(scissor(None, (10, 20)), Some((0, 0, 10, 20)));
        assert_eq!(
            scissor(Some(Rect::new(-5.0, 2.0, 8.0, 100.0)), (10, 20)),
            Some((0, 2, 3, 18))
        );
        assert_eq!(
            scissor(Some(Rect::new(50.0, 0.0, 5.0, 5.0)), (10, 20)),
            None
        );
    }

    #[test]
    fn srgb_decode_endpoints() {
        assert_eq!(srgb_to_linear(0.0), 0.0);
        assert!((srgb_to_linear(1.0) - 1.0).abs() < 1e-6);
        assert!((srgb_to_linear(0.5) - 0.214).abs() < 1e-3);
    }
}
