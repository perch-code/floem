//! Paint context and state for rendering views.
//!
//! This module contains the types used during the paint phase:
//! - [`PaintCx`] - Context for painting views
//! - [`PaintState`] - State for the renderer (pending or initialized)
//! - [`Renderer`] - Backend renderer abstraction

pub mod border_path_iter;
pub mod renderer;

pub use border_path_iter::{BorderPath, BorderPathEvent};
pub use renderer::Renderer;

use floem_renderer::Renderer as FloemRenderer;
use floem_renderer::gpu_resources::{GpuResourceError, GpuResources};
use peniko::Mix;
use peniko::kurbo::{Affine, Point, Rect, RoundedRect, Shape, Size};
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use understory_box_tree::NodeFlags;
use winit::window::Window;

#[cfg(feature = "crossbeam")]
use crossbeam::channel::Receiver;
#[cfg(not(feature = "crossbeam"))]
use std::sync::mpsc::Receiver;

use crate::ElementId;
use crate::style::FontSizeCx;
use crate::view::ViewId;
use crate::view::stacking::{StackingContextItem, collect_stacking_context_items_into};
use crate::view::{VIEW_STORAGE, paint_bg, paint_border, paint_outline};
use crate::window::state::WindowState;

std::thread_local! {
    /// Holds the ID of a View being painted very briefly if it is being rendered as
    /// a moving drag image.  Since that is a relatively unusual thing to need, it
    /// makes more sense to use a thread local for it and avoid cluttering the fields
    /// and memory footprint of PaintCx or PaintState or ViewId with a field for it.
    /// This is ephemerally set before paint calls that are painting the view in a
    /// location other than its natural one for purposes of drag and drop.
    pub(crate) static CURRENT_DRAG_PAINTING_ID : std::cell::Cell<Option<ElementId>> = const { std::cell::Cell::new(None) };

    /// Paint order tracker for testing purposes.
    /// When enabled, records the ViewIds in the order they are painted.
    /// This is used by HeadlessHarness to verify paint order in tests.
    static PAINT_ORDER_TRACKER: std::cell::RefCell<PaintOrderTracker> = const { std::cell::RefCell::new(PaintOrderTracker::new()) };
}

/// Tracker for paint order, used in testing to verify views are painted in the correct order.
#[derive(Default)]
pub struct PaintOrderTracker {
    enabled: bool,
    order: Vec<ViewId>,
}

impl PaintOrderTracker {
    const fn new() -> Self {
        Self {
            enabled: false,
            order: Vec::new(),
        }
    }

    fn record(&mut self, id: ViewId) {
        if self.enabled {
            self.order.push(id);
        }
    }
}

/// Enable paint order tracking. When enabled, all painted ViewIds are recorded in order.
pub fn enable_paint_order_tracking() {
    PAINT_ORDER_TRACKER.with(|tracker| {
        let mut t = tracker.borrow_mut();
        t.enabled = true;
        t.order.clear();
    });
}

/// Disable paint order tracking.
pub fn disable_paint_order_tracking() {
    PAINT_ORDER_TRACKER.with(|tracker| {
        tracker.borrow_mut().enabled = false;
    });
}

/// Clear the recorded paint order without disabling tracking.
pub fn clear_paint_order() {
    PAINT_ORDER_TRACKER.with(|tracker| {
        tracker.borrow_mut().order.clear();
    });
}

/// Get a copy of the recorded paint order.
pub fn get_paint_order() -> Vec<ViewId> {
    PAINT_ORDER_TRACKER.with(|tracker| tracker.borrow().order.clone())
}

/// Check if paint order tracking is enabled.
pub fn is_paint_order_tracking_enabled() -> bool {
    PAINT_ORDER_TRACKER.with(|tracker| tracker.borrow().enabled)
}

/// Record a view being painted (internal use).
#[inline]
fn record_paint(id: ViewId) {
    PAINT_ORDER_TRACKER.with(|tracker| {
        tracker.borrow_mut().record(id);
    });
}

/// Global paint context - holds shared state for entire paint pass
/// Similar to GlobalEventCx in event dispatch
pub struct GlobalPaintCx<'a> {
    pub window_state: &'a mut WindowState,
    pub(crate) paint_state: &'a mut PaintState,
    pub gpu_resources: Option<GpuResources>,
    pub window: Arc<dyn Window>,
    /// Whether to record paint order for testing. Cached from thread-local at creation.
    pub(crate) record_paint_order: bool,
}

/// Per-target paint context - created for each visual node
/// Similar to EventCx in event dispatch
pub struct PaintCx<'a> {
    /// Reference to global paint state
    pub window_state: &'a mut WindowState,
    paint_state: &'a mut PaintState,
    /// The target visual node being painted (CRITICAL for views with multiple visuals)
    pub target_id: ElementId,
    /// World transform for this visual node (from box tree)
    pub world_transform: Affine,
    /// Local layout bounds for this visual node (from box tree)
    pub layout_rect_local: peniko::kurbo::Rect,
    /// Optional clip for this visual node (from box tree)
    pub clip: Option<RoundedRect>,
    pub font_size_cx: FontSizeCx,
}

pub(crate) enum PaintOrPost {
    Paint(ElementId),
    Post(ElementId),
}

/// Collect VisualIds in paint order (depth-first, z-index sorted) without recursion.
pub(crate) fn collect_visual_order(
    root_element_id: ElementId,
    box_tree: &mut crate::BoxTree,
    paint_order: &mut Vec<PaintOrPost>,
    is_drag_preview: bool,
    skip_element_id: Option<ElementId>,
    viewport: Rect,
    has_fixed_elements: bool,
) {
    enum TraversalStep {
        Visit(ElementId),
        Post(ElementId),
    }

    let can_prune_clipped = !is_drag_preview && !has_fixed_elements;

    let mut stack = Vec::with_capacity(64);
    let mut stacking_scratch: Vec<StackingContextItem> = Vec::new();
    stack.push(TraversalStep::Visit(root_element_id));

    while let Some(step) = stack.pop() {
        match step {
            TraversalStep::Visit(element_id) => {
                // Skip specific element and subtree when not drag preview
                if !is_drag_preview && Some(element_id) == skip_element_id {
                    continue;
                }

                // If hidden skip this element and the subtree
                if box_tree
                    .flags(element_id.0)
                    .is_none_or(|f| !f.contains(NodeFlags::VISIBLE))
                {
                    continue;
                }

                let world_bounds = if is_drag_preview {
                    None
                } else {
                    box_tree.world_bounds(element_id.0)
                };
                let paints_this_node =
                    is_drag_preview || world_bounds.is_none_or(|bounds| bounds.area() != 0.0);

                // If this node clips on both axes and its clipped world bounds are
                // empty (or completely outside the viewport), no descendant can paint
                // inside the window (assuming no position:fixed descendants).
                let prune_children = can_prune_clipped
                    && world_bounds.is_some_and(|bounds| {
                        let outside = bounds.area() == 0.0
                            || bounds.x1 <= viewport.x0
                            || bounds.y1 <= viewport.y0
                            || bounds.x0 >= viewport.x1
                            || bounds.y0 >= viewport.y1;
                        outside
                            && box_tree
                                .local_clip(element_id.0)
                                .flatten()
                                .is_some_and(|rr| {
                                    let r = rr.rect();
                                    r.x0.is_finite()
                                        && r.x1.is_finite()
                                        && r.y0.is_finite()
                                        && r.y1.is_finite()
                                })
                    });

                if paints_this_node {
                    paint_order.push(PaintOrPost::Paint(element_id));
                    // Keep Paint/Post paired for the same node. If a node is culled
                    // (e.g. zero world bounds), emitting Post without Paint can pop clip
                    // state that belongs to an ancestor and corrupt sibling paint order.
                    stack.push(TraversalStep::Post(element_id));
                }

                if prune_children {
                    continue;
                }

                // Push children in reverse so they are visited in forward order.
                // Fast-path 0 and 1 children (true for ~85% of nodes) to avoid
                // z-index lookups and scratch vec writes.
                let box_children = box_tree.children_of(element_id.0);
                match box_children.len() {
                    0 => {}
                    1 => {
                        if let Some(child_element_id) = box_tree.element_id_of(box_children[0]) {
                            stack.push(TraversalStep::Visit(child_element_id));
                        }
                    }
                    _ => {
                        collect_stacking_context_items_into(
                            element_id,
                            box_tree,
                            &mut stacking_scratch,
                        );
                        for item in stacking_scratch.iter().rev() {
                            stack.push(TraversalStep::Visit(item.element_id));
                        }
                    }
                }
            }
            TraversalStep::Post(element_id) => paint_order.push(PaintOrPost::Post(element_id)),
        }
    }
}

const POST_CLEAR_CLIP: u8 = 1 << 0;
const POST_POP_LAYER: u8 = 1 << 1;
const POST_OUTLINE: u8 = 1 << 2;
const POST_VIEW_HOOK: u8 = 1 << 3;

static BORDER_STROKE_BLOOM: std::sync::LazyLock<u128> = std::sync::LazyLock::new(|| {
    use crate::style::{BorderBottom, BorderLeft, BorderRight, BorderTop, StyleProp};
    BorderLeft::key().bloom_bit()
        | BorderTop::key().bloom_bit()
        | BorderRight::key().bloom_bit()
        | BorderBottom::key().bloom_bit()
});

impl GlobalPaintCx<'_> {
    /// Build explicit paint order for entire view tree.
    ///
    /// Returns a flat list of VisualIds in paint order (back-to-front, respecting z-index).
    /// Filters out hidden views and views with zero-area bounds.
    ///
    /// # Arguments
    /// * `root` - The root VisualId to start traversal from
    /// * `box_tree` - The box tree for querying spatial information
    ///
    /// # Returns
    /// Vector of VisualIds in paint order (back-to-front)
    fn build_paint_order(
        &self,
        root: ElementId,
        box_tree: &mut crate::BoxTree,
    ) -> Vec<PaintOrPost> {
        let mut paint_order = Vec::with_capacity(1024);
        let logical_size = if self.window_state.root_size.width > 0.0
            && self.window_state.root_size.height > 0.0
            && self.window_state.user_scale > 0.0
        {
            self.window_state.root_size / self.window_state.user_scale
        } else {
            let eff = self.window_state.effective_scale();
            if eff > 0.0 {
                self.paint_state.renderer().size() / eff
            } else {
                self.paint_state.renderer().size()
            }
        };
        let viewport = Rect::from_origin_size(Point::ZERO, logical_size);
        let has_fixed_elements = !self.window_state.fixed_elements.is_empty();

        let dragging_element_id = self
            .window_state
            .drag_tracker
            .active_drag
            .as_ref()
            .and_then(|ad| ad.dragging_preview.as_ref().map(|p| p.element_id));
        // Collect main tree
        collect_visual_order(
            root,
            box_tree,
            &mut paint_order,
            false,
            dragging_element_id,
            viewport,
            has_fixed_elements,
        );

        // Paint drag overlay separately (always on top)
        if let Some(preview) = self
            .window_state
            .drag_tracker
            .active_drag
            .as_ref()
            .and_then(|ad| ad.dragging_preview.as_ref().map(|p| p.element_id))
        {
            crate::paint::collect_visual_order(
                preview,
                box_tree,
                &mut paint_order,
                true,
                None,
                viewport,
                has_fixed_elements,
            );
        }

        paint_order
    }
    /// Paint entire tree using explicit traversal
    #[allow(dead_code)]
    pub(crate) fn paint_with_traversal(&mut self, root_id: ViewId) {
        let _ = self.paint_with_traversal_timed(root_id);
    }

    pub(crate) fn paint_with_traversal_timed(
        &mut self,
        root_id: ViewId,
    ) -> (std::time::Duration, std::time::Duration, usize) {
        let t0 = std::time::Instant::now();
        let root_element_id = root_id.get_element_id();
        let mut box_tree = self.window_state.box_tree.borrow_mut();
        let paint_order = self.build_paint_order(root_element_id, &mut box_tree);
        drop(box_tree);
        let paint_order_dur = t0.elapsed();

        let t1 = std::time::Instant::now();
        let mut painted_nodes = 0usize;
        let effective_scale = self.window_state.effective_scale();
        let uses_layer_clip = self.paint_state.renderer().uses_layer_clip();
        let mut post_stack: Vec<u8> = Vec::with_capacity(64);
        for id_or_pop in paint_order {
            match id_or_pop {
                PaintOrPost::Paint(element_id) => {
                    painted_nodes += 1;
                    // Record for testing
                    if self.record_paint_order {
                        record_paint(element_id.owning_id());
                    }

                    // Paint this visual node and record only the post actions it actually needs
                    let post_flags = self.paint_visual_node_pre(element_id, effective_scale);
                    post_stack.push(post_flags);
                }
                PaintOrPost::Post(element_id) => {
                    let post_flags = post_stack.pop().unwrap_or(0);
                    if post_flags == 0 {
                        continue;
                    }
                    if (post_flags & (POST_OUTLINE | POST_VIEW_HOOK)) == 0 {
                        // Fast path: only clip clear and/or layer pop needed (no box_tree,
                        // no VIEW_STORAGE, no set_transform).
                        if (post_flags & POST_CLEAR_CLIP) != 0 {
                            if uses_layer_clip {
                                self.paint_state.renderer_mut().pop_layer();
                            } else {
                                self.paint_state.renderer_mut().clear_clip();
                            }
                        }
                        if (post_flags & POST_POP_LAYER) != 0 {
                            self.paint_state.renderer_mut().pop_layer();
                        }
                    } else {
                        self.paint_visual_node_post(element_id, effective_scale, post_flags);
                    }
                }
            }
        }
        let paint_cpu_dur = t1.elapsed();
        (paint_order_dur, paint_cpu_dur, painted_nodes)
    }

    fn paint_visual_node_pre(&mut self, element_id: ElementId, effective_scale: f64) -> u8 {
        // Get state from box tree for this visual node
        let box_tree = self.window_state.box_tree.borrow();
        let world_transform = box_tree.world_transform(element_id.0).unwrap_or_default();
        let layout_rect_local = box_tree.local_bounds(element_id.0).unwrap_or_default();
        let clip = box_tree.clipped_local_clip(element_id.0);
        drop(box_tree);

        // Set absolute transform on renderer
        let device_transform = world_transform.then_scale(effective_scale);
        self.paint_state
            .renderer_mut()
            .set_transform(device_transform);

        let view_id = element_id.owning_id();
        let (view, view_state) = VIEW_STORAGE.with_borrow(|s| {
            let view = s
                .views
                .get(view_id)
                .cloned()
                .unwrap_or_else(|| s.stale_view.clone());
            let state = s
                .states
                .get(view_id)
                .cloned()
                .unwrap_or_else(|| s.stale_view_state.clone());
            (view, state)
        });

        let is_view = element_id.is_view();
        let (font_size_cx, opacity, has_outline) = {
            let state = view_state.borrow();
            let font_size_cx = state.font_size_cx;
            let (opacity, has_outline) =
                if is_view && let Some(view_style_props) = &state.view_style_props {
                    let opacity = Some(view_style_props.opacity().clamp(0.0, 1.0))
                        .filter(|opacity| *opacity < 1.0 && device_transform.determinant() != 0.0);
                    let has_outline = view_style_props.outline().width != 0.0;
                    (opacity, has_outline)
                } else {
                    (None, false)
                };
            (font_size_cx, opacity, has_outline)
        };

        // Create per-target PaintCx
        let mut cx = PaintCx {
            window_state: self.window_state,
            paint_state: self.paint_state,
            target_id: element_id,
            world_transform,
            layout_rect_local,
            clip,
            font_size_cx,
        };

        // A view drawn at less than full opacity paints itself and its
        // children into a layer that is composited at that opacity. The
        // layer covers the whole window, so children that overflow the view
        // fade with it.
        if let Some(opacity) = opacity {
            let window = Rect::from_origin_size(Point::ZERO, cx.size());
            cx.push_layer(Mix::Normal, opacity, device_transform.inverse(), &window);
        }
        if is_view {
            let state = view_state.borrow();
            if let Some(view_style_props) = &state.view_style_props {
                paint_bg(&mut cx, view_style_props, layout_rect_local);
                if let Some(lp) = &state.layout_props {
                    paint_border(&mut cx, lp.border(), view_style_props, layout_rect_local);
                } else if state
                    .computed_style
                    .might_contain_any_bloom(*BORDER_STROKE_BLOOM)
                {
                    let b = state.computed_style.builtin();
                    let border = crate::style::Border {
                        left: Some(b.border_left()),
                        top: Some(b.border_top()),
                        right: Some(b.border_right()),
                        bottom: Some(b.border_bottom()),
                    };
                    paint_border(&mut cx, border, view_style_props, layout_rect_local);
                }
            }
            drop(state);
            // Apply overflow clip (stays active through children)
            if let Some(clip_shape) = clip {
                cx.clip(&clip_shape);
            }
        }
        let mut view_mut = view.borrow_mut();
        view_mut.paint(&mut cx);
        let has_post_paint = view_mut.has_post_paint();
        drop(view_mut);

        let mut post_flags = 0u8;
        if is_view && clip.is_some() {
            post_flags |= POST_CLEAR_CLIP;
        }
        if opacity.is_some() {
            post_flags |= POST_POP_LAYER;
        }
        if has_outline {
            post_flags |= POST_OUTLINE;
        }
        if has_post_paint {
            post_flags |= POST_VIEW_HOOK;
        }
        post_flags
    }

    fn paint_visual_node_post(
        &mut self,
        element_id: ElementId,
        effective_scale: f64,
        post_flags: u8,
    ) {
        let box_tree = self.window_state.box_tree.borrow();
        let world_transform = box_tree.world_transform(element_id.0).unwrap_or_default();
        let layout_rect_local = box_tree.local_bounds(element_id.0).unwrap_or_default();
        let clip = box_tree.clipped_local_clip(element_id.0);
        drop(box_tree);

        let device_transform = world_transform.then_scale(effective_scale);
        self.paint_state
            .renderer_mut()
            .set_transform(device_transform);

        let view_id = element_id.owning_id();
        let (view, view_state) = VIEW_STORAGE.with_borrow(|s| {
            let view = s
                .views
                .get(view_id)
                .cloned()
                .unwrap_or_else(|| s.stale_view.clone());
            let state = s
                .states
                .get(view_id)
                .cloned()
                .unwrap_or_else(|| s.stale_view_state.clone());
            (view, state)
        });
        let font_size_cx = view_state.borrow().font_size_cx;

        let mut cx = PaintCx {
            window_state: self.window_state,
            paint_state: self.paint_state,
            target_id: element_id,
            world_transform,
            layout_rect_local,
            clip,
            font_size_cx,
        };

        if (post_flags & POST_CLEAR_CLIP) != 0 {
            cx.clear_clip();
        }
        if (post_flags & POST_VIEW_HOOK) != 0 {
            view.borrow_mut().post_paint(&mut cx);
        }
        if (post_flags & POST_OUTLINE) != 0 {
            let state = view_state.borrow();
            if let Some(view_style_props) = &state.view_style_props {
                paint_outline(&mut cx, view_style_props, layout_rect_local);
            }
        }
        if (post_flags & POST_POP_LAYER) != 0 {
            cx.pop_layer();
        }
    }
}

impl PaintCx<'_> {
    /// Allows a `View` to determine if it is being called in order to
    /// paint a *draggable* image of itself during a drag (likely
    /// `draggable()` was called on the `View` or `ViewId`) as opposed
    /// to a normal paint in order to alter the way it renders itself.
    pub fn is_drag_paint(&self, id: impl Into<ElementId>) -> bool {
        let id = id.into();
        // This could be an associated function, but it is likely
        // a Good Thing to restrict access to cases when the caller actually
        // has a PaintCx, and that doesn't make it a breaking change to
        // use instance methods in the future.
        if let Some(dragging) = CURRENT_DRAG_PAINTING_ID.get() {
            return dragging == id;
        }
        false
    }

    /// Clip the drawing area (delegates to helper methods)
    pub fn clip(&mut self, shape: &impl Shape) {
        if self.paint_state.renderer().uses_layer_clip() {
            self.push_layer(Mix::Normal, 1.0, Affine::IDENTITY, shape);
        } else {
            self.paint_state.renderer_mut().clip(shape);
        }
    }

    /// Clear clip
    pub fn clear_clip(&mut self) {
        if self.paint_state.renderer().uses_layer_clip() {
            self.pop_layer();
        } else {
            self.paint_state.renderer_mut().clear_clip();
        }
    }

    // Note: get_transform/set_transform removed as Renderer doesn't expose transform()
    // Views that previously used save/restore should use clip/clear_clip instead
}

// TODO: should this be private?
pub enum PaintState {
    /// The renderer is not yet initialized. This state is used to wait for the GPU resources to be acquired.
    PendingGpuResources {
        window: Arc<dyn Window>,
        rx: Receiver<Result<(GpuResources, wgpu::Surface<'static>), GpuResourceError>>,
        font_embolden: f32,
        /// This field holds an instance of `Renderer::Uninitialized` until the GPU resources are acquired,
        /// which will be returned in `PaintState::renderer` and `PaintState::renderer_mut`.
        /// All calls to renderer methods will be no-ops until the renderer is initialized.
        ///
        /// Previously, `PaintState::renderer` and `PaintState::renderer_mut` would panic if called when the renderer was uninitialized.
        /// However, this turned out to be hard to handle properly and led to panics, especially since the rest of the application code can't control when the renderer is initialized.
        renderer: Renderer,
    },
    /// The renderer is initialized and ready to paint.
    Initialized { renderer: Renderer },
}

impl PaintState {
    pub fn new_pending(
        window: Arc<dyn Window>,
        rx: Receiver<Result<(GpuResources, wgpu::Surface<'static>), GpuResourceError>>,
        size: Size,
        font_embolden: f32,
    ) -> Self {
        Self::PendingGpuResources {
            window,
            rx,
            font_embolden,
            renderer: Renderer::Uninitialized { size },
        }
    }

    pub fn new(
        window: Arc<dyn Window>,
        surface: wgpu::Surface<'static>,
        gpu_resources: GpuResources,
        scale: f64,
        size: Size,
        font_embolden: f32,
    ) -> Self {
        let renderer = Renderer::new(
            window.clone(),
            gpu_resources,
            surface,
            scale,
            size,
            font_embolden,
        );
        Self::Initialized { renderer }
    }

    #[cfg(feature = "skia")]
    pub fn new_skia(window: Arc<dyn Window>, scale: f64, size: Size, font_embolden: f32) -> Self {
        let renderer = Renderer::new_skia(window.clone(), scale, size, font_embolden);
        Self::Initialized { renderer }
    }

    #[cfg(all(
        not(feature = "vello"),
        not(feature = "skia"),
        not(target_arch = "wasm32")
    ))]
    pub fn new_headless_vger(scale: f64, size: Size, font_embolden: f32) -> Result<Self, String> {
        let renderer = Renderer::new_headless_vger(scale, size, font_embolden)?;
        Ok(Self::Initialized { renderer })
    }

    pub(crate) fn renderer(&self) -> &Renderer {
        match self {
            PaintState::PendingGpuResources { renderer, .. } => renderer,
            PaintState::Initialized { renderer } => renderer,
        }
    }

    pub(crate) fn renderer_mut(&mut self) -> &mut Renderer {
        match self {
            PaintState::PendingGpuResources { renderer, .. } => renderer,
            PaintState::Initialized { renderer } => renderer,
        }
    }

    pub(crate) fn resize(&mut self, scale: f64, size: Size) {
        self.renderer_mut().resize(scale, size);
    }

    pub(crate) fn set_scale(&mut self, scale: f64) {
        self.renderer_mut().set_scale(scale);
    }
}

impl Deref for PaintCx<'_> {
    type Target = Renderer;

    fn deref(&self) -> &Self::Target {
        self.paint_state.renderer()
    }
}

impl DerefMut for PaintCx<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.paint_state.renderer_mut()
    }
}
