//! Style context for computing view styles.
//!
//! This module contains the context types used during the style phase:
//! - [`StyleCx`] - Context for computing and propagating styles through the view tree
//! - [`InteractionState`] - Captures current user interaction state for style resolution
//! - [`StyleRecalcChange`] - Graduated change tracking for optimized style propagation

use floem_reactive::Scope;
use smallvec::SmallVec;
use understory_box_tree::NodeFlags;

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use crate::{
    ElementId,
    animate::{AnimStateKind, RepeatMode},
    inspector::CaptureState,
    style::{
        StyleClassRef,
        recalc::{StyleReason, StyleReasonFlags},
        resolve_nested_maps,
    },
    view::ViewId,
    window::state::WindowState,
};

use super::{Style, StyleProp};

/// The interaction state of a view, used to determine which style selectors apply.
///
/// This struct captures the current state of user interaction with a view,
/// such as whether it's hovered, focused, being clicked, etc. This state is
/// used during style computation to apply conditional styles like `:hover`,
/// `:active`, `:focus`, etc.
#[derive(Default, Debug, Clone, Copy)]
pub struct InteractionState {
    /// Whether the pointer is currently over this element.
    pub is_hovered: bool,
    /// Whether this element is in a selected state.
    pub is_selected: bool,
    /// Whether this element is disabled.
    pub is_disabled: bool,
    /// Whether this element has keyboard focus.
    pub is_focused: bool,
    /// Whether this element or a descendant currently has keyboard focus.
    pub is_focus_within: bool,
    /// Whether the element has been hidden
    pub is_hidden: bool,
    /// Whether an element is currently in the "active" state
    /// active: pointer down and not up with the pointer in the element either by
    ///   1: remaining in or
    ///   2: returning into the element
    /// or keyboard trigger is down.
    pub is_active: bool,
    /// Whether dark mode is enabled.
    pub is_dark_mode: bool,
    /// Whether a file is being dragged over this element.
    pub is_file_hover: bool,
    /// Whether keyboard navigation is active.
    pub using_keyboard_navigation: bool,
    /// 1-based child index within parent, if this view has a parent.
    pub child_index: Option<usize>,
    /// Number of siblings under this view's parent.
    pub sibling_count: usize,
    /// Current window width in px for responsive selector matching.
    pub window_width: f64,
}

/// Inherited interaction context that is propagated from parent to children.
///
/// These states can be set by parent views and are inherited by children,
/// allowing parents to control the disabled or selected state of entire subtrees.
#[derive(Default, Debug, Clone, Copy)]
pub struct InheritedInteractionCx {
    /// Whether this view (or an ancestor) is disabled.
    pub disabled: bool,
    /// Whether this view (or an ancestor) is selected.
    pub selected: bool,
    /// Whether this view (or an ancestor) is hidden.
    pub hidden: bool,
}

pub struct StyleCx<'a> {
    pub window_state: &'a mut WindowState,

    pub(crate) current_view: ViewId,

    /// Inherited properties context from ancestors.
    /// Contains only properties marked as `inherited` (font-size, color, etc.).
    ///
    /// Built from parent's computed_style, this provides the inherited baseline that
    /// will be merged with this view's combined_style to produce computed_style.
    pub(crate) inherited: Style,

    /// Class definitions context from ancestors.
    /// Contains `.class(SomeClass, ...)` nested maps from ancestor views.
    ///
    /// Built from parent's combined_style, this provides class definitions that
    /// descendants can apply when computing their combined_style. Separate from
    /// inherited to allow independent propagation and caching.
    pub(crate) class_context: Style,

    /// The resolved style for this view (will become combined_style).
    /// Computed from base + selectors + classes during style resolution.
    ///
    /// This is an intermediate value set during style_view and represents only
    /// what this view explicitly defines, without inherited properties.
    pub(crate) direct: Style,

    pub(crate) now: Instant,

    view_interact_state: InteractionState,

    /// The reason this view was marked dirty. Available to `style_pass`
    /// implementations so views can make informed decisions about how much
    /// work to do.
    pub(crate) reason: StyleReason,

    /// Targeted sub-element invalidations. Populated when one or more specific
    /// `ElementId`s owned by this view need updating without a full view restyle.
    /// Empty means the full view is being restyled.
    ///
    /// `style_pass` implementations should walk this list and update only the
    /// affected elements when non-empty, skipping the full cascade for untouched
    /// sub-elements.
    pub(crate) targeted_elements: SmallVec<[(ElementId, StyleReason); 2]>,
}

impl<'a> StyleCx<'a> {
    pub fn new(window_state: &'a mut WindowState, view_id: ViewId, reason: StyleReason) -> Self {
        // Get the style parent: either custom style_cx_parent or DOM parent
        let style_parent = view_id
            .state()
            .borrow()
            .style_cx_parent()
            .or_else(|| view_id.parent());

        // Initialize inherited and class contexts separately
        let (inherited, class_context) = if let Some(parent_id) = style_parent {
            let parent_state = parent_id.state();
            let parent_state = parent_state.borrow();

            let inherited_style = parent_state.style_cx.clone();
            let class_ctx = parent_state.class_cx.clone();

            (inherited_style, class_ctx)
        } else {
            (
                window_state.default_theme_inherited.clone(),
                window_state.default_theme.clone(),
            )
        };

        let view = view_id.view();
        let view_state = view_id.state();

        let mut reason_for_children = reason.for_children();
        if let Some(selectors) = reason_for_children.selectors {
            if selectors.has_responsive() {
                window_state.mark_descendants_with_responsive_selector_dirty(view_id);
                reason_for_children.selectors =
                    Some(selectors.difference(crate::style::StyleSelectors::RESPONSIVE));
            }

            if reason_for_children
                .selectors
                .is_some_and(|s| s.has(crate::style::StyleSelector::Disabled))
            {
                window_state.mark_descendants_with_selector_dirty(
                    view_id,
                    crate::style::StyleSelector::Disabled,
                );
                reason_for_children.selectors = reason_for_children
                    .selectors
                    .map(|s| s.set_selector(crate::style::StyleSelector::Disabled, false));
            }

            if reason_for_children.selectors.is_some_and(|s| s.is_empty()) {
                reason_for_children.selectors = None;
                reason_for_children.clear_flag(StyleReasonFlags::SELECTOR);
            }
        }
        if !reason_for_children.is_empty() {
            for child in view_id.children() {
                window_state
                    .mark_style_dirty_with(child.get_element_id(), reason_for_children.clone());
            }
        }

        let targeted_elements = reason
            .targets()
            .iter()
            .map(|(id, r)| (*id, r.clone()))
            .collect();

        // ─────────────────────────────────────────────────────────────────────
        // Phase 1: Clear dirty flags, update view style, propagate to children
        // ─────────────────────────────────────────────────────────────────────

        {
            if reason.flags.contains(StyleReasonFlags::VIEW_STYLE)
                && let Some(view_style) = view.borrow().view_style()
            {
                let mut vs = view_state.borrow_mut();
                let offset = vs.view_style_offset;
                vs.style.set(offset, view_style);
            }
        }

        // ─────────────────────────────────────────────────────────────────────
        // Phase 2: Build interaction state for selector matching
        // ─────────────────────────────────────────────────────────────────────
        let need_structural = {
            let vs = view_state.borrow();
            let view_class = view.borrow().view_class();
            let mut classes: SmallVec<[StyleClassRef; 4]> =
                SmallVec::with_capacity(vs.classes.len() + usize::from(view_class.is_some()));
            classes.extend(vs.classes.iter().copied());
            if let Some(vc) = view_class {
                classes.push(vc);
            }
            vs.style.any_has_structural_selectors()
                || class_context.has_structural_selectors()
                || class_context.class_has_structural_selectors(&classes)
        };
        let view_interact_state =
            Self::get_interact_state_inner(window_state, view_id, need_structural);
        let now = window_state.frame_start;

        Self {
            window_state,
            current_view: view_id,
            inherited,
            class_context,
            direct: Default::default(),
            now,
            view_interact_state,
            reason,
            targeted_elements,
        }
    }

    /// Compute styles for a view with graduated change propagation.
    ///
    /// The `change` parameter describes what kind of recalculation is needed,
    /// enabling optimizations like:
    /// - Skipping views that don't need recalc
    /// - Using the inherited-only fast path when only inherited props changed
    /// - Limiting recalc to immediate children vs entire subtrees
    ///
    /// See [`StyleRecalcChange`] for details on the propagation model.
    pub fn style_view(&mut self) {
        let view_id = self.current_view;
        let view = view_id.view();
        let view_state = view_id.state();
        let view_class = view.borrow().view_class();

        let (active_selectors, classes) = {
            let vs = view_state.borrow();
            let selectors = vs.has_style_selectors;

            // Build the full class list: view's classes + view type class
            let mut all_classes: SmallVec<[StyleClassRef; 4]> =
                SmallVec::with_capacity(vs.classes.len() + usize::from(view_class.is_some()));
            all_classes.extend(vs.classes.iter().copied());
            if let Some(vc) = view_class {
                all_classes.push(vc);
            }
            (selectors, all_classes)
        };

        if let Some(selectors) = self.reason.selectors {
            let intersection = active_selectors.map(|s| s.intersection(selectors));

            if intersection.is_some_and(|i| i.is_empty()) {
                self.reason.clear_flag(StyleReasonFlags::SELECTOR);
            }
        }

        let propagate_class_cx_without_restyle = if let Some(changed) =
            self.reason.classes_changed()
            && !changed.iter().any(|c| classes.contains(c))
        {
            self.reason
                .clear_flag(StyleReasonFlags::CLASS_CONTEXT_CHANGE);
            true
        } else {
            false
        };

        if self.reason.is_empty() {
            if propagate_class_cx_without_restyle {
                let (old_class_context, direct_style) = {
                    let vs = view_state.borrow();
                    let direct = vs
                        .combined_style
                        .has_class_maps
                        .then(|| vs.combined_style.clone());
                    (vs.class_cx.clone(), direct)
                };
                if let Some(direct) = direct_style {
                    Style::apply_only_class_maps(&mut self.class_context, &direct);
                }
                let changed_classes = self.class_context.class_maps_eq(&old_class_context);
                if !changed_classes.is_empty() {
                    view_state.borrow_mut().class_cx = self.class_context.clone();
                    for child in view_id.children() {
                        self.window_state.mark_style_dirty_with(
                            child.get_element_id(),
                            StyleReason::class_cx(changed_classes.clone()),
                        );
                    }
                }
            }
            return;
        }

        // ─────────────────────────────────────────────────────────────────────
        // Phase 4: Resolve combined style
        // ─────────────────────────────────────────────────────────────────────
        let did_refresh_style =
            self.reason.needs_resolve_nested_maps() || self.reason.needs_animation();

        if self.reason.needs_resolve_nested_maps() {
            use super::cache::StyleCacheKey;

            // Get metadata without cloning the full style
            let (style_hash, cacheable, has_responsive) = {
                let mut vs = view_state.borrow_mut();
                let style_hash = vs.style_content_hash();
                let cacheable = vs.style_is_cacheable()
                    && !self.class_context.has_structural_selectors()
                    && !self.class_context.class_has_structural_selectors(&classes);
                let has_responsive = vs.style_has_responsive_selectors()
                    || self.class_context.class_has_responsive_selectors(&classes);
                (style_hash, cacheable, has_responsive)
            };

            let cache_key = if cacheable {
                Some(StyleCacheKey::new_from_hash_responsive(
                    style_hash,
                    &self.view_interact_state,
                    self.window_state.screen_size_bp,
                    &classes,
                    &self.class_context,
                    has_responsive,
                ))
            } else {
                None
            };

            let cache_hit = cache_key
                .as_ref()
                .and_then(|key| self.window_state.style_cache.get(key, &self.inherited));

            if let Some(hit) = cache_hit {
                // Cache hit — restore all compute_combined() outputs, no Style clone needed
                let mut vs = view_state.borrow_mut();
                if let Some(anim) = &mut vs.animation_state {
                    anim.combined_pre_animation_style = hit.combined_style.clone();
                }
                vs.combined_style = hit.combined_style;
                vs.has_style_selectors = hit.has_style_selectors;
                vs.post_compute_combined_interaction = hit.post_interact;
                self.view_interact_state.is_hidden |= hit.post_interact.hidden;
                self.view_interact_state.is_selected |= hit.post_interact.selected;
                self.view_interact_state.is_disabled |= hit.post_interact.disabled;
            } else {
                // Cache miss — compute normally (style() clone happens inside compute_combined)
                view_state.borrow_mut().compute_combined(
                    &mut self.view_interact_state,
                    self.window_state.screen_size_bp,
                    view_class,
                    &self.inherited,
                    &self.class_context,
                );

                // Insert into cache
                if let Some(key) = cache_key {
                    let vs = view_state.borrow();
                    self.window_state.style_cache.insert(
                        key,
                        &vs.combined_style,
                        vs.has_style_selectors,
                        vs.post_compute_combined_interaction,
                        &self.inherited,
                    );
                }
            }
        } else {
            // Fast path: nested-map resolution was skipped, so reapply the view-local
            // interaction state saved from the last combined-style computation.
            let cached = view_state.borrow().post_compute_combined_interaction;
            self.view_interact_state.is_hidden |= cached.hidden;
            self.view_interact_state.is_selected |= cached.selected;
            self.view_interact_state.is_disabled |= cached.disabled;
        }

        if self.reason.needs_animation() {
            let has_active_animation = view_state
                .borrow_mut()
                .apply_animations(&mut self.view_interact_state);
            if has_active_animation {
                self.window_state
                    .schedule_style(view_id, StyleReason::animation());
            }
        }

        self.window_state
            .update_selector_interest(view_id, view_state.borrow().has_style_selectors);

        let old_interact_state = {
            let vs = view_state.borrow();
            vs.style_interaction_cx
        };

        let mut need_paint = false;
        // ─────────────────────────────────────────────────────────────────────
        // Phase 5: Compute final style and propagate contexts to children
        // ─────────────────────────────────────────────────────────────────────
        if did_refresh_style {
            self.direct = view_state.borrow().combined_style.clone();

            // Capture the previous inherited map before updating so we can detect whether
            // inherited properties actually changed (comparing values, not just merge_id,
            // to avoid false subtree cascades when a container restyles e.g. on :hover).
            let old_inherited_map = view_state.borrow().style_cx.clone();
            // Propagate inherited properties to children (separate from class context)
            Style::apply_only_inherited(&mut self.inherited, &self.direct);
            let inherited_changed = self.inherited.merge_id() != old_inherited_map.merge_id()
                && !self.inherited.inherited_equal(&old_inherited_map);
            if !inherited_changed {
                // Keep the exact same Rc & merge_id so children's StyleCache fast-path hits.
                self.inherited = old_inherited_map;
            }

            let old_class_context = view_state.borrow().class_cx.clone();
            Style::apply_only_class_maps(&mut self.class_context, &self.direct);
            let changed_classes = self.class_context.class_maps_eq(&old_class_context);
            let class_context_changed = !changed_classes.is_empty();
            if !class_context_changed {
                self.class_context = old_class_context;
            }

            // ─────────────────────────────────────────────────────────────────────
            // Phase 5.5: Propagate changes to children if needed
            // ─────────────────────────────────────────────────────────────────────
            if inherited_changed || class_context_changed {
                for child in view_id.children() {
                    let element_id = child.get_element_id();
                    if inherited_changed {
                        self.window_state
                            .mark_style_dirty_with(element_id, StyleReason::inherited());
                    }
                    if class_context_changed {
                        self.window_state.mark_style_dirty_with(
                            element_id,
                            StyleReason::class_cx(changed_classes.clone()),
                        );
                    }
                }
            }

            // Compute the final style by attaching inherited context directly without
            // cloning `self.inherited`'s FxHashMap onto every styled view.
            let computed_style = if self.direct.map.is_empty() {
                self.inherited.clone()
            } else {
                self.direct.clone().with_inherited_context(&self.inherited)
            };

            // ─────────────────────────────────────────────────────────────────────
            // Phase 6: Update window and view state.
            // ─────────────────────────────────────────────────────────────────────

            let new_is_fixed = computed_style.builtin().is_fixed();
            if new_is_fixed {
                self.window_state.register_fixed_element(view_id);
            } else {
                self.window_state.unregister_fixed_element(view_id);
            }

            {
                let mut vs = view_state.borrow_mut();

                // If CSS transitions appeared on a view that previously skipped
                // allocating `LayoutProps`, seed it from the previous `computed_style`
                // so the upcoming Phase 7 extraction transitions smoothly from old → new.
                if vs.layout_props.is_none()
                    && computed_style.has_transitions()
                    && vs.last_extracted_computed_id != 0
                {
                    let mut lp = Box::new(crate::style::LayoutProps::default());
                    let mut dummy_transition = false;
                    lp.read_explicit(&vs.computed_style, &self.now, &mut dummy_transition);
                    vs.layout_props = Some(lp);
                }

                vs.style_cx = self.inherited.clone();
                vs.class_cx = self.class_context.clone();
                vs.computed_style = computed_style;

                vs.style_interaction_cx = InheritedInteractionCx {
                    disabled: self.view_interact_state.is_disabled,
                    selected: self.view_interact_state.is_selected,
                    hidden: self.view_interact_state.is_hidden,
                };
            }
        } else {
            let mut vs = view_state.borrow_mut();
            self.direct = vs.combined_style.clone();
            self.inherited = vs.style_cx.clone();
            if propagate_class_cx_without_restyle {
                let old_class_context = vs.class_cx.clone();
                if self.direct.has_class_maps {
                    Style::apply_only_class_maps(&mut self.class_context, &self.direct);
                }
                let changed_classes = self.class_context.class_maps_eq(&old_class_context);
                if !changed_classes.is_empty() {
                    vs.class_cx = self.class_context.clone();
                    drop(vs);
                    for child in view_id.children() {
                        self.window_state.mark_style_dirty_with(
                            child.get_element_id(),
                            StyleReason::class_cx(changed_classes.clone()),
                        );
                    }
                    vs = view_state.borrow_mut();
                } else {
                    self.class_context = old_class_context;
                }
            } else {
                self.class_context = vs.class_cx.clone();
            }
            vs.style_interaction_cx = InheritedInteractionCx {
                disabled: self.view_interact_state.is_disabled,
                selected: self.view_interact_state.is_selected,
                hidden: self.view_interact_state.is_hidden,
            };
        }

        if self.reason.needs_property_extraction() {
            // ─────────────────────────────────────────────────────────────────────
            // Phase 7: Extract layout and transform properties
            // ─────────────────────────────────────────────────────────────────────
            // We read from the computed_style (which includes animated values) rather than
            // from the raw styles, so that animations affect layout and visual properties.
            let mut transitioning = false;
            {
                let mut vs = view_state.borrow_mut();

                let computed_id = vs.computed_style.merge_id();
                let skip_extract = computed_id == vs.last_extracted_computed_id
                    && !self.reason.has_transition()
                    && !vs.has_active_transitions
                    && !vs.computed_style.has_context_values();

                if !skip_extract {
                    // Clone the computed style to avoid borrow conflicts with the mutable
                    // borrow needed for the extractors. This includes animated values.
                    let computed = vs.computed_style.clone();

                    // Layout properties: only allocate `LayoutProps` when transitions are present;
                    // otherwise track `font_size_cx` directly and build taffy styles on demand.
                    let layout_changed = if vs.layout_props.is_some() || computed.has_transitions()
                    {
                        let lp = vs
                            .layout_props
                            .get_or_insert_with(|| Box::new(crate::style::LayoutProps::default()));
                        let changed = lp.read_explicit(&computed, &self.now, &mut transitioning);
                        let new_font_size_cx = lp.font_size_cx();
                        let font_changed = new_font_size_cx != vs.font_size_cx;
                        vs.font_size_cx = new_font_size_cx;
                        changed || font_changed
                    } else {
                        let new_font_size_cx = computed.font_size_cx();
                        let font_changed = new_font_size_cx != vs.font_size_cx;
                        vs.font_size_cx = new_font_size_cx;
                        font_changed
                    };

                    // View style properties (background, border, radius, outline, shadow, opacity)
                    let old_radius = vs.view_style_props.as_ref().map(|p| p.border_radius());
                    let style_props_changed = if vs.view_style_props.is_some()
                        || computed.might_contain_any_bloom(*VIEW_STYLE_PROPS_BLOOM)
                        || computed.has_transitions()
                    {
                        let props = vs.view_style_props.get_or_insert_with(|| {
                            Box::new(crate::view::state::ViewStyleProps::default())
                        });
                        props.read_explicit(&computed, &self.now, &mut transitioning)
                    } else {
                        false
                    };
                    need_paint |= style_props_changed;

                    // Transform properties (translate, scale, rotation, overflow)
                    let mut box_tree_changed = if vs.view_transform_props.is_some()
                        || computed.might_contain_any_bloom(*TRANSFORM_PROPS_BLOOM)
                        || computed.has_transitions()
                    {
                        let props = vs.view_transform_props.get_or_insert_with(|| {
                            Box::new(crate::style::TransformProps::default())
                        });
                        props.read_explicit(&computed, &self.now, &mut transitioning)
                    } else {
                        false
                    };

                    // If border radius changed on a view with non-default overflow clipping,
                    // notify the box tree so the rounded clip rect updates.
                    if style_props_changed
                        && !box_tree_changed
                        && let Some(tp) = &vs.view_transform_props
                        && (!tp.overflow_x.is_default() || !tp.overflow_y.is_default())
                    {
                        let new_radius = vs.view_style_props.as_ref().map(|p| p.border_radius());
                        if old_radius != new_radius {
                            box_tree_changed = true;
                        }
                    }

                    if box_tree_changed || layout_changed {
                        vs.box_props_dirty = true;
                    }
                    if box_tree_changed {
                        view_id.request_box_tree_update_for_view();
                    }

                    let old_cursor = vs.style_cursor;
                    let new_cursor = computed.builtin().cursor();
                    if old_cursor != new_cursor {
                        vs.style_cursor = new_cursor;
                        self.window_state.needs_cursor_resolution = true;
                    }

                    vs.last_extracted_computed_id = computed_id;
                    vs.has_active_transitions = transitioning;
                }
            }

            if transitioning {
                self.window_state
                    .schedule_style(view_id, StyleReason::transition());
            }
        }

        if old_interact_state.hidden != self.view_interact_state.is_hidden {
            for child in view_id.children() {
                self.window_state
                    .mark_style_dirty_with(child.get_element_id(), StyleReason::visibility());
            }
            view_id.request_layout();
        }
        if old_interact_state.selected != self.view_interact_state.is_selected
            && !self
                .reason
                .selectors
                .is_some_and(|s| s.has(super::StyleSelector::Selected))
        {
            self.window_state
                .mark_descendants_with_selector_dirty(view_id, super::StyleSelector::Selected);
        }
        if old_interact_state.disabled != self.view_interact_state.is_disabled
            && !self
                .reason
                .selectors
                .is_some_and(|s| s.has(super::StyleSelector::Disabled))
        {
            self.window_state
                .mark_descendants_with_selector_dirty(view_id, super::StyleSelector::Disabled);
        }

        if self.window_state.capture.is_some() {
            CaptureState::capture_style(view_id, self, view_state.borrow().computed_style.clone());
        }

        if did_refresh_style || self.reason.has_transition() || self.reason.has_visiblity() {
            // ─────────────────────────────────────────────────────────────────────
            // Phase 8: visibility transitions and set taffy style
            // ─────────────────────────────────────────────────────────────────────

            let parent_set_hidden = {
                let view_state = view_id.state();
                let view_state = view_state.borrow();
                view_state.parent_set_style_interaction.hidden
            };
            let display_override = if !parent_set_hidden {
                let (old_phase, computed_display) = {
                    let vs = view_state.borrow();
                    (vs.visibility.phase, vs.combined_style.builtin().display())
                };
                let mut phase = old_phase;

                phase.transition(
                    computed_display,
                    || {
                        let count = animations_on_remove(view_id, Scope::current());
                        let mut vs = view_state.borrow_mut();
                        if count > 0 {
                            vs.animation_state_mut().num_waiting_animations = count;
                        } else if let Some(anim) = &mut vs.animation_state {
                            anim.num_waiting_animations = 0;
                        }
                        count > 0
                    },
                    || animations_on_create(view_id),
                    || stop_reset_remove_animations(view_id),
                    || view_state.borrow().num_waiting_animations(),
                );

                if old_phase != phase {
                    view_state.borrow_mut().visibility.phase = phase;
                }
                phase.get_display_override()
            } else {
                // parent set hidden - no transition
                Some(taffy::Display::None)
            };

            {
                // ─────────────────────────────────────────────────────────────────────
                // Phase 8.1: Get the final hidden state for view queries, layout, etc.
                // Update taffy style if layout properties changed (must happen after visibility phase override)
                // ─────────────────────────────────────────────────────────────────────
                let vs = view_state.borrow();
                let is_hidden_final = self.view_interact_state.is_hidden
                    || display_override.is_some_and(|d| d == taffy::Display::None);
                let mut taffy_style = if let Some(lp) = &vs.layout_props {
                    vs.combined_style.to_taffy_style_with_layout_props(lp)
                } else {
                    vs.combined_style
                        .to_taffy_style_with_font_size_cx(vs.font_size_cx)
                };
                if let Some(display_override) = display_override {
                    taffy_style.display = display_override;
                }
                if self.window_state.fixed_elements.contains(&view_id)
                    && vs.combined_style.builtin().is_fixed()
                {
                    let root_size = self.window_state.root_size / self.window_state.user_scale;
                    self.window_state
                        .apply_fixed_sizing(&mut taffy_style, root_size);
                }

                let taffy_node = vs.layout_id;
                let taffy_rc = view_id.taffy();
                let mut taffy = taffy_rc.borrow_mut();
                if taffy.style(taffy_node).ok() != Some(&taffy_style) {
                    taffy.set_style(taffy_node, taffy_style).unwrap();
                    if !is_hidden_final {
                        self.window_state.needs_layout = true;
                    }
                }
                drop(taffy);
                // ─────────────────────────────────────────────────────────────────────
                // Phase 8.2: Update box tree visiblity dependent props  (must happen after visibility phase override)
                // ─────────────────────────────────────────────────────────────────────
                let focus_nav_changed;
                {
                    let box_tree = view_id.box_tree();
                    let element_id = vs.element_id;
                    let box_tree = &mut box_tree.borrow_mut();
                    let old_flags = box_tree.flags(element_id.0).unwrap_or(NodeFlags::empty());
                    let old_focus = box_tree.focus_nav_meta(element_id.0).unwrap_or_default();
                    let mut flags = NodeFlags::empty();
                    // need to update this after visibility.
                    if (vs.computed_style.builtin().pointer_events()
                        != Some(crate::style::PointerEvents::None))
                        && !is_hidden_final
                    {
                        flags |= NodeFlags::PICKABLE;
                    }
                    if !is_hidden_final {
                        flags |= NodeFlags::VISIBLE;
                    }
                    if old_flags != flags {
                        box_tree.set_flags(element_id.0, flags);
                    }
                    let effective_focus = vs.computed_style.builtin().set_focus();
                    let focusable = effective_focus.is_focusable()
                        && !is_hidden_final
                        && !self.view_interact_state.is_disabled;
                    let keyboard_navigable = effective_focus.allows_keyboard_navigation()
                        && !is_hidden_final
                        && !self.view_interact_state.is_disabled;
                    let mut new_focus = old_focus;
                    new_focus.set_focusable(focusable);
                    new_focus.set_keyboard_navigable(keyboard_navigable);
                    focus_nav_changed = old_focus != new_focus;
                    if focus_nav_changed {
                        box_tree.set_focus_nav_meta(element_id.0, new_focus);
                    }

                    let new_z_index = vs.combined_style.builtin().z_index().unwrap_or(0);

                    // Get old z-index from box tree
                    let old_z_index = box_tree.z_index(element_id.0).unwrap_or(0);
                    if old_z_index != new_z_index {
                        box_tree.set_z_index(element_id.0, new_z_index);
                    }
                }
                if focus_nav_changed {
                    self.window_state.invalidate_focus_nav_cache();
                }
                // ─────────────────────────────────────────────────────────────────────
                // Phase 8.3: request paint for view style changes if not hidden
                // ─────────────────────────────────────────────────────────────────────
                if !is_hidden_final && need_paint {
                    self.window_state.request_paint(view_id);
                }
            }
        }

        // ─────────────────────────────────────────────────────────────────────
        // Phase 9: Call view's style_pass
        // ─────────────────────────────────────────────────────────────────────

        view.borrow_mut().style_pass(self);
    }

    /// Resolve all nested maps in the base style for the given classes.
    /// This will use the current style cx as context and get the interaction state for the given element
    pub fn resolve_nested_maps(
        &self,
        base_style: Style,
        classes: &[StyleClassRef],
        element_id: impl Into<ElementId>,
    ) -> Style {
        let base_style_disabled = base_style.builtin().set_disabled();
        let base_style_selected = base_style.builtin().set_selected();
        let base_style_hidden = base_style.builtin().display() == taffy::Display::None;
        let mut view_interact_state = Self::get_interact_state(self.window_state, element_id);
        view_interact_state.is_disabled |= base_style_disabled;
        view_interact_state.is_selected |= base_style_selected;
        view_interact_state.is_hidden |= base_style_hidden;
        resolve_nested_maps(
            base_style,
            &mut view_interact_state,
            self.window_state.screen_size_bp,
            classes,
            &self.inherited,
            &self.class_context,
        )
        .0
    }

    /// The base style the base style for this view that will override any inherited properties
    pub fn resolve_nested_maps_with_state(
        &self,
        base_style: Style,
        classes: &[StyleClassRef],
        mut interact_state: InteractionState,
    ) -> Style {
        resolve_nested_maps(
            base_style,
            &mut interact_state,
            self.window_state.screen_size_bp,
            classes,
            &self.inherited,
            &self.class_context,
        )
        .0
    }

    pub fn now(&self) -> Instant {
        self.now
    }

    pub fn current_view(&self) -> ViewId {
        self.current_view
    }

    pub fn get_prop<P: StyleProp>(&self, _prop: P) -> Option<P::Type> {
        self.style().get_prop::<P>()
    }

    pub fn style(&self) -> Style {
        self.current_view.state().borrow().computed_style.clone()
    }

    pub fn direct_style(&self) -> &Style {
        &self.direct
    }

    pub fn indirect_style(&self) -> &Style {
        &self.inherited
    }

    pub fn request_transition(&mut self) {
        self.request_transition_for(self.current_view.get_element_id());
    }

    /// Request a transition-driven style update for a specific style target.
    ///
    /// This allows transition requests to target sub-elements instead of always
    /// assuming the owning view element.
    pub fn request_transition_for(&mut self, target: impl Into<ElementId>) {
        if !self.view_interact_state.is_hidden {
            self.window_state
                .schedule_style_with_target(target.into(), StyleReason::transition());
        }
    }

    pub fn get_interact_state(
        window_state: &WindowState,
        id: impl Into<crate::ElementId>,
    ) -> InteractionState {
        Self::get_interact_state_inner(window_state, id, true)
    }

    pub(crate) fn get_interact_state_inner(
        window_state: &WindowState,
        id: impl Into<crate::ElementId>,
        compute_structural_index: bool,
    ) -> InteractionState {
        let id: crate::ElementId = id.into();
        let view_id = id.owning_id();
        let (style_parent, parent_override) = {
            let view_state = view_id.state();
            let view_state = view_state.borrow();
            (
                view_state.style_cx_parent().or_else(|| view_id.parent()),
                view_state.parent_set_style_interaction,
            )
        };
        let parent_cx = style_parent
            .map(|p| p.state().borrow().style_interaction_cx)
            .unwrap_or_default();
        // Only scan sibling list when structural selectors (:first-child, :nth-child, etc.)
        // are actually present on this view or its class context (avoids O(N^2) styling).
        let (child_index, sibling_count) =
            if compute_structural_index && let Some(parent) = style_parent {
                parent.with_children(|siblings| {
                    let pos = siblings
                        .iter()
                        .position(|child| *child == view_id)
                        .or_else(|| {
                            let mut cursor = view_id.parent();
                            while let Some(ancestor) = cursor {
                                if ancestor.parent() == Some(parent) {
                                    return siblings.iter().position(|child| *child == ancestor);
                                }
                                cursor = ancestor.parent();
                            }
                            None
                        });
                    (pos.map(|i| i + 1), siblings.len())
                })
            } else {
                (None, 0)
            };

        InteractionState {
            is_selected: parent_override.selected | parent_cx.selected,
            is_disabled: parent_override.disabled | parent_cx.disabled,
            is_hidden: parent_override.hidden | parent_cx.hidden,
            is_hovered: window_state.is_hovered(id),
            is_focused: window_state.is_focused(id),
            is_focus_within: window_state.is_focus_within(id),
            is_active: window_state.is_active(id),
            is_dark_mode: window_state.is_dark_mode(),
            is_file_hover: window_state.is_file_hover(id),
            using_keyboard_navigation: window_state.keyboard_navigation,
            child_index,
            sibling_count,
            window_width: window_state.root_size.width,
        }
    }
}

// Animation helper functions used by StyleCx::style_view

static VIEW_STYLE_PROPS_BLOOM: std::sync::LazyLock<u128> = std::sync::LazyLock::new(|| {
    use super::*;
    BorderTopLeftRadius::key().bloom_bit()
        | BorderTopRightRadius::key().bloom_bit()
        | BorderBottomLeftRadius::key().bloom_bit()
        | BorderBottomRightRadius::key().bloom_bit()
        | BorderProgress::key().bloom_bit()
        | Outline::key().bloom_bit()
        | OutlineColor::key().bloom_bit()
        | OutlineProgress::key().bloom_bit()
        | BorderLeftColor::key().bloom_bit()
        | BorderTopColor::key().bloom_bit()
        | BorderRightColor::key().bloom_bit()
        | BorderBottomColor::key().bloom_bit()
        | Background::key().bloom_bit()
        | BoxShadowProp::key().bloom_bit()
        | Opacity::key().bloom_bit()
});

static TRANSFORM_PROPS_BLOOM: std::sync::LazyLock<u128> = std::sync::LazyLock::new(|| {
    use super::*;
    ScaleX::key().bloom_bit()
        | ScaleY::key().bloom_bit()
        | TranslateX::key().bloom_bit()
        | TranslateY::key().bloom_bit()
        | Rotation::key().bloom_bit()
        | RotateAbout::key().bloom_bit()
        | ScaleAbout::key().bloom_bit()
        | Transform::key().bloom_bit()
        | OverflowX::key().bloom_bit()
        | OverflowY::key().bloom_bit()
});

fn animations_on_remove(id: ViewId, scope: Scope) -> u16 {
    let mut wait_for = 0;
    let state = id.state();
    let mut state = state.borrow_mut();
    let mut request_style = false;
    if let Some(anim_state) = &mut state.animation_state {
        anim_state.num_waiting_animations = 0;
        for anim in &mut anim_state.animations.stack {
            if anim.run_on_remove && !matches!(anim.repeat_mode, RepeatMode::LoopForever) {
                anim.reverse_mut();
                request_style = true;
                wait_for += 1;
                let trigger = anim.on_visual_complete_trigger();
                scope.create_updater(
                    move || trigger.track(),
                    move |_| {
                        id.transition_anim_complete();
                    },
                );
            }
        }
    }
    drop(state);
    if request_style {
        id.request_style(StyleReason::animation());
    }

    id.children()
        .into_iter()
        .fold(wait_for, |acc, id| acc + animations_on_remove(id, scope))
}

fn stop_reset_remove_animations(id: ViewId) {
    let state = id.state();
    let mut state = state.borrow_mut();
    let mut request_style = false;
    if let Some(anim_state) = &mut state.animation_state {
        for anim in &mut anim_state.animations.stack {
            if anim.run_on_remove
                && anim.state_kind() == AnimStateKind::PassInProgress
                && !matches!(anim.repeat_mode, RepeatMode::LoopForever)
            {
                anim.start_mut();
                request_style = true;
            }
        }
    }
    drop(state);
    if request_style {
        id.request_style(StyleReason::animation());
    }

    id.children()
        .into_iter()
        .for_each(stop_reset_remove_animations)
}

fn animations_on_create(id: ViewId) {
    let state = id.state();
    let mut state = state.borrow_mut();
    let mut request_style = false;
    if let Some(anim_state) = &mut state.animation_state {
        anim_state.num_waiting_animations = 0;
        for anim in &mut anim_state.animations.stack {
            if anim.run_on_create && !matches!(anim.repeat_mode, RepeatMode::LoopForever) {
                anim.start_mut();
                request_style = true;
            }
        }
    }
    drop(state);
    if request_style {
        id.request_style(StyleReason::animation());
    }

    id.children().into_iter().for_each(animations_on_create);
}
