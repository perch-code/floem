mod embolden;

use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::mpsc::sync_channel;

use anyhow::Result;
use floem_renderer::gpu_resources::GpuResources;
use floem_renderer::text::{Glyph, GlyphRunProps, NormalizedCoord, with_scale_context};
use floem_renderer::{Img, Renderer, tiny_skia};
use floem_vger_rs::defs::{LocalPoint, LocalRect, LocalSize};
use floem_vger_rs::{GlyphImage, Image, PaintIndex, PixelFormat, Vger};
use peniko::kurbo::{RoundedRect, RoundedRectRadii, Size, Stroke};
use peniko::{Blob, ImageData, LinearGradientPosition};
use peniko::{
    BrushRef, Color, GradientKind,
    kurbo::{Affine, Point, Rect, Shape},
};
use rustc_hash::{FxHashMap, FxHasher};
use swash::FontRef;
use wgpu::{
    Adapter, Device, DeviceType, Queue, StoreOp, Surface, SurfaceConfiguration, TextureFormat,
};

thread_local! {
    /// Caches `(font_blob_id, font_index) -> (valid_font, has_color_strikes)` so
    /// `draw_glyphs` does not re-parse `FontRef::from_index` on every glyph run hit.
    static FONT_INFO_CACHE: RefCell<FxHashMap<(u64, u32), (bool, bool)>> =
        RefCell::new(FxHashMap::default());
    /// Shares one `Vger` (and its glyph/color atlases + GPU scene buffers) across all
    /// windows created on the same `wgpu::Device` on the UI thread.
    static SHARED_VGERS: RefCell<Vec<(Device, Weak<RefCell<Vger>>)>> =
        const { RefCell::new(Vec::new()) };
}

fn shared_vger(
    device: &Arc<Device>,
    queue: &Arc<Queue>,
    texture_format: TextureFormat,
    scene_count: usize,
) -> Rc<RefCell<Vger>> {
    SHARED_VGERS.with_borrow_mut(|entries| {
        entries.retain(|(_, weak)| weak.strong_count() > 0);
        if let Some((_, weak)) = entries.iter().find(|(dev, _)| dev == device.as_ref())
            && let Some(vger) = weak.upgrade()
        {
            return vger;
        }
        let vger = Rc::new(RefCell::new(Vger::new_with_scene_count(
            device.clone(),
            queue.clone(),
            texture_format,
            scene_count,
        )));
        entries.push((device.as_ref().clone(), Rc::downgrade(&vger)));
        vger
    })
}

pub struct VgerRenderer {
    device: Arc<Device>,
    #[allow(unused)]
    queue: Arc<Queue>,
    surface: Option<Surface<'static>>,
    offscreen_target: Option<(u32, u32, wgpu::Texture, wgpu::TextureView)>,
    vger: Rc<RefCell<Vger>>,
    config: SurfaceConfiguration,
    scale: f64,
    transform: Affine,
    clips: Clips,
    /// Last scissor pushed to `self.vger` in the current frame (`None` = uninitialized,
    /// `Some(None)` = no scissor, `Some(Some(rr))` = scissored to `rr`).
    last_scissor: Option<Option<RoundedRect>>,
    /// Per-frame deduplication cache for solid `PaintIndex` entries in `vger`.
    solid_paints: FxHashMap<[u32; 4], PaintIndex>,
    /// The opacity of the layers pushed so far, multiplied together, with
    /// the product before each push. vger draws straight to its target and
    /// has no layers to composite, so a layer's alpha is multiplied into
    /// every paint drawn inside it instead.
    alpha: f32,
    alphas: Vec<f32>,
    capture: bool,
    font_embolden: f32,
    adapter: Adapter,
}

impl Drop for VgerRenderer {
    fn drop(&mut self) {
        let this_vger = Rc::downgrade(&self.vger);
        let is_last = Rc::strong_count(&self.vger) == 1;
        let _ = SHARED_VGERS.try_with(|entries| {
            if let Ok(mut entries) = entries.try_borrow_mut() {
                entries.retain(|(_, weak)| {
                    if is_last && weak.ptr_eq(&this_vger) {
                        false
                    } else {
                        weak.strong_count() > 0
                    }
                });
            }
        });
    }
}

impl VgerRenderer {
    pub fn new(
        gpu_resources: GpuResources,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
        scale: f64,
        font_embolden: f32,
    ) -> Result<Self> {
        let GpuResources {
            adapter,
            device,
            queue,
            ..
        } = gpu_resources;

        if adapter.get_info().device_type == DeviceType::Cpu {
            return Err(anyhow::anyhow!("only cpu adapter found"));
        }

        let mut required_downlevel_flags = wgpu::DownlevelFlags::empty();
        required_downlevel_flags.set(wgpu::DownlevelFlags::VERTEX_STORAGE, true);

        if !adapter
            .get_downlevel_capabilities()
            .flags
            .contains(required_downlevel_flags)
        {
            return Err(anyhow::anyhow!(
                "adapter doesn't support required downlevel flags"
            ));
        }

        let device = Arc::new(device);
        let queue = Arc::new(queue);

        let surface_caps = surface.get_capabilities(&adapter);
        let texture_format = surface_caps
            .formats
            .into_iter()
            .find(|it| matches!(it, TextureFormat::Rgba8Unorm | TextureFormat::Bgra8Unorm))
            .ok_or_else(|| anyhow::anyhow!("surface should support Rgba8Unorm or Bgra8Unorm"))?;

        let latency = match adapter.get_info().backend {
            wgpu::Backend::Vulkan => 2,
            _ => 1,
        };

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: texture_format,
            width,
            height,
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
            desired_maximum_frame_latency: latency,
        };
        surface.configure(&device, &config);

        let vger = shared_vger(&device, &queue, texture_format, latency as usize);

        Ok(Self {
            device,
            queue,
            surface: Some(surface),
            offscreen_target: None,
            vger,
            scale,
            config,
            transform: Affine::IDENTITY,
            clips: Clips::default(),
            last_scissor: None,
            solid_paints: FxHashMap::default(),
            alpha: 1.0,
            alphas: Vec::new(),
            capture: false,
            font_embolden,
            adapter,
        })
    }

    pub fn new_headless(
        gpu_resources: GpuResources,
        width: u32,
        height: u32,
        scale: f64,
        font_embolden: f32,
    ) -> Result<Self> {
        let GpuResources {
            adapter,
            device,
            queue,
            ..
        } = gpu_resources;

        if adapter.get_info().device_type == DeviceType::Cpu {
            return Err(anyhow::anyhow!("only cpu adapter found"));
        }

        let mut required_downlevel_flags = wgpu::DownlevelFlags::empty();
        required_downlevel_flags.set(wgpu::DownlevelFlags::VERTEX_STORAGE, true);

        if !adapter
            .get_downlevel_capabilities()
            .flags
            .contains(required_downlevel_flags)
        {
            return Err(anyhow::anyhow!(
                "adapter doesn't support required downlevel flags"
            ));
        }

        let device = Arc::new(device);
        let queue = Arc::new(queue);
        let texture_format = TextureFormat::Rgba8Unorm;
        let width = width.max(1);
        let height = height.max(1);

        let config = SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: texture_format,
            width,
            height,
            present_mode: wgpu::PresentMode::AutoVsync,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };

        let vger = shared_vger(&device, &queue, texture_format, 1);

        Ok(Self {
            device,
            queue,
            surface: None,
            offscreen_target: None,
            vger,
            scale,
            config,
            transform: Affine::IDENTITY,
            clips: Clips::default(),
            last_scissor: None,
            solid_paints: FxHashMap::default(),
            alpha: 1.0,
            alphas: Vec::new(),
            capture: false,
            font_embolden,
            adapter,
        })
    }

    pub fn resize(&mut self, width: u32, height: u32, scale: f64) {
        if width != self.config.width || height != self.config.height {
            self.config.width = width.max(1);
            self.config.height = height.max(1);
            if let Some(surface) = &self.surface {
                surface.configure(&self.device, &self.config);
            } else {
                self.offscreen_target = None;
            }
        }
        self.scale = scale;
    }

    pub fn set_scale(&mut self, scale: f64) {
        self.scale = scale;
    }

    pub fn size(&self) -> Size {
        Size::new(self.config.width as f64, self.config.height as f64)
    }
}

impl VgerRenderer {
    fn device_transform(&self) -> Affine {
        self.transform
    }

    fn scale_components(&self) -> (f64, f64, f64) {
        let coeffs = self.device_transform().as_coeffs();
        let scale_x = coeffs[0].hypot(coeffs[1]);
        let scale_y = coeffs[2].hypot(coeffs[3]);
        let uniform = (scale_x + scale_y) * 0.5;
        (scale_x, scale_y, uniform)
    }

    #[inline]
    fn active_clip_rect(&self) -> Rect {
        let surface_rect = Rect::new(
            0.0,
            0.0,
            self.config.width as f64,
            self.config.height as f64,
        );
        match self.clips.current() {
            Some(clip) => clip.rect().intersect(surface_rect),
            None => surface_rect,
        }
    }

    fn brush_to_paint<'b>(&mut self, brush: impl Into<BrushRef<'b>>) -> Option<PaintIndex> {
        let alpha = self.alpha;
        let vger_color = |color: Color| vger_color(color.multiply_alpha(alpha));
        let paint = match brush.into() {
            BrushRef::Solid(color) => {
                let c = vger_color(color);
                let key = [c.r.to_bits(), c.g.to_bits(), c.b.to_bits(), c.a.to_bits()];
                if let Some(&idx) = self.solid_paints.get(&key) {
                    return Some(idx);
                }
                let idx = self.vger.borrow_mut().color_paint(c);
                self.solid_paints.insert(key, idx);
                idx
            }
            BrushRef::Gradient(g) => match g.kind {
                GradientKind::Linear(LinearGradientPosition { start, end }) => {
                    let mut stops = g.stops.iter();
                    let first_stop = stops.next()?;
                    let second_stop = stops.next()?;
                    let inner_color = vger_color(first_stop.color.to_alpha_color());
                    let outer_color = vger_color(second_stop.color.to_alpha_color());
                    let start = floem_vger_rs::defs::LocalPoint::new(
                        start.x as f32 * first_stop.offset,
                        start.y as f32 * first_stop.offset,
                    );
                    let end = floem_vger_rs::defs::LocalPoint::new(
                        end.x as f32 * second_stop.offset,
                        end.y as f32 * second_stop.offset,
                    );
                    self.vger.borrow_mut().linear_gradient(
                        start,
                        end,
                        inner_color,
                        outer_color,
                        0.0,
                    )
                }
                GradientKind::Radial { .. } => return None,
                GradientKind::Sweep { .. } => return None,
            },
            BrushRef::Image(_) => return None,
        };
        Some(paint)
    }

    /// Draws a colour bitmap of `width` by `height` (RGBA) at the current
    /// layer alpha, through vger's glyph cache, keyed on `kind`, `hash` and
    /// the size.
    #[allow(clippy::too_many_arguments)]
    fn render_faded_bitmap(
        &mut self,
        x: f32,
        y: f32,
        kind: &str,
        hash: &[u8],
        width: u32,
        height: u32,
        rgba: impl FnOnce() -> Option<Vec<u8>>,
    ) {
        let mut hasher = FxHasher::default();
        kind.hash(&mut hasher);
        hash.hash(&mut hasher);
        let paint = self
            .brush_to_paint(Color::WHITE)
            .expect("solid white paint");
        self.vger.borrow_mut().render_glyph(
            x,
            y,
            hasher.finish(),
            0,
            width,
            (0, 0),
            height,
            || match rgba() {
                Some(data) => GlyphImage {
                    data: Blob::new(Arc::new(data)),
                    width,
                    height,
                    left: 0,
                    top: 0,
                    colored: true,
                },
                None => GlyphImage {
                    data: Blob::new(Arc::new([])),
                    width: 0,
                    height: 0,
                    left: 0,
                    top: 0,
                    colored: true,
                },
            },
            paint,
        );
    }

    fn vger_point(&self, point: Point) -> floem_vger_rs::defs::LocalPoint {
        let coeffs = self.device_transform().as_coeffs();

        let transformed_x = coeffs[0] * point.x + coeffs[2] * point.y + coeffs[4];
        let transformed_y = coeffs[1] * point.x + coeffs[3] * point.y + coeffs[5];

        floem_vger_rs::defs::LocalPoint::new(transformed_x as f32, transformed_y as f32)
    }

    fn vger_rect(&self, rect: Rect) -> floem_vger_rs::defs::LocalRect {
        let origin = rect.origin();
        let origin = self.vger_point(origin);

        let end = Point::new(rect.x1, rect.y1);
        let end = self.vger_point(end);

        let size = (end - origin).to_size();
        floem_vger_rs::defs::LocalRect::new(origin, size)
    }

    /// Points vger's one scissor at `clip`, in device pixels, or lifts it.
    fn set_scissor(&mut self, clip: Option<RoundedRect>) {
        if self.last_scissor == Some(clip) {
            return;
        }
        self.last_scissor = Some(clip);
        let Some(clip) = clip else {
            self.vger.borrow_mut().reset_scissor();
            return;
        };
        let rect = clip.rect();
        let origin = LocalPoint::new(rect.x0 as f32, rect.y0 as f32);
        let size = LocalSize::new(rect.width() as f32, rect.height() as f32);
        // vger rounds every corner by one radius: the top-left corner's,
        // as a single clip always has been.
        self.vger
            .borrow_mut()
            .scissor(LocalRect::new(origin, size), clip.radii().top_left as f32);
    }

    fn render_image(&mut self) -> Option<peniko::ImageBrush> {
        let bytes_per_pixel: u32 = 4;
        let height = self.config.height;
        let row_size = (self.config.width * bytes_per_pixel) as usize;
        let bytes_per_row = (self.config.width * bytes_per_pixel)
            .next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let texture_desc = wgpu::TextureDescriptor {
            size: wgpu::Extent3d {
                width: self.config.width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            label: Some("render_texture"),
            view_formats: &[wgpu::TextureFormat::Rgba8Unorm],
        };
        let texture = self.device.create_texture(&texture_desc);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let desc = wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: StoreOp::Store,
                },
                depth_slice: None,
            })],
            ..Default::default()
        };

        self.vger
            .borrow_mut()
            .encode_for_format(&desc, TextureFormat::Rgba8Unorm);

        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (bytes_per_row as u64 * height as u64),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        assert!(bytes_per_row.is_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT));

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: None,
                },
            },
            texture_desc.size,
        );
        let command_buffer = encoder.finish();
        self.queue.submit(Some(command_buffer));
        self.device.poll(wgpu::PollType::wait_indefinitely()).ok()?;

        let slice = buffer.slice(..);
        let (tx, rx) = sync_channel(1);
        slice.map_async(wgpu::MapMode::Read, move |r| tx.send(r).unwrap());

        loop {
            if let Ok(r) = rx.try_recv() {
                break r.ok()?;
            }
            if let wgpu::PollStatus::WaitSucceeded =
                self.device.poll(wgpu::PollType::wait_indefinitely()).ok()?
            {
                rx.recv().ok()?.ok()?;
                break;
            }
        }

        let mut cropped_buffer = Vec::with_capacity(row_size * height as usize);
        {
            let mapped = slice.get_mapped_range();
            let mut cursor = 0;
            for _ in 0..height {
                cropped_buffer.extend_from_slice(&mapped[cursor..(cursor + row_size)]);
                cursor += bytes_per_row as usize;
            }
        }

        Some(peniko::ImageBrush::new(ImageData {
            data: Blob::new(Arc::new(cropped_buffer)),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: peniko::ImageAlphaType::AlphaPremultiplied,
            width: self.config.width,
            height,
        }))
    }
}

impl Renderer for VgerRenderer {
    fn begin(&mut self, capture: bool) {
        self.capture = capture;
        self.transform = Affine::IDENTITY;
        self.clips.clear();
        self.last_scissor = Some(None);
        self.solid_paints.clear();
        self.alpha = 1.0;
        self.alphas.clear();
        self.vger
            .borrow_mut()
            .begin(self.config.width as f32, self.config.height as f32, 1.0);
    }

    fn stroke<'b, 's>(
        &mut self,
        shape: &impl Shape,
        brush: impl Into<BrushRef<'b>>,
        stroke: &'s Stroke,
    ) {
        let bounds = self.active_clip_rect();
        if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
            return;
        }
        let (_, _, scale) = self.scale_components();
        let width = (stroke.width * scale).round() as f32;
        let pad = width as f64 + 2.0;
        if let Some(rect) = shape.as_rect() {
            let p0 = self.vger_point(rect.origin());
            let p1 = self.vger_point(rect.origin() + rect.size().to_vec2());
            let (min_x, max_x) = (p0.x.min(p1.x) as f64, p0.x.max(p1.x) as f64);
            let (min_y, max_y) = (p0.y.min(p1.y) as f64, p0.y.max(p1.y) as f64);
            if max_x + pad < bounds.x0
                || max_y + pad < bounds.y0
                || min_x - pad > bounds.x1
                || min_y - pad > bounds.y1
            {
                return;
            }
            let Some(paint) = self.brush_to_paint(brush) else {
                return;
            };
            self.vger
                .borrow_mut()
                .stroke_rect(p0, p1, 0.0, width, paint);
            return;
        } else if let Some(rect) = shape.as_rounded_rect() {
            if rect.radii().top_left == rect.radii().top_right
                && rect.radii().top_left == rect.radii().bottom_left
                && rect.radii().top_left == rect.radii().bottom_right
            {
                let p0 = self.vger_point(rect.origin());
                let p1 = self.vger_point(rect.origin() + rect.rect().size().to_vec2());
                let (min_x, max_x) = (p0.x.min(p1.x) as f64, p0.x.max(p1.x) as f64);
                let (min_y, max_y) = (p0.y.min(p1.y) as f64, p0.y.max(p1.y) as f64);
                if max_x + pad < bounds.x0
                    || max_y + pad < bounds.y0
                    || min_x - pad > bounds.x1
                    || min_y - pad > bounds.y1
                {
                    return;
                }
                let Some(paint) = self.brush_to_paint(brush) else {
                    return;
                };
                let radius = (rect.radii().top_left * scale) as f32;
                self.vger
                    .borrow_mut()
                    .stroke_rect(p0, p1, radius, width, paint);
                return;
            }
        } else if let Some(line) = shape.as_line() {
            let p0 = self.vger_point(line.p0);
            let p1 = self.vger_point(line.p1);
            let (min_x, max_x) = (p0.x.min(p1.x) as f64, p0.x.max(p1.x) as f64);
            let (min_y, max_y) = (p0.y.min(p1.y) as f64, p0.y.max(p1.y) as f64);
            if max_x + pad < bounds.x0
                || max_y + pad < bounds.y0
                || min_x - pad > bounds.x1
                || min_y - pad > bounds.y1
            {
                return;
            }
            let Some(paint) = self.brush_to_paint(brush) else {
                return;
            };
            self.vger.borrow_mut().stroke_segment(p0, p1, width, paint);
            return;
        } else if let Some(circle) = shape.as_circle() {
            let center = self.vger_point(circle.center);
            let r = (circle.radius * scale) as f32;
            let r_pad = r as f64 + pad;
            if (center.x as f64) + r_pad < bounds.x0
                || (center.y as f64) + r_pad < bounds.y0
                || (center.x as f64) - r_pad > bounds.x1
                || (center.y as f64) - r_pad > bounds.y1
            {
                return;
            }
            let Some(paint) = self.brush_to_paint(brush) else {
                return;
            };
            self.vger
                .borrow_mut()
                .stroke_arc(center, r, width, 0.0, std::f32::consts::PI, paint);
            return;
        }

        let Some(paint) = self.brush_to_paint(brush) else {
            return;
        };

        let mut vger = self.vger.borrow_mut();
        for segment in shape.path_segments(0.001) {
            match segment {
                peniko::kurbo::PathSeg::Line(ln) => vger.stroke_segment(
                    self.vger_point(ln.p0),
                    self.vger_point(ln.p1),
                    width,
                    paint,
                ),
                peniko::kurbo::PathSeg::Quad(bez) => {
                    vger.stroke_bezier(
                        self.vger_point(bez.p0),
                        self.vger_point(bez.p1),
                        self.vger_point(bez.p2),
                        width,
                        paint,
                    );
                }

                peniko::kurbo::PathSeg::Cubic(cubic) => {
                    // Approximates the cubic curve (p0, p1, p2, p3) with a quadratic curve (p0, q1, p3)
                    let q1 = ((cubic.p1.to_vec2() + cubic.p2.to_vec2()) * 3.0
                        - cubic.p0.to_vec2()
                        - cubic.p3.to_vec2())
                        / 4.0;

                    vger.stroke_bezier(
                        self.vger_point(cubic.p0),
                        self.vger_point(q1.to_point()),
                        self.vger_point(cubic.p3),
                        width,
                        paint,
                    );
                }
            }
        }
    }

    fn fill<'b>(&mut self, path: &impl Shape, brush: impl Into<BrushRef<'b>>, blur_radius: f64) {
        let bounds = self.active_clip_rect();
        if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
            return;
        }
        let (_, _, scale) = self.scale_components();
        let pad = blur_radius * scale * 3.0 + 2.0;
        if let Some(rect) = path.as_rect() {
            let vrect = self.vger_rect(rect);
            let (min_x, max_x) = (
                vrect.min_x().min(vrect.max_x()) as f64,
                vrect.min_x().max(vrect.max_x()) as f64,
            );
            let (min_y, max_y) = (
                vrect.min_y().min(vrect.max_y()) as f64,
                vrect.min_y().max(vrect.max_y()) as f64,
            );
            if max_x + pad < bounds.x0
                || max_y + pad < bounds.y0
                || min_x - pad > bounds.x1
                || min_y - pad > bounds.y1
            {
                return;
            }
            let Some(paint) = self.brush_to_paint(brush) else {
                return;
            };
            self.vger
                .borrow_mut()
                .fill_rect(vrect, 0.0, paint, (blur_radius * scale) as f32);
            return;
        } else if let Some(rect) = path.as_rounded_rect() {
            if rect.radii().top_left == rect.radii().top_right
                && rect.radii().top_left == rect.radii().bottom_left
                && rect.radii().top_left == rect.radii().bottom_right
            {
                let vrect = self.vger_rect(rect.rect());
                let (min_x, max_x) = (
                    vrect.min_x().min(vrect.max_x()) as f64,
                    vrect.min_x().max(vrect.max_x()) as f64,
                );
                let (min_y, max_y) = (
                    vrect.min_y().min(vrect.max_y()) as f64,
                    vrect.min_y().max(vrect.max_y()) as f64,
                );
                if max_x + pad < bounds.x0
                    || max_y + pad < bounds.y0
                    || min_x - pad > bounds.x1
                    || min_y - pad > bounds.y1
                {
                    return;
                }
                let Some(paint) = self.brush_to_paint(brush) else {
                    return;
                };
                // Use `fill_rect` for uniform radii
                self.vger.borrow_mut().fill_rect(
                    vrect,
                    (rect.radii().top_left * scale) as f32,
                    paint,
                    (blur_radius * scale) as f32,
                );
                return;
            }
        } else if let Some(circle) = path.as_circle() {
            let center = self.vger_point(circle.center);
            let r = (circle.radius * scale) as f32;
            let r_pad = r as f64 + 2.0;
            if (center.x as f64) + r_pad < bounds.x0
                || (center.y as f64) + r_pad < bounds.y0
                || (center.x as f64) - r_pad > bounds.x1
                || (center.y as f64) - r_pad > bounds.y1
            {
                return;
            }
            let Some(paint) = self.brush_to_paint(brush) else {
                return;
            };
            self.vger.borrow_mut().fill_circle(center, r, paint);
            return;
        }

        let Some(paint) = self.brush_to_paint(brush) else {
            return;
        };

        let mut vger = self.vger.borrow_mut();
        let mut first = true;
        for segment in path.path_segments(0.001) {
            match segment {
                peniko::kurbo::PathSeg::Line(line) => {
                    if first {
                        first = false;
                        vger.move_to(self.vger_point(line.p0));
                    }
                    vger.quad_to(self.vger_point(line.p1), self.vger_point(line.p1));
                }
                peniko::kurbo::PathSeg::Quad(quad) => {
                    if first {
                        first = false;
                        vger.move_to(self.vger_point(quad.p0));
                    }
                    vger.quad_to(self.vger_point(quad.p1), self.vger_point(quad.p2));
                }
                peniko::kurbo::PathSeg::Cubic(cubic) => {
                    if first {
                        first = false;
                        vger.move_to(self.vger_point(cubic.p0));
                    }

                    // Approximates the cubic curve (p0, p1, p2, p3) with a quadratic curve (p0, q1, p3)
                    let q1 = ((cubic.p1.to_vec2() + cubic.p2.to_vec2()) * 3.0
                        - cubic.p0.to_vec2()
                        - cubic.p3.to_vec2())
                        / 4.0;
                    vger.quad_to(self.vger_point(q1.to_point()), self.vger_point(cubic.p3));
                }
            }
        }
        vger.fill(paint);
    }

    fn draw_glyphs<'a>(
        &mut self,
        origin: Point,
        props: &GlyphRunProps<'a>,
        glyphs: impl Iterator<Item = Glyph> + 'a,
    ) {
        let bounds = self.active_clip_rect();
        if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
            return;
        }
        if !matches!(props.brush, peniko::Brush::Solid(_)) {
            return;
        }

        let font = &props.font;
        let coeffs = props.transform.as_coeffs();
        let pos = self.device_transform() * (origin + Point::new(coeffs[4], coeffs[5]).to_vec2());
        // This assumes that text is axis-aligned.
        let (_, _, scale) = self.scale_components();
        let scale_f32 = scale as f32;

        let (valid_font, bitmaps) = FONT_INFO_CACHE.with(|cache| {
            let key = (font.data.id(), font.index);
            if let Some(&info) = cache.borrow().get(&key) {
                return info;
            }
            let info = match FontRef::from_index(font.data.data(), font.index as usize) {
                Some(font_ref) => (true, font_ref.color_strikes().next().is_some()),
                None => (false, false),
            };
            let mut cache = cache.borrow_mut();
            if cache.len() >= 256 {
                cache.clear();
            }
            cache.insert(key, info);
            info
        });
        if !valid_font {
            return;
        }

        let clip = self.clips.current().map(|clip| clip.rect());
        let embolden = scaled_embolden_strength(self.font_embolden, scale);
        let font_key = glyph_font_key(
            font.data.id(),
            font.index,
            props.normalized_coords,
            props.hint,
            embolden,
        );
        let Some(paint) = self.brush_to_paint(props.brush) else {
            return;
        };
        let skew = props
            .glyph_transform
            .map(|transform| transform.as_coeffs()[0].atan().to_degrees() as f32);
        let scaled_size_f32 = props.font_size * scale_f32;
        let scaled_font_size = scaled_size_f32.round() as u32;
        let synthesis_bits = skew.unwrap_or(0.0).to_bits() & 0xFFFF_FFFE;
        let pos_x = pos.x as f32;
        let pos_y = pos.y as f32;

        let margin = (scaled_size_f32 * 2.5).max(8.0);
        let min_x = bounds.x0 as f32 - margin;
        let min_y = bounds.y0 as f32 - margin;
        let max_y = bounds.y1 as f32 + margin;
        let max_x = match clip {
            Some(rect) => (rect.x1 as f32).min(self.config.width as f32 + margin),
            None => self.config.width as f32 + margin,
        };

        let mut font_ref_cache: Option<FontRef<'_>> = None;
        let mut vger = self.vger.borrow_mut();

        for glyph in glyphs {
            let glyph_x = pos_x + glyph.x * scale_f32;
            let glyph_y = pos_y + glyph.y * scale_f32;

            if glyph_x > max_x {
                break;
            }
            if glyph_x < min_x || glyph_y < min_y || glyph_y > max_y {
                continue;
            }

            let (x, y, x_bin) = if bitmaps {
                bitmap_raster_position(glyph_x, glyph_y)
            } else {
                glyph_raster_position(glyph_x, glyph_y)
            };
            let glyph_id = glyph.id as u16;

            vger.render_glyph(
                x,
                y,
                font_key,
                glyph_id,
                scaled_font_size,
                (x_bin, 0),
                synthesis_bits,
                || {
                    let font_ref = *font_ref_cache.get_or_insert_with(|| {
                        FontRef::from_index(font.data.data(), font.index as usize)
                            .expect("validated font ref")
                    });
                    let raster = GlyphRaster {
                        font: font_ref,
                        size: scaled_size_f32,
                        hint: props.hint,
                        coords: props.normalized_coords,
                        embolden,
                        skew,
                    };
                    raster.rasterize(glyph_id, x_bin)
                },
                paint,
            );
        }
    }

    fn draw_img(&mut self, img: Img<'_>, rect: Rect) {
        let bounds = self.active_clip_rect();
        if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
            return;
        }
        let transform = self.device_transform().as_coeffs();
        let (scale_x, scale_y, _) = self.scale_components();

        let origin = rect.origin();
        let transformed_x = transform[0] * origin.x + transform[2] * origin.y + transform[4];
        let transformed_y = transform[1] * origin.x + transform[3] * origin.y + transform[5];

        let x = transformed_x.round() as f32;
        let y = transformed_y.round() as f32;

        let width = (rect.width() * scale_x.abs()).round().max(1.0) as u32;
        let height = (rect.height() * scale_y.abs()).round().max(1.0) as u32;

        if (x + width as f32) < bounds.x0 as f32
            || (y + height as f32) < bounds.y0 as f32
            || x > bounds.x1 as f32
            || y > bounds.y1 as f32
        {
            return;
        }

        if self.alpha < 1.0 {
            // vger's image draw takes no paint. Its glyph draw does, and
            // fades a colour bitmap by the paint's alpha, so a faded image
            // goes in as a bitmap of its drawn size.
            let image = &img.img.image;
            self.render_faded_bitmap(x, y, "img", img.hash, width, height, || {
                let source = image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(
                    image.width,
                    image.height,
                    image.data.data(),
                )?;
                let resized = image::imageops::resize(
                    &source,
                    width,
                    height,
                    image::imageops::FilterType::Triangle,
                );
                Some(resized.into_raw())
            });
            return;
        }

        self.vger
            .borrow_mut()
            .render_image(x, y, img.hash, width, height, || {
                let data = img.img.image.data;
                let (width, height) = (img.img.image.width, img.img.image.height);

                Image {
                    width,
                    height,
                    data,
                    pixel_format: PixelFormat::Rgba,
                }
            });
    }

    fn draw_svg<'b>(
        &mut self,
        svg: floem_renderer::Svg<'b>,
        rect: Rect,
        brush: Option<impl Into<BrushRef<'b>>>,
    ) {
        let bounds = self.active_clip_rect();
        if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
            return;
        }
        let transform = self.device_transform().as_coeffs();
        let (scale_x, scale_y, _) = self.scale_components();

        let origin = rect.origin();
        let transformed_x = transform[0] * origin.x + transform[2] * origin.y + transform[4];
        let transformed_y = transform[1] * origin.x + transform[3] * origin.y + transform[5];

        let x = transformed_x.round() as f32;
        let y = transformed_y.round() as f32;

        let width = (rect.width() * scale_x.abs()).round().max(1.0) as u32;
        let height = (rect.height() * scale_y.abs()).round().max(1.0) as u32;

        if (x + width as f32) < bounds.x0 as f32
            || (y + height as f32) < bounds.y0 as f32
            || x > bounds.x1 as f32
            || y > bounds.y1 as f32
        {
            return;
        }

        let paint = brush.and_then(|b| self.brush_to_paint(b));
        let rasterize = || {
            let mut img = tiny_skia::Pixmap::new(width, height).unwrap();

            let svg_scale = (width as f32 / svg.tree.size().width())
                .min(height as f32 / svg.tree.size().height());

            let final_scale_x = svg_scale;
            let final_scale_y = svg_scale;

            let transform = tiny_skia::Transform::from_scale(final_scale_x, final_scale_y);

            resvg::render(svg.tree, transform, &mut img.as_mut());

            img.take()
        };

        if paint.is_none() && self.alpha < 1.0 {
            // A recoloured SVG fades through its paint; one in its own
            // colours has none, so it goes in as a faded bitmap.
            self.render_faded_bitmap(x, y, "svg", svg.hash, width, height, || Some(rasterize()));
            return;
        }

        self.vger
            .borrow_mut()
            .render_svg(x, y, svg.hash, width, height, rasterize, paint);
    }

    fn set_transform(&mut self, transform: Affine) {
        self.transform = transform;
    }

    fn set_z_index(&mut self, z_index: i32) {
        self.vger.borrow_mut().set_z_index(z_index);
    }

    fn clip(&mut self, shape: &impl Shape) {
        let (rect, radii) = if let Some(rect) = shape.as_rect() {
            (rect, RoundedRectRadii::from_single_radius(0.0))
        } else if let Some(rect) = shape.as_rounded_rect() {
            (rect.rect(), rect.radii())
        } else {
            (
                shape.bounding_box(),
                RoundedRectRadii::from_single_radius(0.0),
            )
        };

        let (_, _, scale) = self.scale_components();
        let rect = self.device_transform().transform_rect_bbox(rect);
        let radii = RoundedRectRadii::new(
            radii.top_left * scale,
            radii.top_right * scale,
            radii.bottom_right * scale,
            radii.bottom_left * scale,
        );
        let clip = self.clips.push(RoundedRect::from_rect(rect, radii));
        self.set_scissor(Some(clip));
    }

    fn clear_clip(&mut self) {
        let clip = self.clips.pop();
        self.set_scissor(clip);
    }

    fn finish(&mut self) -> Option<peniko::ImageBrush> {
        if self.capture {
            self.render_image()
        } else if let Some(surface) = &self.surface {
            let frame = match surface.get_current_texture() {
                Ok(frame) => frame,
                Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                    surface.configure(&self.device, &self.config);
                    return None;
                }
                _ => return None,
            };
            let texture_view = frame
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            let desc = wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &texture_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            };

            self.vger
                .borrow_mut()
                .encode_for_format(&desc, self.config.format);
            frame.present();
            None
        } else {
            let (w, h) = (self.config.width, self.config.height);
            let needs_alloc = self
                .offscreen_target
                .as_ref()
                .is_none_or(|(tw, th, _, _)| *tw != w || *th != h);
            if needs_alloc {
                let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                    size: wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    label: Some("headless_offscreen_target"),
                    view_formats: &[TextureFormat::Rgba8Unorm],
                });
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                self.offscreen_target = Some((w, h, texture, view));
            }
            let view = &self.offscreen_target.as_ref().unwrap().3;
            let desc = wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            };
            self.vger
                .borrow_mut()
                .encode_for_format(&desc, TextureFormat::Rgba8Unorm);
            let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
            None
        }
    }

    /// Fades what is drawn until the matching [`pop_layer`] by `alpha`.
    ///
    /// vger has no layers, so the blend mode and the clip are ignored and
    /// the contents are not flattened first: where two children inside a
    /// faded view overlap, the one behind shows through.
    ///
    /// [`pop_layer`]: Renderer::pop_layer
    fn push_layer(
        &mut self,
        _blend: impl Into<peniko::BlendMode>,
        alpha: f32,
        _transform: Affine,
        _clip: &impl Shape,
    ) {
        self.alphas.push(self.alpha);
        self.alpha *= alpha.clamp(0.0, 1.0);
    }

    fn pop_layer(&mut self) {
        if let Some(alpha) = self.alphas.pop() {
            self.alpha = alpha;
        }
    }

    fn debug_info(&self) -> String {
        use std::fmt::Write;

        let mut out = String::new();
        writeln!(out, "name: Vger").ok();
        writeln!(out, "info: {:#?}", self.adapter.get_info()).ok();

        out
    }
}

fn vger_color(color: Color) -> floem_vger_rs::Color {
    floem_vger_rs::Color {
        r: color.components[0],
        g: color.components[1],
        b: color.components[2],
        a: color.components[3],
    }
}

fn scaled_embolden_strength(font_embolden: f32, scale: f64) -> f32 {
    font_embolden * scale as f32
}

/// The font id a glyph is cached under. vger keys its atlas on this id,
/// the glyph, the size, the subpixel bin and the synthesis bits, so
/// everything else that shapes a bitmap is folded in here: the face
/// index, without which Regular and Bold from one .ttc collapse into one
/// entry and whichever drew first wins; the variation coordinates, without
/// which every weight and optical size of a variable font does the same;
/// and hinting.
fn glyph_font_key(
    blob_id: u64,
    index: u32,
    coords: &[NormalizedCoord],
    hint: bool,
    embolden: f32,
) -> u64 {
    let mut hasher = FxHasher::default();
    blob_id.hash(&mut hasher);
    index.hash(&mut hasher);
    coords.hash(&mut hasher);
    hint.hash(&mut hasher);
    embolden.to_bits().hash(&mut hasher);
    hasher.finish()
}

/// The clips in force while a frame paints, outermost first, in device
/// pixels.
///
/// vger has one scissor. Setting it for a clip used to replace the clip
/// around it, and clearing it left no clip at all, so a clip only held
/// until the first clip inside it came and went: after a clipped view in
/// a scroll, the rest of the scroll's content painted past its viewport,
/// and an image that clips itself painted past the rounded clip around
/// it. Here each clip is cut to the one it is in, and clearing it puts
/// that one back, as the other renderers' clip stacks do.
#[derive(Default)]
struct Clips(Vec<RoundedRect>);

impl Clips {
    /// Pushes `clip` cut to the innermost clip, and returns what it became.
    fn push(&mut self, clip: RoundedRect) -> RoundedRect {
        let clip = match self.current() {
            Some(outer) => cut(clip, outer),
            None => clip,
        };
        self.0.push(clip);
        clip
    }

    /// Pops the innermost clip, and returns the one it was in.
    fn pop(&mut self) -> Option<RoundedRect> {
        self.0.pop();
        self.current()
    }

    fn current(&self) -> Option<RoundedRect> {
        self.0.last().copied()
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

/// The part of `inner` inside `outer`. A corner of it keeps the radius of
/// the clip it is a corner of, the larger one where it is a corner of
/// both, and is square where one clip cuts the other.
fn cut(inner: RoundedRect, outer: RoundedRect) -> RoundedRect {
    let rect = inner.rect().intersect(outer.rect());
    let mut kept = [0.0; 4];
    for clip in [inner, outer] {
        let (theirs, radii) = (corners(clip.rect()), clip.radii());
        let radii = [
            radii.top_left,
            radii.top_right,
            radii.bottom_right,
            radii.bottom_left,
        ];
        for (i, corner) in corners(rect).into_iter().enumerate() {
            if corner.distance(theirs[i]) < 1e-3 {
                kept[i] = f64::max(kept[i], radii[i]);
            }
        }
    }
    let [top_left, top_right, bottom_right, bottom_left] = kept;
    RoundedRect::from_rect(
        rect,
        RoundedRectRadii::new(top_left, top_right, bottom_right, bottom_left),
    )
}

/// Top left, top right, bottom right, bottom left.
fn corners(rect: Rect) -> [Point; 4] {
    [
        Point::new(rect.x0, rect.y0),
        Point::new(rect.x1, rect.y0),
        Point::new(rect.x1, rect.y1),
        Point::new(rect.x0, rect.y1),
    ]
}

/// Where a glyph whose origin is at `(x, y)` is drawn from, in whole
/// device pixels, and the quarter of a pixel it is rasterized at across,
/// which is also its subpixel bin in vger's atlas.
///
/// Across, the glyph keeps its position to the nearest quarter pixel, so
/// a line keeps the spacing it was laid out with. The whole pixel is the
/// one at or left of that quarter, for a position left of zero as for
/// one right of it: `fract()` is negative there, and paired with
/// `floor()` it put a glyph a pixel away from where its bin said.
///
/// Down, the baseline is rounded to a whole pixel, as it was before text
/// was laid out with parley. Every glyph on a line shares its y, so they
/// all land on one row, and a stroke along the baseline or the x-height
/// covers a row of pixels rather than half of two.
fn glyph_raster_position(x: f32, y: f32) -> (f32, f32, u8) {
    let quarters = (x * 4.0).round();
    let whole = (quarters / 4.0).floor();
    let bin = (quarters - whole * 4.0) as u8;
    (whole, y.round(), bin)
}

/// Where a glyph from a font of color bitmaps, an emoji, whose origin is
/// at `(x, y)` is drawn from: the nearest whole device pixel each way, in
/// the first bin. swash draws a bitmap where it is asked to, whatever
/// quarter of a pixel it is asked for, so the pixel `glyph_raster_position`
/// leaves it at, the one left of its quarter, put it up to three quarters
/// of a pixel left of where it was laid out.
fn bitmap_raster_position(x: f32, y: f32) -> (f32, f32, u8) {
    (x.round(), y.round(), 0)
}

/// What a run's glyph bitmaps are rasterized with, besides the glyph and
/// its subpixel bin.
struct GlyphRaster<'a> {
    font: FontRef<'a>,
    size: f32,
    hint: bool,
    coords: &'a [NormalizedCoord],
    embolden: f32,
    skew: Option<f32>,
}

impl GlyphRaster<'_> {
    /// The glyph's bitmap for vger to cache and place, rasterized `x_bin`
    /// quarters of a pixel right of its origin. It depends on the bin
    /// alone, not on the position that asked for it: vger keeps the first
    /// bitmap made for a bin and hands it to every later draw in that bin.
    /// Nothing is offset down, the baseline being on a whole pixel
    /// already; should it ever be, swash's y axis points up.
    fn rasterize(&self, glyph_id: u16, x_bin: u8) -> GlyphImage {
        let image = with_scale_context(|ctx| {
            let mut scaler = ctx
                .builder(self.font)
                .size(self.size)
                .hint(self.hint)
                .normalized_coords(self.coords)
                .build();
            let transform = self.skew.map(|angle| {
                swash::zeno::Transform::skew(
                    swash::zeno::Angle::from_degrees(angle),
                    swash::zeno::Angle::ZERO,
                )
            });
            embolden::render_glyph(
                &mut scaler,
                glyph_id,
                swash::zeno::Vector::new(f32::from(x_bin) / 4.0, 0.0),
                self.embolden,
                transform,
            )
        });
        match image {
            Some(img) => GlyphImage {
                colored: img.content != swash::scale::image::Content::Mask,
                data: img.data.into(),
                width: img.placement.width,
                height: img.placement.height,
                left: img.placement.left,
                top: img.placement.top,
            },
            None => GlyphImage {
                data: Blob::new(Arc::new([])),
                width: 0,
                height: 0,
                left: 0,
                top: 0,
                colored: false,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;

    use peniko::kurbo::{Rect, RoundedRect, RoundedRectRadii};
    use swash::FontRef;

    use super::{
        Clips, GlyphRaster, glyph_font_key, glyph_raster_position, scaled_embolden_strength,
    };

    const FIRA_SANS: &[u8] = include_bytes!("../../examples/webgpu/fonts/FiraSans-Medium.ttf");

    fn fira_sans() -> FontRef<'static> {
        FontRef::from_index(FIRA_SANS, 0).unwrap()
    }

    fn raster(font: FontRef<'_>) -> GlyphRaster<'_> {
        GlyphRaster {
            font,
            size: 14.0,
            hint: false,
            coords: &[],
            embolden: 0.0,
            skew: None,
        }
    }

    /// The glyph drawn at `(x, y)` as `draw_glyphs` draws it, a bitmap
    /// vger places `left` right of and `top` above the pixel it is given:
    /// the screen rows its ink covers, and where its ink starts across on
    /// its middle row. A vertical edge covers the first pixel it crosses
    /// by the part of it right of the edge, so that pixel's coverage
    /// places the edge within it.
    fn drawn(raster: &GlyphRaster, glyph: u16, x: f32, y: f32) -> (RangeInclusive<i32>, f32) {
        let (px, py, bin) = glyph_raster_position(x, y);
        let image = raster.rasterize(glyph, bin);
        let top = py as i32 - image.top;
        let rows: Vec<&[u8]> = image.data.data().chunks(image.width as usize).collect();
        let inked: Vec<i32> = (0..rows.len())
            .filter(|&r| rows[r].iter().any(|&a| a > 0))
            .map(|r| top + r as i32)
            .collect();
        let middle = rows[rows.len() / 2];
        let first = middle.iter().position(|&a| a > 0).unwrap();
        let edge = px + image.left as f32 + first as f32 + 1.0 - f32::from(middle[first]) / 255.0;
        (inked[0]..=inked[inked.len() - 1], edge)
    }

    #[test]
    fn faces_of_one_file_and_settings_of_one_face_cache_apart() {
        let regular = glyph_font_key(7, 0, &[], false, 0.0);
        assert_eq!(regular, glyph_font_key(7, 0, &[], false, 0.0));
        // Bold is another face in the same collection.
        assert_ne!(regular, glyph_font_key(7, 1, &[], false, 0.0));
        // Another weight, or optical size, of a variable face.
        assert_ne!(regular, glyph_font_key(7, 0, &[8192], false, 0.0));
        assert_ne!(
            glyph_font_key(7, 0, &[8192, 0], false, 0.0),
            glyph_font_key(7, 0, &[0, 8192], false, 0.0)
        );
        assert_ne!(regular, glyph_font_key(7, 0, &[], true, 0.0));
        assert_ne!(regular, glyph_font_key(8, 0, &[], false, 0.0));
        // Embolden strength (e.g. different DPI scale across windows) caches apart.
        assert_ne!(regular, glyph_font_key(7, 0, &[], false, 0.25));
    }

    fn clip(x0: f64, y0: f64, x1: f64, y1: f64, radius: f64) -> RoundedRect {
        RoundedRect::new(x0, y0, x1, y1, radius)
    }

    /// A scroll's viewport with a clipped view in it, then a sibling after
    /// it: the view's clip is cut to the viewport, and clearing it puts
    /// the viewport back for the sibling rather than lifting every clip.
    #[test]
    fn clearing_a_nested_clip_restores_the_one_around_it() {
        let mut clips = Clips::default();
        let viewport = clip(0.0, 100.0, 400.0, 800.0, 0.0);
        assert_eq!(clips.push(viewport), viewport);

        let inner = clips.push(clip(10.0, 90.0, 50.0, 130.0, 0.0));
        assert_eq!(inner.rect(), Rect::new(10.0, 100.0, 50.0, 130.0));

        assert_eq!(clips.pop(), Some(viewport));
        assert_eq!(clips.current(), Some(viewport));
        assert_eq!(clips.pop(), None);
        assert_eq!(
            clips.pop(),
            None,
            "an extra clear lifts nothing it should not"
        );
    }

    /// An image that clips itself to its own box, inside a circular clip
    /// of the same box: the circle holds.
    #[test]
    fn a_clip_inside_a_rounded_clip_of_the_same_box_stays_round() {
        let mut clips = Clips::default();
        clips.push(clip(10.0, 10.0, 32.0, 32.0, 11.0));
        let image = clips.push(clip(10.0, 10.0, 32.0, 32.0, 0.0));
        assert_eq!(image.rect(), Rect::new(10.0, 10.0, 32.0, 32.0));
        assert_eq!(image.radii(), RoundedRectRadii::from_single_radius(11.0));
    }

    /// Where one clip cuts another, the cut corners are square and the
    /// whole ones keep their radius.
    #[test]
    fn a_cut_clip_keeps_only_its_whole_corners_rounded() {
        let mut clips = Clips::default();
        clips.push(clip(0.0, 0.0, 400.0, 50.0, 0.0));
        let avatar = clips.push(clip(10.0, 40.0, 32.0, 62.0, 11.0));
        assert_eq!(avatar.rect(), Rect::new(10.0, 40.0, 32.0, 50.0));
        assert_eq!(avatar.radii(), RoundedRectRadii::new(5.0, 5.0, 0.0, 0.0));
    }

    #[test]
    fn embolden_strength_scales_with_raster_scale() {
        assert!((scaled_embolden_strength(0.2, 1.5) - 0.3).abs() < f32::EPSILON);
        assert_eq!(scaled_embolden_strength(0.2, 0.0), 0.0);
    }

    #[test]
    fn a_glyph_is_placed_at_its_nearest_quarter_across_and_whole_pixel_down() {
        assert_eq!(glyph_raster_position(10.3, 40.4), (10.0, 40.0, 1));
        assert_eq!(glyph_raster_position(10.9, 40.6), (11.0, 41.0, 0));
        // Left of zero and above it, where `fract()` is negative.
        assert_eq!(glyph_raster_position(-3.7, -3.6), (-4.0, -4.0, 1));
        assert_eq!(glyph_raster_position(-3.3, -3.4), (-4.0, -3.0, 3));
        for step in -2000..2000 {
            let x = step as f32 / 100.0;
            let (whole, _, bin) = glyph_raster_position(x, 0.0);
            assert!(bin < 4, "{x}: bin {bin}");
            let placed = whole + f32::from(bin) / 4.0;
            assert!(
                (placed - x).abs() <= 0.125 + 1e-4,
                "{x}: placed at {placed}"
            );
        }
    }

    /// An emoji's bitmap starts within half a pixel of where it was laid
    /// out. Left at the pixel left of its quarter, as an outline is, it
    /// could start three quarters of a pixel left of it, a whole pixel
    /// in a label centred half a pixel off.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_emoji_is_drawn_from_the_nearest_whole_pixel() {
        let data = std::fs::read("/System/Library/Fonts/Apple Color Emoji.ttc").unwrap();
        let font = FontRef::from_index(&data, 0).unwrap();
        let glyph = font.charmap().map('👀');
        let raster = raster(font);
        for x in [10.0, 10.3, 10.5, 10.7, -3.7] {
            let (px, _, bin) = bitmap_raster_position(x, 40.0);
            let image = raster.rasterize(glyph, bin);
            assert!(image.colored, "no color bitmap for the emoji");
            let left = px + image.left as f32;
            assert!(
                (left - x).abs() <= 0.5,
                "laid out at {x}, drawn from {left}"
            );
        }
    }

    #[test]
    fn a_glyph_sits_on_its_baseline_rounded_to_a_whole_pixel() {
        let font = fira_sans();
        let raster = raster(font);
        let stem = font.charmap().map('I');
        // An I stands on the baseline, so its last row of ink is the one
        // just above the baseline rounded, on the screen and above its top
        // alike. Each draw here makes the bitmap it uses, as the first
        // draw in a bin does in vger's atlas; before, a bitmap made above
        // the top came out a pixel lower than one made on the screen.
        for y in [40.0, 40.25, 40.4, 40.6, 40.75, -3.4, -3.6, -4.0] {
            let (rows, _) = drawn(&raster, stem, 10.0, y);
            assert_eq!(*rows.end(), y.round() as i32 - 1, "baseline at {y}");
        }
    }

    #[test]
    fn a_glyph_keeps_its_quarter_pixel_across() {
        let font = fira_sans();
        let raster = raster(font);
        let stem = font.charmap().map('I');
        for x in [10.0, -4.0] {
            let (_, at) = drawn(&raster, stem, x, 20.0);
            for quarter in 1..=4 {
                let along = quarter as f32 / 4.0;
                let (_, moved) = drawn(&raster, stem, x + along, 20.0);
                assert!(
                    (moved - at - along).abs() < 0.02,
                    "{x} + {along}: the stem moved {}",
                    moved - at
                );
            }
        }
    }
}
