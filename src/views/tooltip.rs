#![deny(missing_docs)]
use peniko::kurbo::Point;
use std::cell::RefCell;
use std::rc::Rc;
use ui_events::pointer::PointerEvent;

use crate::{
    action::{TimerToken, add_overlay, exec_after, remove_overlay},
    context::{EventCx, UpdateCx},
    event::{Event, EventPropagation, Phase},
    platform::Duration,
    prop, prop_extractor, style_class,
    view::{IntoView, View, ViewId},
    views::Decorators,
};

style_class!(
    /// A class for the tooltip views.
    pub TooltipClass
);
style_class!(
    /// A class for the tooltip container view.
    pub TooltipContainerClass
);

prop!(pub Delay: Duration {} = Duration::from_millis(600));

prop_extractor! {
    TooltipStyle {
        delay: Delay,
    }
}

/// A view that displays a tooltip for its child.
pub struct Tooltip {
    id: ViewId,
    /// Holds the hover point and time token needed to
    /// evaluate if - or when and where - display tooltip.
    hover_point: Option<(Point, TimerToken)>,
    /// Tooltip overlay view id (lazily allocated only when a tooltip actually displays).
    overlay: Option<Rc<RefCell<Option<ViewId>>>>,
    /// Provided by user function that dislays tooltip content.
    tip: Rc<dyn Fn() -> Box<dyn View>>,
    /// A tooltip specific styles (currently its just a delay).
    style: TooltipStyle,
}

/// A view that displays a tooltip for its child.
pub fn tooltip<V: IntoView + 'static, T: IntoView + 'static>(
    child: V,
    tip: impl Fn() -> T + 'static,
) -> Tooltip {
    let id = ViewId::new();
    let child = child.into_view();
    id.set_children([child]);
    Tooltip {
        id,
        tip: Rc::new(move || tip().into_any()),
        hover_point: None,
        overlay: None,
        style: Default::default(),
    }
    .class(TooltipContainerClass)
}

impl View for Tooltip {
    fn id(&self) -> ViewId {
        self.id
    }

    fn update(&mut self, _cx: &mut UpdateCx, state: Box<dyn std::any::Any>) {
        if let Ok(token) = state.downcast::<TimerToken>()
            && self.hover_point.map(|(_, t)| t) == Some(*token)
        {
            let point =
                self.id.get_visual_origin() + self.hover_point.unwrap().0.to_vec2() + (0., 10.);
            let overlay_id = add_overlay(
                (self.tip)()
                    .class(TooltipClass)
                    .style(move |s| s.inset_left(point.x).inset_top(point.y)),
            );
            overlay_id.set_style_parent(self.id);
            let overlay = self.overlay.get_or_insert_with(|| {
                let overlay = Rc::new(RefCell::new(None));
                let cleanup_overlay = overlay.clone();
                self.id
                    .state()
                    .borrow_mut()
                    .add_cleanup_listener(Rc::new(move || {
                        if let Some(overlay_id) = cleanup_overlay.borrow_mut().take() {
                            remove_overlay(overlay_id);
                        }
                    }));
                overlay
            });
            *overlay.borrow_mut() = Some(overlay_id);
        }
    }

    fn style_pass(&mut self, cx: &mut crate::context::StyleCx<'_>) {
        self.style.read(cx);
        if let Some(overlay) = &self.overlay
            && overlay.borrow().is_some()
            && self.id.is_hidden()
        {
            if let Some((_, token)) = self.hover_point.take() {
                token.cancel();
            }
            if let Some(id) = overlay.borrow_mut().take() {
                remove_overlay(id);
            }
        }
    }

    fn event_capture(&mut self, cx: &mut EventCx) -> EventPropagation {
        self.handle_event(cx)
    }

    fn event(&mut self, cx: &mut EventCx) -> EventPropagation {
        if cx.phase != Phase::Target {
            return EventPropagation::Continue;
        }
        self.handle_event(cx)
    }
}

impl Tooltip {
    fn has_overlay(&self) -> bool {
        self.overlay.as_ref().is_some_and(|o| o.borrow().is_some())
    }

    fn handle_event(&mut self, cx: &mut EventCx) -> EventPropagation {
        match &cx.event {
            Event::Pointer(PointerEvent::Move(pu)) if !self.has_overlay() => {
                if let Some((_, prev_token)) = self.hover_point.take() {
                    prev_token.cancel();
                }
                let id = self.id();
                let token = exec_after(self.style.delay(), move |token| {
                    id.update_state(token);
                });
                self.hover_point = Some((pu.current.logical_point(), token));
            }
            Event::Pointer(_) | Event::Key(_) => {
                if let Some((_, prev_token)) = self.hover_point.take() {
                    prev_token.cancel();
                }
                if let Some(overlay) = &self.overlay
                    && let Some(id) = overlay.borrow_mut().take()
                {
                    remove_overlay(id);
                }
            }
            _ => {}
        }
        EventPropagation::Continue
    }
}

/// Adds a [tooltip] function to a type that implements [`IntoView`].
pub trait TooltipExt {
    /// Adds a tooltip to the view.
    ///
    /// ### Examples
    /// ```rust
    /// # use floem::views::TooltipExt;
    /// # use floem::views::{text, Decorators};
    /// # use floem::prelude::{RwSignal, SignalGet};
    /// // Simple usage:
    /// let simple = text("A text with tooltip")
    ///     .tooltip(|| "This is a tooltip.");
    /// // More complex usage:
    /// let mut click_counter = RwSignal::new(0);
    /// let complex = text("A text with a tooltip that changes on click")
    ///     .on_click_stop(move|_| click_counter += 1)
    ///     .tooltip(move || format!("Clicked {} times on the label", click_counter.get()));
    /// ```
    /// ### Reactivity
    /// This function is not reactive, but it is computing its result on every tooltip trigger.
    /// It is possible then to have different tooltip output, but the output it will **not** change
    /// once while displaying a hover.
    fn tooltip<V: IntoView + 'static>(self, tip: impl Fn() -> V + 'static) -> Tooltip;
}

impl<T: IntoView + 'static> TooltipExt for T {
    fn tooltip<V: IntoView + 'static>(self, tip: impl Fn() -> V + 'static) -> Tooltip {
        tooltip(self, tip)
    }
}
