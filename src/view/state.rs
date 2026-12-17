use crate::{
    ViewId,
    action::add_update_message,
    animate::Animation,
    context::{
        CleanupListeners, EventCallback, EventCallbackConfig, EventListenerVec, LayoutChanged,
        MenuCallback, VisualChanged,
    },
    event::listener::{self, EventListenerKey},
    message::UpdateMessage,
    prop_extractor,
    style::{
        Background, BorderBottomColor, BorderBottomLeftRadius, BorderBottomRightRadius,
        BorderLeftColor, BorderRightColor, BorderTopColor, BorderTopLeftRadius,
        BorderTopRightRadius, BoxShadowProp, CompactBoxShadows, CompactBrush, CompactOptionBrush,
        CompactProp, CompactStroke, CursorStyle, FontSizeCx, InheritedInteractionCx, LayoutProps,
        Outline, OutlineColor, Style, StyleClassRef, StyleSelectors, TransformProps,
        recalc::StyleReason,
    },
    view::LayoutTree,
};
use floem_reactive::Scope;
use imbl::HashSet;
use peniko::kurbo::{Affine, Vec2};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::{cell::RefCell, marker::PhantomData, rc::Rc};
use taffy::tree::NodeId;

/// A stack of view attributes. Each entry is associated with a view decorator call.
#[derive(Debug)]
pub struct Stack<T> {
    pub stack: SmallVec<[T; 3]>,
}

impl<T> Default for Stack<T> {
    fn default() -> Self {
        Stack {
            stack: SmallVec::new(),
        }
    }
}

#[derive(Debug)]
pub struct StackOffset<T> {
    offset: usize,
    phantom: PhantomData<T>,
}

impl<T> Clone for StackOffset<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for StackOffset<T> {}

impl<T> Stack<T> {
    pub fn next_offset(&mut self) -> StackOffset<T> {
        StackOffset {
            offset: self.stack.len(),
            phantom: PhantomData,
        }
    }
    pub fn push(&mut self, value: T) {
        self.stack.push(value);
    }
    pub fn set(&mut self, offset: StackOffset<T>, value: T) {
        self.stack[offset.offset] = value;
    }

    pub fn update(&mut self, offset: StackOffset<T>, update: impl Fn(&mut T) + 'static) {
        update(&mut self.stack[offset.offset]);
    }

    pub fn get(&mut self, offset: StackOffset<T>) -> &T {
        &self.stack[offset.offset]
    }
}

prop_extractor! {
    pub(crate) ViewStyleProps {
        pub border_top_left_radius: BorderTopLeftRadius,
        pub border_top_right_radius: BorderTopRightRadius,
        pub border_bottom_left_radius: BorderBottomLeftRadius,
        pub border_bottom_right_radius: BorderBottomRightRadius,
        pub border_progress: crate::style::BorderProgress,

        pub outline: CompactProp<Outline, CompactStroke>,
        pub outline_color: CompactProp<OutlineColor, CompactBrush>,
        pub outline_progress: crate::style::OutlineProgress,
        pub border_left_color: CompactProp<BorderLeftColor, CompactOptionBrush>,
        pub border_top_color: CompactProp<BorderTopColor, CompactOptionBrush>,
        pub border_right_color: CompactProp<BorderRightColor, CompactOptionBrush>,
        pub border_bottom_color: CompactProp<BorderBottomColor, CompactOptionBrush>,
        pub background: CompactProp<Background, CompactOptionBrush>,
        pub shadow: CompactProp<BoxShadowProp, CompactBoxShadows>,
        pub opacity: crate::style::Opacity,
    }
}

/// The current phase of visibility for enter/exit animations.
///
/// This enum tracks the display state during CSS-driven visibility transitions
/// (e.g., animating from visible to display:none).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisibilityPhase {
    /// Initial state - display not yet computed.
    #[default]
    Initial,
    /// Visible with the given display mode.
    Visible(taffy::style::Display),
    /// Exit animation in progress.
    Animating(taffy::style::Display),
    /// Hidden (display: none).
    Hidden,
}

impl VisibilityPhase {
    pub(crate) fn get_display_override(&self) -> Option<taffy::style::Display> {
        match self {
            VisibilityPhase::Animating(dis) => Some(*dis),
            _ => None,
        }
    }

    pub(crate) fn transition(
        &mut self,
        computed_display: taffy::Display,
        remove_animations: impl FnOnce() -> bool,
        add_animations: impl FnOnce(),
        stop_reset_animations: impl FnOnce(),
        num_waiting_anim: impl FnOnce() -> u16,
    ) {
        let computed_has_hide = computed_display == taffy::Display::None;
        *self = match self {
            // initial states (makes it so that the animations aren't run on initial app/view load)
            Self::Initial if computed_has_hide => Self::Hidden,
            Self::Initial if !computed_has_hide => Self::Visible(computed_display),
            // do nothing
            Self::Visible(dis) if !computed_has_hide => Self::Visible(*dis),
            // transition to hidden
            Self::Visible(dis) if computed_has_hide => {
                let active_animations = remove_animations();
                if active_animations {
                    Self::Animating(*dis)
                } else {
                    Self::Hidden
                }
            }
            Self::Animating(_) if !computed_has_hide => {
                stop_reset_animations();
                Self::Visible(computed_display)
            }
            Self::Animating(dis) if computed_has_hide => {
                if num_waiting_anim() == 0 {
                    Self::Hidden
                } else {
                    Self::Animating(*dis)
                }
            }
            Self::Hidden if computed_has_hide => Self::Hidden,
            Self::Hidden if !computed_has_hide => {
                add_animations();
                Self::Visible(computed_display)
            }
            _ => unreachable!(),
        };
    }
}

/// Controls view visibility state.
///
/// This struct consolidates two related aspects of visibility:
/// - `phase`: CSS-driven visibility phase for enter/exit animations
/// - `force_hidden`: API-driven hiding (e.g., Tab hiding inactive children)
///
/// When `force_hidden` is true, the view is immediately hidden without animations.
#[derive(Debug, Clone, Copy, Default)]
pub struct Visibility {
    /// The current visibility phase (for enter/exit animations).
    pub phase: VisibilityPhase,
    // /// When true, view is force-hidden via set_hidden() API.
    // /// This bypasses the normal transition logic.
    // pub force_hidden: bool,
}

impl Visibility {
    /// Returns true if the view should be treated as hidden.
    pub fn is_hidden(&self) -> bool {
        self.phase == VisibilityPhase::Hidden
    }
}

impl ViewStyleProps {
    pub fn border_radius(&self) -> crate::style::BorderRadius {
        crate::style::BorderRadius {
            top_left: Some(self.border_top_left_radius()),
            top_right: Some(self.border_top_right_radius()),
            bottom_left: Some(self.border_bottom_left_radius()),
            bottom_right: Some(self.border_bottom_right_radius()),
        }
    }

    pub fn border_color(&self) -> crate::style::BorderColor {
        crate::style::BorderColor {
            left: self.border_left_color(),
            top: self.border_top_color(),
            right: self.border_right_color(),
            bottom: self.border_bottom_color(),
        }
    }
}

/// Cached prefix-sum style stack with dirty tracking.
#[derive(Default)]
pub struct StyleStack {
    /// Slot 0 (typically `view_style_offset`), omitted when empty.
    view_style: Option<Box<Style>>,
    /// Slots 1..N (decorator `.style(...)` layers).
    extra: Vec<Style>,
    /// Prefix-sum cache: populated only when 2+ non-empty layers must be merged.
    cache: Vec<Style>,
    /// Cached content hash of the top-of-stack style.
    /// Computed during `ensure_clean()`, avoids O(N) `content_hash()` per lookup.
    cached_content_hash: u64,
    /// Index of the first entry that needs recomputation.
    dirty_from: u32,
    /// Whether slot 0 has been pushed.
    has_view_slot: bool,
    /// Whether `cached_content_hash` is up to date.
    hash_valid: bool,
}

impl StyleStack {
    #[inline]
    fn len(&self) -> usize {
        (self.has_view_slot as usize) + self.extra.len()
    }

    #[inline]
    fn top(&self) -> Option<&Style> {
        let len = self.len();
        if len == 0 {
            None
        } else if !self.cache.is_empty() {
            self.cache.last()
        } else if len == 2 && self.view_style.is_none() {
            self.extra.first()
        } else {
            self.view_style.as_deref()
        }
    }

    /// Reserve a slot and return its offset (mirrors Stack::next_offset).
    pub fn next_offset(&mut self) -> StackOffset<Style> {
        let offset = StackOffset {
            offset: self.len(),
            phantom: PhantomData,
        };
        self.mark_dirty(offset.offset);
        offset
    }

    pub fn push(&mut self, style: Style) {
        if !self.has_view_slot && self.extra.is_empty() {
            self.has_view_slot = true;
            self.view_style = if style.is_trivially_empty() {
                None
            } else {
                Some(Box::new(style))
            };
        } else {
            if self.extra.is_empty() {
                self.extra.reserve_exact(1);
            }
            self.extra.push(style);
        }
        self.hash_valid = false;
    }

    pub fn set(&mut self, offset: StackOffset<Style>, value: Style) {
        if offset.offset == 0 {
            debug_assert!(self.has_view_slot);
            self.view_style = if value.is_trivially_empty() {
                None
            } else {
                Some(Box::new(value))
            };
        } else {
            self.extra[offset.offset - 1] = value;
        }
        self.mark_dirty(offset.offset);
    }

    fn mark_dirty(&mut self, idx: usize) {
        if (idx as u32) < self.dirty_from {
            self.dirty_from = idx as u32;
            self.cache.truncate(idx);
        }
        self.hash_valid = false;
    }

    /// Recompute dirty entries and return the fully-combined style.
    pub fn style(&mut self) -> Style {
        self.ensure_clean();
        self.top().cloned().unwrap_or_default()
    }

    /// Ensure the style stack cache is up-to-date (recompute if dirty)
    /// without returning a clone.
    pub fn ensure_clean(&mut self) {
        let len = self.len();

        if len == 0 {
            self.cache.clear();
            self.dirty_from = 0;
            self.cached_content_hash = 0;
            self.hash_valid = true;
            return;
        }

        if len == 1 {
            if !self.hash_valid {
                self.cache.clear();
                self.cached_content_hash =
                    self.view_style.as_deref().map_or(0, |s| s.content_hash());
                self.dirty_from = 1;
                self.hash_valid = true;
            }
            return;
        }

        if len == 2 && self.view_style.is_none() {
            if !self.hash_valid {
                self.cache.clear();
                self.cached_content_hash = self.extra[0].content_hash();
                self.dirty_from = 2;
                self.hash_valid = true;
            }
            return;
        }

        if (self.dirty_from as usize) >= len && self.cache.len() == len && self.hash_valid {
            return;
        }

        let start = (self.dirty_from as usize).min(self.cache.len());
        self.cache.resize_with(len, Style::new);

        for i in start..len {
            self.cache[i] = if i == 0 {
                self.view_style.as_deref().cloned().unwrap_or_default()
            } else {
                let mut combined = self.cache[i - 1].clone();
                combined.apply_mut(&self.extra[i - 1]);
                combined
            };
        }

        self.dirty_from = len as u32;
        self.cached_content_hash = self.cache[len - 1].content_hash();
        self.hash_valid = true;
    }

    /// The content hash of the top-of-stack style. Must call `ensure_clean()` first.
    /// O(1) field read — the hash is computed during `ensure_clean()`.
    pub fn content_hash(&self) -> u64 {
        self.cached_content_hash
    }

    /// Whether any style layer in the stack defines structural selectors (`:first-child`, etc.).
    pub fn any_has_structural_selectors(&self) -> bool {
        self.view_style
            .as_deref()
            .is_some_and(|s| s.has_structural_selectors())
            || self.extra.iter().any(|s| s.has_structural_selectors())
    }

    /// Whether the top-of-stack style has responsive selectors. Must call `ensure_clean()` first.
    pub fn has_responsive_selectors(&self) -> bool {
        self.top().is_some_and(|s| s.selectors().has_responsive())
    }

    /// Whether the top-of-stack style is cacheable (no structural selectors, no context values).
    pub fn is_cacheable(&self) -> bool {
        self.top().is_some_and(|s| {
            !s.map.is_empty() && !s.has_structural_selectors() && !s.has_context_values()
        })
    }
}

/// Lazily allocated animation state for views that actually attach animations or
/// track descendant exit animations.
pub(crate) struct ViewAnimationState {
    pub(crate) animations: Stack<Animation>,
    pub(crate) combined_pre_animation_style: Style,
    pub(crate) num_waiting_animations: u16,
}

/// Cold per-view state boxed lazily on first use.
pub(crate) struct ViewRareData {
    pub(crate) dragging_style: Option<Style>,
    pub(crate) style_cx_parent: Option<ViewId>,
    pub(crate) user_cursor: Option<CursorStyle>,
    pub(crate) registered_listener_keys: SmallVec<[listener::EventListenerKey; 2]>,
    pub(crate) layout: Option<LayoutChanged>,
    pub(crate) visual_change: Option<VisualChanged>,
    pub(crate) context_menu: Option<Rc<MenuCallback>>,
    pub(crate) popout_menu: Option<Rc<MenuCallback>>,
    pub(crate) cleanup_listeners: CleanupListeners,
    pub(crate) disable_default_events: HashSet<EventListenerKey>,
    pub(crate) transform: Affine,
    pub(crate) debug_name: SmallVec<[String; 1]>,
    pub(crate) children_scope: Option<Scope>,
    pub(crate) keyed_children: Option<Vec<(ViewId, Scope)>>,
    pub(crate) scope: Option<Scope>,
}

impl Default for ViewRareData {
    fn default() -> Self {
        Self {
            dragging_style: None,
            style_cx_parent: None,
            user_cursor: None,
            registered_listener_keys: SmallVec::new(),
            layout: None,
            visual_change: None,
            context_menu: None,
            popout_menu: None,
            cleanup_listeners: Vec::new(),
            disable_default_events: HashSet::new(),
            transform: Affine::IDENTITY,
            debug_name: SmallVec::new(),
            children_scope: None,
            keyed_children: None,
            scope: None,
        }
    }
}

/// View state stores internal state associated with a view which is owned and managed by Floem.
pub struct ViewState {
    pub(crate) layout_id: NodeId,
    pub(crate) element_id: crate::ElementId,
    pub(crate) style: StyleStack,
    /// We store the stack offset to the view style to keep the api consistent but it should
    /// always be the first offset.
    pub(crate) view_style_offset: StackOffset<Style>,
    pub(crate) has_style_selectors: Option<StyleSelectors>,
    // the translation value that this view applies to children elements. Scroll view can use this to scroll.
    pub(crate) child_translation: Vec2,
    /// Resolved font-size/line-height context (from `computed_style` or active `layout_props`).
    pub(crate) font_size_cx: FontSizeCx,
    /// Lazily allocated only when the view has CSS transitions.
    pub(crate) layout_props: Option<Box<LayoutProps>>,
    /// Lazily allocated only when the view sets any visual style property or transitions.
    pub(crate) view_style_props: Option<Box<ViewStyleProps>>,
    /// Lazily allocated only when the view sets any transform/overflow property or transitions.
    pub(crate) view_transform_props: Option<Box<TransformProps>>,
    /// Lazily allocated only when animations are attached or exit-waiting.
    pub(crate) animation_state: Option<Box<ViewAnimationState>>,
    pub(crate) classes: SmallVec<[StyleClassRef; 2]>,
    /// The resolved style for this view (base + selectors + classes).
    /// Does NOT include inherited properties from ancestors.
    pub(crate) combined_style: Style,
    /// The final computed style including inherited properties from ancestors.
    pub(crate) computed_style: Style,
    /// The inherited properties context for children.
    pub(crate) style_cx: Style,
    /// The class context containing class definitions for descendants.
    pub(crate) class_cx: Style,
    /// the style interaction cx that is saved after computing the final style.
    pub(crate) style_interaction_cx: InheritedInteractionCx,
    /// View-local interaction flags derived from this view's resolved combined style.
    pub(crate) post_compute_combined_interaction: InheritedInteractionCx,
    /// This interaction context can be set by a parent on this view.
    pub(crate) parent_set_style_interaction: InheritedInteractionCx,
    /// Controls view visibility for phase transitions.
    pub(crate) visibility: Visibility,
    /// The cursor style set by the style pass on the view.
    pub(crate) style_cursor: Option<CursorStyle>,
    /// Lazily allocated event listener map (most views have zero listeners).
    pub(crate) event_listeners: Option<Box<FxHashMap<EventListenerKey, EventListenerVec>>>,
    /// Optional shared text layout state (e.g. `Label`).
    pub(crate) text_layout_state: Option<Rc<RefCell<crate::text::TextLayoutState>>>,
    /// Lazily allocated cold per-view fields.
    pub(crate) rare: Option<Box<ViewRareData>>,
    /// `merge_id` of the `computed_style` last extracted into prop extractors.
    pub(crate) last_extracted_computed_id: u64,
    /// Whether any extracted property currently has an active transition.
    pub(crate) has_active_transitions: bool,
    /// Last `(loc.x, loc.y, size.w, size.h, scroll.x, scroll.y)` synced into `box_tree`.
    pub(crate) last_box_sync: Option<(u32, u32, u32, u32, u64, u64)>,
    /// True when `view_transform_props`, `transform`, or `font_size_cx` changed since last box-tree sync.
    pub(crate) box_props_dirty: bool,
}

impl ViewState {
    pub(crate) fn new(id: ViewId, taffy: &mut LayoutTree, box_tree: &mut crate::BoxTree) -> Self {
        let mut style = StyleStack::default();
        let view_style_offset = style.next_offset();
        style.push(Style::new());

        let element_id = crate::ElementId(
            box_tree.push_child(None, understory_box_tree::LocalNode::default()),
            id,
            true,
        );
        box_tree.set_element_meta(element_id.0, Some(crate::ElementMeta::new(element_id)));

        add_update_message(UpdateMessage::RequestStyle(
            element_id,
            StyleReason::full_recalc(),
        ));

        Self {
            layout_id: taffy.new_leaf(taffy::style::Style::DEFAULT).unwrap(),
            element_id,
            style,
            view_style_offset,
            font_size_cx: FontSizeCx::new(14.0, 14.0),
            layout_props: None,
            view_style_props: None,
            view_transform_props: None,
            has_style_selectors: None,
            animation_state: None,
            classes: SmallVec::new(),
            combined_style: Style::new(),
            computed_style: Style::new(),
            event_listeners: None,
            child_translation: Vec2::ZERO,
            style_cx: Style::new(),
            class_cx: Style::new(),
            style_interaction_cx: Default::default(),
            post_compute_combined_interaction: Default::default(),
            parent_set_style_interaction: Default::default(),
            visibility: Visibility::default(),
            style_cursor: None,
            text_layout_state: None,
            rare: None,
            last_extracted_computed_id: 0,
            has_active_transitions: false,
            last_box_sync: None,
            box_props_dirty: true,
        }
    }

    #[inline]
    pub(crate) fn rare_mut(&mut self) -> &mut ViewRareData {
        self.rare
            .get_or_insert_with(|| Box::new(ViewRareData::default()))
    }

    #[inline]
    pub(crate) fn animation_state_mut(&mut self) -> &mut ViewAnimationState {
        if self.animation_state.is_none() {
            self.animation_state = Some(Box::new(ViewAnimationState {
                animations: Stack::default(),
                combined_pre_animation_style: self.combined_style.clone(),
                num_waiting_animations: 0,
            }));
        }
        self.animation_state.as_deref_mut().unwrap()
    }

    #[inline]
    pub(crate) fn num_waiting_animations(&self) -> u16 {
        self.animation_state
            .as_ref()
            .map_or(0, |a| a.num_waiting_animations)
    }

    #[inline]
    pub(crate) fn style_cx_parent(&self) -> Option<ViewId> {
        self.rare.as_ref().and_then(|r| r.style_cx_parent)
    }

    #[inline]
    pub(crate) fn transform(&self) -> Affine {
        self.rare.as_ref().map_or(Affine::IDENTITY, |r| r.transform)
    }

    #[inline]
    pub(crate) fn debug_name(&self) -> &[String] {
        self.rare
            .as_deref()
            .map_or(&[], |r| r.debug_name.as_slice())
    }

    #[inline]
    pub(crate) fn is_default_event_disabled(&self, key: &EventListenerKey) -> bool {
        self.rare
            .as_ref()
            .is_some_and(|r| r.disable_default_events.contains(key))
    }

    #[inline]
    pub(crate) fn take_cleanup_listeners(&mut self) -> CleanupListeners {
        self.rare
            .as_mut()
            .map_or_else(Vec::new, |r| std::mem::take(&mut r.cleanup_listeners))
    }

    #[inline]
    pub(crate) fn take_registered_listener_keys(
        &mut self,
    ) -> SmallVec<[listener::EventListenerKey; 2]> {
        self.rare.as_mut().map_or_else(SmallVec::new, |r| {
            std::mem::take(&mut r.registered_listener_keys)
        })
    }

    pub(crate) fn style(&mut self) -> Style {
        self.style.style()
    }

    /// Get the content hash of the current style without cloning.
    /// O(1) after the style stack is clean (hash is cached during recomputation).
    pub(crate) fn style_content_hash(&mut self) -> u64 {
        self.style.ensure_clean();
        self.style.content_hash()
    }

    /// Check if the current style is cacheable without cloning.
    pub(crate) fn style_is_cacheable(&mut self) -> bool {
        self.style.ensure_clean();
        self.style.is_cacheable()
    }

    /// Check if the current style has responsive selectors. Call after `style_is_cacheable`/`style_content_hash`.
    pub(crate) fn style_has_responsive_selectors(&self) -> bool {
        self.style.has_responsive_selectors()
    }

    pub fn cursor(&self) -> Option<CursorStyle> {
        self.style_cursor
            .or_else(|| self.rare.as_ref().and_then(|r| r.user_cursor))
    }

    /// Compute the combined style by applying selectors, responsive styles, and classes.
    /// Returns the combined style and a flag indicating if new classes were applied.
    ///
    /// Takes two separate contexts:
    /// - `inherited_context`: Contains inherited properties (font-size, color, etc.)
    ///   Used for `with_context` evaluation and inherited prop resolution.
    /// - `class_context`: Contains class nested maps (`.class(SomeClass, ...)`)
    ///   Used for class styling that flows from ancestors.
    pub(crate) fn compute_combined(
        &mut self,
        interact_state: &mut crate::style::InteractionState,
        screen_size_bp: crate::layout::responsive::ScreenSizeBp,
        view_class: Option<crate::style::StyleClassRef>,
        inherited_context: &Style,
        class_context: &Style,
    ) {
        // Start with the combined stacked styles
        let base_style = self.style().with_inherited_context(inherited_context);
        interact_state.is_disabled |= base_style.builtin().set_disabled();
        interact_state.is_selected |= base_style.builtin().set_selected();
        interact_state.is_hidden |= base_style.builtin().display() == taffy::Display::None;
        let base_selectors = base_style.selectors() | class_context.selectors();

        // Build the full class list: view's classes + view type class
        let mut all_classes: SmallVec<[crate::style::StyleClassRef; 4]> =
            SmallVec::with_capacity(self.classes.len() + usize::from(view_class.is_some()));
        all_classes.extend(self.classes.iter().copied());
        if let Some(vc) = view_class {
            all_classes.push(vc);
        }

        // Create mutable contexts - inherited for with_context evaluation
        // Resolve all nested maps: selectors, responsive styles, and classes
        let (combined, selectors) = crate::style::resolve_nested_maps(
            base_style,
            interact_state,
            screen_size_bp,
            &all_classes,
            inherited_context,
            class_context,
        );

        let is_hidden = combined.builtin().display() == taffy::Display::None;
        let is_selected = combined.builtin().set_selected();
        let is_disabled = combined.builtin().set_disabled();
        interact_state.is_hidden |= is_hidden;
        interact_state.is_selected |= is_selected;
        interact_state.is_disabled |= is_disabled;
        self.post_compute_combined_interaction = InheritedInteractionCx {
            hidden: is_hidden,
            selected: is_selected,
            disabled: is_disabled,
        };

        self.has_style_selectors = Some(selectors | base_selectors);
        if let Some(anim) = &mut self.animation_state {
            anim.combined_pre_animation_style = combined.clone();
        }
        self.combined_style = combined;
    }

    pub fn apply_animations(
        &mut self,
        interact_state: &mut crate::style::InteractionState,
    ) -> bool {
        let Some(anim_state) = &mut self.animation_state else {
            return false;
        };
        if anim_state.animations.stack.is_empty() {
            return false;
        }
        let mut combined = anim_state.combined_pre_animation_style.clone();
        // ─────────────────────────────────────────────────────────────────────
        // Process animations
        // ─────────────────────────────────────────────────────────────────────
        // Animations modify the computed style by interpolating between keyframe values.
        // We process animations here, after the base style is computed but before
        // it's stored, so animated values override static style values.
        let mut has_active_animation = false;
        {
            for animation in anim_state
                .animations
                .stack
                .iter_mut()
                .filter(|anim| anim.can_advance() || anim.should_apply_folded())
            {
                if animation.can_advance() {
                    has_active_animation = true;
                    animation.animate_into(&mut combined);
                    animation.advance();
                } else {
                    animation.apply_folded(&mut combined);
                }
                debug_assert!(
                    !animation.is_idle(),
                    "Animation should not be idle after processing"
                );
            }
        }

        interact_state.is_hidden |= combined.builtin().display() == taffy::Display::None;
        interact_state.is_selected |= combined.builtin().set_selected();
        interact_state.is_disabled |= combined.builtin().set_disabled();
        self.post_compute_combined_interaction = InheritedInteractionCx {
            hidden: combined.builtin().display() == taffy::Display::None,
            selected: combined.builtin().set_selected(),
            disabled: combined.builtin().set_disabled(),
        };

        self.combined_style = combined;

        has_active_animation
    }

    pub(crate) fn add_event_listener(
        &mut self,
        listener: listener::EventListenerKey,
        action: Box<EventCallback>,
        config: EventCallbackConfig,
    ) {
        self.event_listeners
            .get_or_insert_with(|| Box::new(FxHashMap::default()))
            .entry(listener)
            .or_default()
            .push((Rc::new(RefCell::new(action)), config));
    }

    pub(crate) fn add_cleanup_listener(&mut self, action: Rc<dyn Fn()>) {
        self.rare_mut().cleanup_listeners.push(action);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use taffy::Display;

    // =========================================================================
    // VisibilityPhase Unit Tests
    // =========================================================================

    /// Test Initial → Visible transition when display is not none.
    #[test]
    fn test_phase_initial_to_visible() {
        let mut phase = VisibilityPhase::Initial;

        phase.transition(
            Display::Flex,
            || false, // no animations
            || {},
            || {},
            || 0,
        );

        assert_eq!(phase, VisibilityPhase::Visible(Display::Flex));
    }

    /// Test Initial → Hidden transition when display is none.
    #[test]
    fn test_phase_initial_to_hidden() {
        let mut phase = VisibilityPhase::Initial;

        phase.transition(Display::None, || false, || {}, || {}, || 0);

        assert_eq!(phase, VisibilityPhase::Hidden);
    }

    /// Test Visible → Hidden transition when display changes to none (no animations).
    #[test]
    fn test_phase_visible_to_hidden_no_animation() {
        let mut phase = VisibilityPhase::Visible(Display::Flex);

        phase.transition(
            Display::None,
            || false, // no animations to run
            || {},
            || {},
            || 0,
        );

        assert_eq!(phase, VisibilityPhase::Hidden);
    }

    /// Test Visible → Animating transition when display changes to none (with animations).
    #[test]
    fn test_phase_visible_to_animating_with_animation() {
        let mut phase = VisibilityPhase::Visible(Display::Flex);

        phase.transition(
            Display::None,
            || true, // has animations to run
            || {},
            || {},
            || 1,
        );

        // Should enter Animating phase, preserving the original display
        assert_eq!(phase, VisibilityPhase::Animating(Display::Flex));
    }

    /// Test Animating → Hidden transition when animations complete.
    #[test]
    fn test_phase_animating_to_hidden_when_complete() {
        let mut phase = VisibilityPhase::Animating(Display::Flex);

        phase.transition(
            Display::None,
            || false,
            || {},
            || {},
            || 0, // no waiting animations
        );

        assert_eq!(phase, VisibilityPhase::Hidden);
    }

    /// Test Animating stays Animating while animations are running.
    #[test]
    fn test_phase_animating_stays_while_running() {
        let mut phase = VisibilityPhase::Animating(Display::Flex);

        phase.transition(
            Display::None,
            || false,
            || {},
            || {},
            || 1, // still has waiting animations
        );

        assert_eq!(phase, VisibilityPhase::Animating(Display::Flex));
    }

    /// Test Animating → Visible when display changes back during animation.
    #[test]
    fn test_phase_animating_to_visible_on_cancel() {
        let mut phase = VisibilityPhase::Animating(Display::Flex);
        let mut stop_called = false;

        phase.transition(
            Display::Block, // display changed back to visible
            || false,
            || {},
            || {
                stop_called = true;
            },
            || 1,
        );

        assert!(stop_called, "stop_reset_animations should be called");
        assert_eq!(phase, VisibilityPhase::Visible(Display::Block));
    }

    /// Test Hidden → Visible transition when display changes from none.
    #[test]
    fn test_phase_hidden_to_visible() {
        let mut phase = VisibilityPhase::Hidden;
        let mut add_called = false;

        phase.transition(
            Display::Flex,
            || false,
            || {
                add_called = true;
            },
            || {},
            || 0,
        );

        assert!(add_called, "add_animations should be called");
        assert_eq!(phase, VisibilityPhase::Visible(Display::Flex));
    }

    /// Test Hidden stays Hidden when display is still none.
    #[test]
    fn test_phase_hidden_stays_hidden() {
        let mut phase = VisibilityPhase::Hidden;

        phase.transition(Display::None, || false, || {}, || {}, || 0);

        assert_eq!(phase, VisibilityPhase::Hidden);
    }

    /// Test get_display() returns the preserved display during Animating phase.
    #[test]
    fn test_get_display_during_animating() {
        let phase = VisibilityPhase::Animating(Display::Flex);
        assert_eq!(phase.get_display_override(), Some(Display::Flex));

        let phase = VisibilityPhase::Animating(Display::Block);
        assert_eq!(phase.get_display_override(), Some(Display::Block));
    }

    /// Test get_display() returns None for non-Animating phases.
    #[test]
    fn test_get_display_for_other_phases() {
        assert_eq!(VisibilityPhase::Initial.get_display_override(), None);
        assert_eq!(
            VisibilityPhase::Visible(Display::Flex).get_display_override(),
            None
        );
        assert_eq!(VisibilityPhase::Hidden.get_display_override(), None);
    }

    /// Test Visible stays Visible when display changes to different visible value.
    #[test]
    fn test_phase_visible_stays_with_different_display() {
        let mut phase = VisibilityPhase::Visible(Display::Flex);

        phase.transition(
            Display::Block, // different display but still visible
            || false,
            || {},
            || {},
            || 0,
        );

        // Should stay Visible but with the original display (Flex)
        // This is because the transition doesn't update the display value when staying visible
        assert_eq!(phase, VisibilityPhase::Visible(Display::Flex));
    }

    #[test]
    fn test_view_state_compact_size() {
        let vs_size = std::mem::size_of::<ViewState>();
        let vsp_size = std::mem::size_of::<ViewStyleProps>();
        let tp_size = std::mem::size_of::<TransformProps>();
        let ss_size = std::mem::size_of::<StyleStack>();
        eprintln!(
            "ViewState={vs_size}B ViewStyleProps={vsp_size}B TransformProps={tp_size}B StyleStack={ss_size}B"
        );
        assert!(
            vs_size <= 640,
            "ViewState grew unexpectedly large: {vs_size} bytes"
        );
    }
}
