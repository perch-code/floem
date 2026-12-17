use std::{cell::RefCell, rc::Rc, sync::Arc};

use peniko::kurbo::{Point, Rect, Size};

use crate::{
    ViewId,
    context::Phases,
    custom_event,
    event::Event,
    style::{NoWrapOverflow, TextOverflow},
    view::{FinalizeFn, MeasureFn},
};

use super::{Alignment, Attrs, AttrsList, TextLayout, TextSelection, TextWrapMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AvailableLayoutKind {
    Aligned,
    Wrapped,
    SingleLine { byte_end: usize },
    Ellipsis { byte_end: usize, dots: bool },
}

const LINE_BREAKS: [char; 7] = [
    '\n', '\r', '\u{000B}', '\u{000C}', '\u{0085}', '\u{2028}', '\u{2029}',
];

/// Byte offset of the first line break in `text`, and whether any non-whitespace
/// content follows it.
fn first_line_break(text: &str) -> Option<(usize, bool)> {
    let end = text.find(LINE_BREAKS)?;
    let has_more = text[end..]
        .chars()
        .any(|c| !LINE_BREAKS.contains(&c) && !c.is_whitespace());
    Some((end, has_more))
}

/// Event fired when a text view's overflow state changes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextOverflowChanged {
    /// Whether the text is currently overflowing its bounds
    pub is_overflowing: bool,
}
custom_event!(TextOverflowChanged);

/// Shared text layout state used by text-based views.
///
/// This type owns the base layout plus any derived overflow layout used for
/// wrapping, alignment, or ellipsis handling. It is intended to be shared by
/// text-oriented views such as labels, rich text, and text inputs.
#[derive(Clone)]
pub struct TextLayoutState {
    text_layout: Option<TextLayout>,
    /// Unwrapped/unaligned natural size of `text_layout`, recorded when text is shaped
    /// so `text_layout` can be reflowed in-place for `Wrapped`/`Aligned` without retaining
    /// a second cloned `parley::Layout`.
    natural_size: Size,
    available_width: Option<f32>,
    available_text_layout: Option<TextLayout>,
    available_layout_kind: Option<AvailableLayoutKind>,
    attrs_list: AttrsList,
    text_align: Option<Alignment>,
    text_overflow: TextOverflow,
    last_overflow_state: Option<bool>,
    view_id: Option<ViewId>,
    /// Sizes already measured from the base layout, by width constraint
    /// and overflow. Taffy measures a leaf several times in a pass, and
    /// an ellipsis measure shapes the cut text from scratch.
    measured: Vec<(Option<u32>, TextOverflow, peniko::kurbo::Size)>,
    /// The width of the ellipsis in the base layout's attributes.
    ellipsis_width: Option<f32>,
    /// Last width passed to `finalize_for_width` for the current base layout.
    last_finalized_width: Option<f32>,
    /// Reusable derived layout computed during `measure_overflow_size`, so
    /// `finalize_for_width` avoids cloning and re-shaping/re-wrapping the same text.
    last_measured_layout: Option<(Option<u32>, AvailableLayoutKind, TextLayout)>,
}

/// How many measured sizes a text keeps. Taffy asks a leaf for its
/// min-content, max-content and definite sizes, and a width or two more
/// as its container settles.
const MEASURED_CAPACITY: usize = 8;

impl TextLayoutState {
    /// Creates empty shared text-layout state.
    pub fn new(view_id: Option<ViewId>) -> Self {
        Self {
            text_layout: None,
            natural_size: Size::ZERO,
            available_width: None,
            available_text_layout: None,
            available_layout_kind: None,
            attrs_list: AttrsList::new(Attrs::new()),
            text_align: None,
            text_overflow: TextOverflow::NoWrap(NoWrapOverflow::Clip),
            last_overflow_state: None,
            view_id,
            measured: Vec::new(),
            ellipsis_width: None,
            last_finalized_width: None,
            last_measured_layout: None,
        }
    }

    /// Replaces the base text, attributes, and alignment for this state.
    pub fn set_text(&mut self, text: &str, attrs_list: AttrsList, text_align: Option<Alignment>) {
        self.set_text_shared(Arc::from(text), attrs_list, text_align);
    }

    /// Replaces the base text using a shared `Arc<str>` to avoid duplicating label strings.
    pub fn set_text_shared(
        &mut self,
        text: Arc<str>,
        attrs_list: AttrsList,
        text_align: Option<Alignment>,
    ) {
        self.attrs_list = attrs_list.clone();
        self.text_align = text_align;

        let mut text_layout = TextLayout::new();
        self.apply_text_overflow(&mut text_layout);
        text_layout.set_text_shared(text, attrs_list, text_align);
        self.natural_size = text_layout.size();
        self.text_layout = Some(text_layout);
        self.clear_measured();
        self.clear_overflow_state();
    }

    /// Replaces the base text, attributes, alignment, and overflow mode in a single shape pass.
    pub fn set_text_with_overflow(
        &mut self,
        text: &str,
        attrs_list: AttrsList,
        text_align: Option<Alignment>,
        text_overflow: TextOverflow,
    ) {
        self.text_overflow = text_overflow;
        self.set_text(text, attrs_list, text_align);
    }

    /// Replaces the base text (shared `Arc<str>`), attributes, alignment, and overflow mode.
    pub fn set_text_shared_with_overflow(
        &mut self,
        text: Arc<str>,
        attrs_list: AttrsList,
        text_align: Option<Alignment>,
        text_overflow: TextOverflow,
    ) {
        self.text_overflow = text_overflow;
        self.set_text_shared(text, attrs_list, text_align);
    }

    /// Sets the overflow behavior used when finalizing constrained layouts.
    pub fn set_text_overflow(&mut self, text_overflow: TextOverflow) {
        if self.text_overflow != text_overflow {
            self.text_overflow = text_overflow;
            if let Some(current_text) = self.text().map(Arc::<str>::from) {
                let mut text_layout = TextLayout::new();
                self.apply_text_overflow(&mut text_layout);
                text_layout.set_text_shared(current_text, self.attrs_list.clone(), self.text_align);
                self.natural_size = text_layout.size();
                self.text_layout = Some(text_layout);
            }
            self.clear_measured();
            self.clear_overflow_state();
        }
    }

    /// Returns the current base text, if any.
    pub fn text(&self) -> Option<&str> {
        self.text_layout.as_ref().map(TextLayout::text)
    }

    /// Returns the layout that should currently be painted.
    ///
    /// This prefers a derived overflow/alignment layout when one is active.
    pub fn get_effective_text_layout(&self) -> Option<&TextLayout> {
        self.available_text_layout
            .as_ref()
            .or(self.text_layout.as_ref())
    }

    /// Runs `with` on the effective layout, falling back to an empty layout.
    pub fn with_effective_text_layout<O>(&self, with: impl FnOnce(&TextLayout) -> O) -> O {
        if let Some(layout) = self.available_text_layout.as_ref() {
            with(layout)
        } else if let Some(layout) = self.text_layout.as_ref() {
            with(layout)
        } else {
            let layout = TextLayout::new();
            with(&layout)
        }
    }

    fn build_layout(&self, text: &str) -> TextLayout {
        let mut layout = TextLayout::new();
        self.apply_text_overflow(&mut layout);
        layout.set_text(text, self.attrs_list.clone(), self.text_align);
        layout
    }

    fn apply_text_overflow(&self, layout: &mut TextLayout) {
        match self.text_overflow {
            TextOverflow::NoWrap(_) => layout.set_text_wrap_mode(TextWrapMode::NoWrap),
            TextOverflow::Wrap { overflow_wrap, .. } => {
                layout.set_text_wrap_mode(TextWrapMode::Wrap);
                layout.set_overflow_wrap(overflow_wrap);
            }
        }
    }

    /// The ellipsis's width, from `ellipsis_width` once it is known. The
    /// caller keeps it there.
    fn dots_width(&self) -> f32 {
        self.ellipsis_width
            .unwrap_or_else(|| self.build_layout("...").size().width as f32)
    }

    /// Forgets what was measured from the base layout, which has changed.
    fn clear_measured(&mut self) {
        self.measured.clear();
        self.ellipsis_width = None;
        self.last_measured_layout = None;
    }

    fn ellipsis_text(base_text: &str, byte_end: usize, dots: bool) -> String {
        match (byte_end, dots) {
            (0, false) => String::new(),
            (0, true) => "...".to_string(),
            (_, false) => base_text[..byte_end].to_string(),
            (_, true) => format!("{}...", &base_text[..byte_end]),
        }
    }

    fn hit_test_byte_end(text_layout: &TextLayout, x: f32) -> usize {
        text_layout
            .hit_test(Point::new(x as f64, 0.0))
            .map(|cursor| {
                text_layout
                    .selection_text_range(&text_layout.collapsed_selection(cursor))
                    .start
            })
            .unwrap_or(0)
    }

    /// Resolves how `TextOverflow::NoWrap(NoWrapOverflow::Ellipsis)` lays out at
    /// `width_constraint`: `None` when the base layout already fits on one line,
    /// otherwise the derived single-line layout kind and whether text is hidden.
    fn ellipsis_plan(
        &mut self,
        width_constraint: Option<f32>,
    ) -> Option<(AvailableLayoutKind, bool)> {
        let line_break = first_line_break(self.text_layout.as_ref()?.text());
        match line_break {
            None => {
                let available_width = width_constraint?;
                let natural_width = self.natural_size.width as f32;
                if natural_width <= available_width {
                    return None;
                }
                let dots_width = self.dots_width();
                self.ellipsis_width = Some(dots_width);
                let width_left = available_width - dots_width;
                let byte_end = Self::hit_test_byte_end(self.text_layout.as_ref()?, width_left);
                Some((
                    AvailableLayoutKind::Ellipsis {
                        byte_end,
                        dots: byte_end > 0,
                    },
                    true,
                ))
            }
            Some((line_end, true)) => {
                let Some(available_width) = width_constraint else {
                    return Some((
                        AvailableLayoutKind::Ellipsis {
                            byte_end: line_end,
                            dots: true,
                        },
                        true,
                    ));
                };
                let dots_width = self.dots_width();
                self.ellipsis_width = Some(dots_width);
                let width_left = available_width - dots_width;
                if width_left < 0.0 {
                    return Some((
                        AvailableLayoutKind::Ellipsis {
                            byte_end: 0,
                            dots: false,
                        },
                        true,
                    ));
                }
                let byte_end =
                    Self::hit_test_byte_end(self.text_layout.as_ref()?, width_left).min(line_end);
                Some((
                    AvailableLayoutKind::Ellipsis {
                        byte_end,
                        dots: true,
                    },
                    true,
                ))
            }
            Some((line_end, false)) => {
                let Some(available_width) = width_constraint else {
                    return Some((
                        AvailableLayoutKind::SingleLine { byte_end: line_end },
                        false,
                    ));
                };
                let first_line_width = self
                    .build_layout(&self.text_layout.as_ref()?.text()[..line_end])
                    .size()
                    .width as f32;
                if first_line_width <= available_width {
                    return Some((
                        AvailableLayoutKind::SingleLine { byte_end: line_end },
                        false,
                    ));
                }
                let dots_width = self.dots_width();
                self.ellipsis_width = Some(dots_width);
                let width_left = available_width - dots_width;
                let byte_end =
                    Self::hit_test_byte_end(self.text_layout.as_ref()?, width_left).min(line_end);
                Some((
                    AvailableLayoutKind::Ellipsis {
                        byte_end,
                        dots: byte_end > 0,
                    },
                    true,
                ))
            }
        }
    }

    /// Iterates selection rectangles for a Parley selection in view coordinates.
    pub fn selection_rects_for_selection(
        &self,
        selection: &TextSelection,
        text_origin: Point,
        mut f: impl FnMut(Rect),
    ) {
        self.with_effective_text_layout(|layout| {
            layout.selection_geometry_with_line_metrics(selection, |x0, y0, x1, y1| {
                let rect = Rect::new(
                    x0 + text_origin.x,
                    y0 + text_origin.y,
                    x1 + text_origin.x,
                    y1 + text_origin.y,
                );
                if rect.width() > 0.0 && rect.height() > 0.0 {
                    f(rect);
                }
            });
        });
    }

    /// Iterates selection rectangles for a byte range in view coordinates.
    pub fn selection_rects_for_byte_range(
        &self,
        start: usize,
        end: usize,
        text_origin: Point,
        mut f: impl FnMut(Rect),
    ) {
        self.with_effective_text_layout(|layout| {
            let selection = layout.selection_from_byte_range(start, end);
            layout.selection_geometry_with_line_metrics(&selection, |x0, y0, x1, y1| {
                let rect = Rect::new(
                    x0 + text_origin.x,
                    y0 + text_origin.y,
                    x1 + text_origin.x,
                    y1 + text_origin.y,
                );
                if rect.width() > 0.0 && rect.height() > 0.0 {
                    f(rect);
                }
            });
        });
    }

    /// Returns the origin that vertically centers the effective layout in `content_rect`.
    pub fn centered_text_origin(&self, content_rect: Rect) -> Point {
        let mut origin = content_rect.origin();
        self.with_effective_text_layout(|layout| {
            let (min_y, max_y) = layout
                .centering_bounds_y()
                .map(|(min_y, max_y)| (min_y as f64, max_y as f64))
                .unwrap_or((0.0, layout.size().height));
            let text_height = (max_y - min_y).max(0.0);
            let y_offset = ((content_rect.height() - text_height).max(0.0)) * 0.5 - min_y;
            origin.y += y_offset;
        });
        origin
    }

    /// Clears any cached derived overflow/alignment layout.
    pub fn clear_overflow_state(&mut self) {
        self.available_width = None;
        self.available_text_layout = None;
        self.available_layout_kind = None;
        self.last_finalized_width = None;
    }

    #[inline]
    pub(crate) fn needs_finalize_for_width(&self, width: f32) -> bool {
        self.text_layout.is_some()
            && self.last_finalized_width.map(f32::to_bits) != Some(width.to_bits())
    }

    /// Returns the base text layout before overflow-specific derivation.
    pub fn get_text_layout(&self) -> Option<&TextLayout> {
        self.text_layout.as_ref()
    }

    /// Computes the size the text would occupy under the given width constraint.
    ///
    /// This does not mutate the currently visible effective layout.
    pub fn compute_overflow_size(
        &mut self,
        width_constraint: Option<f32>,
        text_overflow: TextOverflow,
    ) -> peniko::kurbo::Size {
        let key = width_constraint.map(f32::to_bits);
        if let Some((_, _, size)) = self
            .measured
            .iter()
            .find(|(width, overflow, _)| *width == key && *overflow == text_overflow)
        {
            return *size;
        }
        let size = self.measure_overflow_size(width_constraint, text_overflow);
        if self.measured.len() == MEASURED_CAPACITY {
            self.measured.remove(0);
        }
        self.measured.push((key, text_overflow, size));
        size
    }

    fn measure_overflow_size(
        &mut self,
        width_constraint: Option<f32>,
        text_overflow: TextOverflow,
    ) -> peniko::kurbo::Size {
        if self.text_layout.is_none() {
            return peniko::kurbo::Size::new(0.0, 14.0);
        }

        if matches!(
            text_overflow,
            TextOverflow::NoWrap(NoWrapOverflow::Ellipsis)
        ) {
            return match self.ellipsis_plan(width_constraint) {
                None => self.natural_size,
                Some((kind @ AvailableLayoutKind::SingleLine { byte_end }, _)) => {
                    let text = self.text_layout.as_ref().unwrap().text()[..byte_end].to_string();
                    let layout = self.build_layout(&text);
                    let size = layout.size();
                    self.last_measured_layout = Some((None, kind, layout));
                    size
                }
                Some((kind @ AvailableLayoutKind::Ellipsis { byte_end, dots }, _)) => {
                    let text = Self::ellipsis_text(
                        self.text_layout.as_ref().unwrap().text(),
                        byte_end,
                        dots,
                    );
                    let layout = self.build_layout(&text);
                    let size = layout.size();
                    self.last_measured_layout = Some((None, kind, layout));
                    size
                }
                _ => unreachable!(),
            };
        }

        let Some(available_width) = width_constraint else {
            return self.natural_size;
        };

        match text_overflow {
            TextOverflow::Wrap { .. } => {
                let mut layout = self.text_layout.as_ref().unwrap().clone();
                layout.set_size(available_width, f32::MAX);
                let size = layout.size();
                self.last_measured_layout = Some((
                    Some(available_width.to_bits()),
                    AvailableLayoutKind::Wrapped,
                    layout,
                ));
                size
            }
            _ => peniko::kurbo::Size::new(available_width as f64, self.natural_size.height),
        }
    }

    /// Finalizes the effective layout for the given width.
    ///
    /// This updates the cached derived layout used for painting and emits a
    /// [`TextOverflowChanged`] event when the overflowing state changes.
    pub fn finalize_for_width(&mut self, final_width: f32) {
        if self.text_layout.is_none() {
            return;
        }
        if self.last_finalized_width.map(f32::to_bits) == Some(final_width.to_bits()) {
            return;
        }

        let overflows = if matches!(
            self.text_overflow,
            TextOverflow::NoWrap(NoWrapOverflow::Ellipsis)
        ) {
            let plan = self.ellipsis_plan(Some(final_width));
            let overflows = plan.is_some_and(|(_, overflows)| overflows);
            match plan {
                None => {
                    if self.text_align.is_some() {
                        let needs_rebuild = self.available_width != Some(final_width)
                            || self.available_text_layout.is_none()
                            || self.available_layout_kind != Some(AvailableLayoutKind::Aligned);
                        if needs_rebuild {
                            let mut layout = self.text_layout.as_ref().unwrap().clone();
                            layout.set_size(final_width, f32::MAX);
                            self.available_text_layout = Some(layout);
                            self.available_layout_kind = Some(AvailableLayoutKind::Aligned);
                            self.available_width = Some(final_width);
                        }
                    } else {
                        self.clear_overflow_state();
                    }
                }
                Some((next_kind, _)) => {
                    if self.available_width != Some(final_width) {
                        let needs_rebuild = self.available_layout_kind != Some(next_kind)
                            || self.available_text_layout.is_none()
                            || self.text_align.is_some();
                        if needs_rebuild {
                            let mut layout = if self
                                .last_measured_layout
                                .as_ref()
                                .is_some_and(|(w, k, _)| w.is_none() && *k == next_kind)
                            {
                                self.last_measured_layout.take().unwrap().2
                            } else {
                                let new_text = match next_kind {
                                    AvailableLayoutKind::SingleLine { byte_end } => {
                                        self.text_layout.as_ref().unwrap().text()[..byte_end]
                                            .to_string()
                                    }
                                    AvailableLayoutKind::Ellipsis { byte_end, dots } => {
                                        Self::ellipsis_text(
                                            self.text_layout.as_ref().unwrap().text(),
                                            byte_end,
                                            dots,
                                        )
                                    }
                                    _ => unreachable!(),
                                };
                                self.build_layout(&new_text)
                            };
                            if self.text_align.is_some() {
                                layout.set_size(final_width, f32::MAX);
                            }
                            self.available_text_layout = Some(layout);
                            self.available_layout_kind = Some(next_kind);
                        }
                        self.available_width = Some(final_width);
                    }
                }
            }
            overflows
        } else {
            let natural_width = self.natural_size.width as f32;
            let overflows = natural_width > final_width;

            if !overflows {
                if self.text_align.is_some() {
                    let needs_rebuild = self.available_width != Some(final_width)
                        || self.available_layout_kind != Some(AvailableLayoutKind::Aligned);
                    if needs_rebuild {
                        self.text_layout
                            .as_mut()
                            .unwrap()
                            .set_size(final_width, f32::MAX);
                        self.available_text_layout = None;
                        self.available_layout_kind = Some(AvailableLayoutKind::Aligned);
                        self.available_width = Some(final_width);
                    }
                } else {
                    if self.available_layout_kind.is_some() {
                        self.text_layout.as_mut().unwrap().clear_size();
                    }
                    self.clear_overflow_state();
                }
            } else if self.available_width != Some(final_width)
                || self.available_layout_kind != Some(AvailableLayoutKind::Wrapped)
            {
                match self.text_overflow {
                    TextOverflow::Wrap { .. } => {
                        if self.last_measured_layout.as_ref().is_some_and(|(w, k, _)| {
                            *w == Some(final_width.to_bits()) && *k == AvailableLayoutKind::Wrapped
                        }) {
                            let layout = self.last_measured_layout.take().unwrap().2;
                            self.text_layout = Some(layout);
                        } else {
                            self.text_layout
                                .as_mut()
                                .unwrap()
                                .set_size(final_width, f32::MAX);
                        }
                        self.available_text_layout = None;
                        self.available_layout_kind = Some(AvailableLayoutKind::Wrapped);
                        self.available_width = Some(final_width);
                    }
                    _ => {
                        if self.available_layout_kind.is_some() {
                            self.text_layout.as_mut().unwrap().clear_size();
                        }
                        self.clear_overflow_state();
                    }
                }
            }
            overflows
        };

        // Always drop any unused probe layout cached during Taffy's measure pass.
        self.last_measured_layout = None;

        let overflow_changed = self.last_overflow_state != Some(overflows);
        self.last_overflow_state = Some(overflows);
        self.last_finalized_width = Some(final_width);

        if overflow_changed && let Some(id) = self.view_id {
            id.route_event(
                Event::new_custom(TextOverflowChanged {
                    is_overflowing: overflows,
                }),
                crate::event::RouteKind::Directed {
                    target: id.get_element_id(),
                    phases: Phases::TARGET,
                },
            );
        }
    }

    /// Creates a Taffy measure function backed by this shared text-layout state.
    pub fn create_taffy_layout_fn(layout_data: Rc<RefCell<Self>>) -> Box<MeasureFn> {
        Box::new(
            move |known_dimensions, available_space, node_id, _style, measure_ctx| {
                use taffy::*;

                measure_ctx.needs_finalization(node_id);

                let (has_text_layout, text_overflow) = {
                    let layout_data = layout_data.borrow();
                    let has_text = layout_data.text_layout.is_some();
                    (has_text, layout_data.text_overflow)
                };

                if !has_text_layout {
                    return Size {
                        width: known_dimensions.width.unwrap_or(0.0),
                        height: known_dimensions.height.unwrap_or(14.0),
                    };
                }

                let width_constraint: Option<f32> =
                    known_dimensions.width.or(match available_space.width {
                        AvailableSpace::Definite(w) => Some(w),
                        AvailableSpace::MinContent => match text_overflow {
                            TextOverflow::Wrap { .. } => Some(5.),
                            TextOverflow::NoWrap(NoWrapOverflow::Ellipsis) => Some(5.),
                            TextOverflow::NoWrap(NoWrapOverflow::Clip) => None,
                        },
                        AvailableSpace::MaxContent => None,
                    });

                let text_size = {
                    let mut layout_data = layout_data.borrow_mut();
                    let size = layout_data.compute_overflow_size(width_constraint, text_overflow);
                    // Unless its width is known, the node takes the width
                    // measured here, so the height has to be the text's at
                    // that width. Wrapped text comes out wider than the
                    // constraint when a word does not fit in it, as every
                    // word does not at the min-content probe's 5px, and at
                    // the word's width the other words share lines they
                    // did not at the constraint. Taffy's cache hands this
                    // size to a later query at exactly this width.
                    match (known_dimensions.width, width_constraint, text_overflow) {
                        (None, Some(constraint), TextOverflow::Wrap { .. })
                            if size.width as f32 > constraint =>
                        {
                            layout_data
                                .compute_overflow_size(Some(size.width as f32), text_overflow)
                        }
                        _ => size,
                    }
                };

                Size {
                    width: known_dimensions.width.unwrap_or(text_size.width as f32) + 1.,
                    height: known_dimensions.height.unwrap_or(text_size.height as f32),
                }
            },
        )
    }

    /// Creates a Taffy finalize function backed by this shared text-layout state.
    pub fn create_finalize_fn(layout_data: Rc<RefCell<Self>>) -> Box<FinalizeFn> {
        Box::new(move |_node_id, layout| {
            let mut layout_data = layout_data.borrow_mut();
            layout_data.finalize_for_width(layout.content_box_width());
        })
    }
}

#[cfg(test)]
mod tests {
    use super::TextLayoutState;
    use crate::{
        style::{NoWrapOverflow, TextOverflow},
        text::{Attrs, AttrsList},
        view::{LayoutNodeCx, MeasureCx},
    };
    use std::{cell::RefCell, rc::Rc};
    use taffy::{AvailableSpace, Size, Style, TaffyTree};

    /// A measure is kept until the text changes, and new text is measured
    /// again at the same width.
    #[test]
    fn a_kept_measure_goes_with_its_text() {
        let ellipsis = TextOverflow::NoWrap(NoWrapOverflow::Ellipsis);
        let state = |text: &str| {
            let mut state = TextLayoutState::new(None);
            state.set_text(text, AttrsList::new(Attrs::new()), None);
            state.set_text_overflow(ellipsis);
            state
        };

        let mut kept = state("a much longer piece of text");
        let cut = kept.compute_overflow_size(Some(60.0), ellipsis);
        assert_eq!(kept.compute_overflow_size(Some(60.0), ellipsis), cut);

        kept.set_text("ab", AttrsList::new(Attrs::new()), None);
        let short = kept.compute_overflow_size(Some(60.0), ellipsis);
        assert!(short.width < cut.width, "{short:?} is not under {cut:?}");
        assert_eq!(
            state("ab").compute_overflow_size(Some(60.0), ellipsis),
            short
        );
    }

    /// A capital centred in a box has its ink's middle at the box's
    /// middle. Centring on the ascent put it low by half the room the font
    /// keeps above its capitals: about 0.13em in San Francisco. A font
    /// that names no cap height is centred the same way, on its `H`:
    /// DejaVu Sans, which Linux lays this out in, stayed 0.1em low.
    #[test]
    fn centred_text_puts_a_capitals_middle_at_the_boxs_middle() {
        use parley::layout::PositionedLayoutItem;
        use parley::swash::{FontRef, scale::ScaleContext};
        use peniko::kurbo::Rect;

        let mut state = TextLayoutState::new(None);
        state.set_text("H", AttrsList::new(Attrs::new().font_size(100.0)), None);
        let origin = state.centered_text_origin(Rect::new(0.0, 0.0, 200.0, 200.0));

        let layout = state.get_text_layout().expect("a layout");
        let mut ink = None;
        for line in layout.parley_layout().lines() {
            for item in line.items() {
                let PositionedLayoutItem::GlyphRun(run) = item else {
                    continue;
                };
                let font = run.run().font();
                let font = FontRef::from_index(font.data.data(), font.index as usize).unwrap();
                let mut context = ScaleContext::new();
                let mut scaler = context.builder(font).size(run.run().font_size()).build();
                for glyph in run.positioned_glyphs() {
                    let bounds = scaler.scale_outline(glyph.id as u16).unwrap().bounds();
                    // swash's y points up from the baseline.
                    ink = Some((glyph.y - bounds.max.y, glyph.y - bounds.min.y));
                }
            }
        }
        let (top, bottom) = ink.expect("the H's outline");
        let middle = origin.y + f64::from(top + bottom) / 2.0;
        assert!(
            (middle - 100.0).abs() < 0.5,
            "the H's ink runs {top}..{bottom} from y {}, its middle at {middle}",
            origin.y
        );
    }

    /// An emoji centred in a box has its bitmap's middle at the box's
    /// middle. Apple Color Emoji gives its cap height as a whole em, while
    /// swash draws its bitmaps 0.125em below the baseline, so centring on
    /// the capitals put an emoji low by half of that.
    #[cfg(target_os = "macos")]
    #[test]
    fn centred_emoji_puts_its_bitmaps_middle_at_the_boxs_middle() {
        use parley::layout::PositionedLayoutItem;
        use parley::swash::{
            FontRef,
            scale::{ScaleContext, StrikeWith},
        };
        use peniko::kurbo::Rect;

        let mut state = TextLayoutState::new(None);
        state.set_text("👀", AttrsList::new(Attrs::new().font_size(16.0)), None);
        let origin = state.centered_text_origin(Rect::new(0.0, 0.0, 32.0, 32.0));

        let layout = state.get_text_layout().expect("a layout");
        let mut rows = None;
        for line in layout.parley_layout().lines() {
            for item in line.items() {
                let PositionedLayoutItem::GlyphRun(run) = item else {
                    continue;
                };
                let font = run.run().font();
                let font = FontRef::from_index(font.data.data(), font.index as usize).unwrap();
                let mut context = ScaleContext::new();
                let mut scaler = context.builder(font).size(run.run().font_size()).build();
                for glyph in run.positioned_glyphs() {
                    let Some(image) =
                        scaler.scale_color_bitmap(glyph.id as u16, StrikeWith::BestFit)
                    else {
                        continue;
                    };
                    let top = glyph.y - image.placement.top as f32;
                    rows = Some((top, top + image.placement.height as f32));
                }
            }
        }
        let (top, bottom) = rows.expect("the emoji's bitmap");
        let middle = origin.y + f64::from(top + bottom) / 2.0;
        assert!(
            (middle - 16.0).abs() < 0.5,
            "the emoji covers {top}..{bottom} from y {}, its middle at {middle}",
            origin.y
        );
    }

    #[test]
    fn taffy_layout_updates_after_text_change_for_measured_text_child() {
        let layout_data = Rc::new(RefCell::new(TextLayoutState::new(None)));
        layout_data
            .borrow_mut()
            .set_text("short", AttrsList::new(Attrs::new()), None);
        layout_data
            .borrow_mut()
            .set_text_overflow(TextOverflow::NoWrap(NoWrapOverflow::Clip));

        let text_node = {
            let mut taffy = TaffyTree::<LayoutNodeCx>::new();
            let root = taffy.new_leaf(Style::DEFAULT).unwrap();
            let wrapper = taffy.new_leaf(Style::DEFAULT).unwrap();
            let text = taffy.new_leaf(Style::DEFAULT).unwrap();
            taffy.set_children(root, &[wrapper]).unwrap();
            taffy.set_children(wrapper, &[text]).unwrap();
            let layout_fn = TextLayoutState::create_taffy_layout_fn(layout_data.clone());
            let finalize_fn = TextLayoutState::create_finalize_fn(layout_data.clone());
            taffy
                .set_node_context(
                    text,
                    Some(LayoutNodeCx::Custom {
                        measure: layout_fn,
                        finalize: Some(finalize_fn),
                    }),
                )
                .unwrap();

            let mut measure_cx = MeasureCx::default();
            taffy
                .compute_layout_with_measure(
                    root,
                    Size {
                        width: AvailableSpace::Definite(1000.0),
                        height: AvailableSpace::Definite(1000.0),
                    },
                    |known_dimensions, available_space, node_id, node_context, style| {
                        match node_context {
                            Some(LayoutNodeCx::Custom { measure, .. }) => measure(
                                known_dimensions,
                                available_space,
                                node_id,
                                style,
                                &mut measure_cx,
                            ),
                            None => Size::ZERO,
                        }
                    },
                )
                .unwrap();
            let short = taffy.layout(wrapper).unwrap().size.width;

            layout_data.borrow_mut().set_text(
                "a much longer piece of text",
                AttrsList::new(Attrs::new()),
                None,
            );

            taffy.mark_dirty(text).unwrap();
            measure_cx = MeasureCx::default();
            taffy
                .compute_layout_with_measure(
                    root,
                    Size {
                        width: AvailableSpace::Definite(1000.0),
                        height: AvailableSpace::Definite(1000.0),
                    },
                    |known_dimensions, available_space, node_id, node_context, style| {
                        match node_context {
                            Some(LayoutNodeCx::Custom { measure, .. }) => measure(
                                known_dimensions,
                                available_space,
                                node_id,
                                style,
                                &mut measure_cx,
                            ),
                            None => Size::ZERO,
                        }
                    },
                )
                .unwrap();
            let long = taffy.layout(wrapper).unwrap().size.width;
            assert!(long > short, "short={short}, long={long}");
            text
        };

        let _ = text_node;
    }

    /// An ellipsized layout stays one line even when the text has explicit line
    /// breaks and every line fits horizontally. Previously `measure_overflow_size`
    /// measured line 0 while `finalize_for_width` fell back to the full
    /// multi-line layout when `natural_width <= final_width`, painting the
    /// remaining lines outside the view's box.
    #[test]
    fn ellipsis_keeps_multiline_text_to_one_line_at_every_width() {
        let ellipsis = TextOverflow::NoWrap(NoWrapOverflow::Ellipsis);
        let make = |text: &str| {
            let mut state = TextLayoutState::new(None);
            state.set_text(text, AttrsList::new(Attrs::new().font_size(14.0)), None);
            state.set_text_overflow(ellipsis);
            state
        };

        let mut single = make("first line");
        let one_line_height = single.compute_overflow_size(Some(500.0), ellipsis).height;

        // Wide container where all lines fit horizontally.
        let mut multi = make("first line\nsecond line\nthird line");
        let max_content = multi.compute_overflow_size(None, ellipsis);
        assert!(
            (max_content.height - one_line_height).abs() < 0.5,
            "max-content height {} != one line {}",
            max_content.height,
            one_line_height
        );
        let wide_measured = multi.compute_overflow_size(Some(500.0), ellipsis);
        assert!(
            (wide_measured.height - one_line_height).abs() < 0.5,
            "wide measured height {} != one line {}",
            wide_measured.height,
            one_line_height
        );
        multi.finalize_for_width(500.0);
        let effective = multi.get_effective_text_layout().expect("effective layout");
        assert_eq!(effective.visual_line_count(), 1);
        assert_eq!(effective.text(), "first line...");
        assert!(
            (effective.size().height - one_line_height).abs() < 0.5,
            "effective height {} != one line {}",
            effective.size().height,
            one_line_height
        );
        assert_eq!(multi.last_overflow_state, Some(true));

        // Narrow container cuts line 0 further and stays one line.
        let mut narrow = make("a much longer first line\nsecond line");
        narrow.finalize_for_width(70.0);
        let narrow_eff = narrow.get_effective_text_layout().expect("narrow layout");
        assert_eq!(narrow_eff.visual_line_count(), 1);
        assert!(narrow_eff.text().ends_with("..."), "{}", narrow_eff.text());
        assert!(!narrow_eff.text().contains('\n'), "{}", narrow_eff.text());
        assert!(narrow_eff.size().width <= 75.0, "{:?}", narrow_eff.size());

        // Trailing newline alone drops the blank line without adding "...".
        let mut trailing = make("first line\n");
        trailing.finalize_for_width(500.0);
        let trailing_eff = trailing
            .get_effective_text_layout()
            .expect("trailing layout");
        assert_eq!(trailing_eff.visual_line_count(), 1);
        assert_eq!(trailing_eff.text(), "first line");
        assert_eq!(trailing.last_overflow_state, Some(false));

        // Leading newline and non-LF line breaks stay one line too.
        let mut leading = make("\nsecond line");
        leading.finalize_for_width(500.0);
        let leading_eff = leading.get_effective_text_layout().expect("leading layout");
        assert_eq!(leading_eff.visual_line_count(), 1);
        assert_eq!(leading_eff.text(), "...");

        let mut unicode = make("first\u{2028}second\rthird");
        unicode.finalize_for_width(500.0);
        let unicode_eff = unicode.get_effective_text_layout().expect("unicode layout");
        assert_eq!(unicode_eff.visual_line_count(), 1);
        assert_eq!(unicode_eff.text(), "first...");

        // Plain NoWrap(Clip) still preserves explicit line breaks.
        let mut clipped = TextLayoutState::new(None);
        clipped.set_text(
            "first\nsecond",
            AttrsList::new(Attrs::new().font_size(14.0)),
            None,
        );
        clipped.set_text_overflow(TextOverflow::NoWrap(NoWrapOverflow::Clip));
        clipped.finalize_for_width(500.0);
        assert_eq!(
            clipped
                .get_effective_text_layout()
                .expect("clipped layout")
                .visual_line_count(),
            2
        );
    }
}
