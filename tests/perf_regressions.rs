use std::cell::Cell;
use std::rc::Rc;

use floem::context::PaintCx;
use floem::event::listener;
use floem::headless::{HeadlessHarness, TestRoot};
use floem::peniko::Color;
use floem::peniko::kurbo::Affine;
use floem::reactive::{RwSignal, SignalGet, SignalUpdate};
use floem::style::{OverflowX, OverflowY, Style, Transition};
use floem::taffy::Overflow;
use floem::text::{
    Attrs, AttrsList, FamilyOwned, FontStyle, FontWeight, OverflowWrap, TextLayout, TextWrapMode,
};
use floem::unit::UnitExt;
use floem::views::{
    Container, Decorators, Empty, Label, LabelClass, LabelCustomStyle, ScrollExt, Stack, TextInput,
    dyn_stack,
};
use floem::{IntoView, View, ViewId};

floem::style_class!(pub TestBadgeClass);

struct PaintProbe {
    id: ViewId,
    paints: Rc<Cell<usize>>,
}

impl View for PaintProbe {
    fn id(&self) -> ViewId {
        self.id
    }

    fn paint(&mut self, _cx: &mut PaintCx) {
        self.paints.set(self.paints.get() + 1);
    }
}

fn clipped_probe_paints(
    window_w: f64,
    window_h: f64,
    os_scale: f64,
    zoom: f64,
    left: f64,
    top: f64,
) -> usize {
    let root = TestRoot::new();
    let paints = Rc::new(Cell::new(0));
    let probe = PaintProbe {
        id: ViewId::new(),
        paints: paints.clone(),
    }
    .style(|s| s.size(50.0, 50.0));
    let clipped = Container::new(probe).style(move |s| {
        s.absolute()
            .inset_left(left)
            .inset_top(top)
            .size(100.0, 100.0)
            .set(OverflowX, Overflow::Hidden)
            .set(OverflowY, Overflow::Hidden)
    });
    let view = Container::new(clipped)
        .style(|s| s.size_full())
        .window_scale(move || zoom)
        .into_any();
    let mut harness = HeadlessHarness::new_with_size(root, view, window_w, window_h);
    if (os_scale - 1.0).abs() > f64::EPSILON {
        harness.set_scale(os_scale);
    }
    harness.rebuild();
    paints.set(0);
    harness.paint();
    paints.get()
}

#[test]
fn paint_culling_respects_zoom_and_os_scale() {
    // 1000x800 @ 100% zoom -> 1000x800 logical viewport.
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 1.0, 1.0, 800.0, 100.0),
        1
    );
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 1.0, 1.0, 1050.0, 100.0),
        0
    );

    // 1000x800 @ 75% zoom -> 1333.33x1066.67 logical viewport.
    // Panes at x=1100 and y=900 are visible and MUST paint; pane at x=1400 is offscreen.
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 1.0, 0.75, 800.0, 100.0),
        1
    );
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 1.0, 0.75, 1100.0, 100.0),
        1
    );
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 1.0, 0.75, 100.0, 900.0),
        1
    );
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 1.0, 0.75, 1400.0, 100.0),
        0
    );

    // 1000x800 @ 90% zoom -> 1111.11x888.89 logical viewport.
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 1.0, 0.9, 1005.0, 100.0),
        1
    );
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 1.0, 0.9, 1200.0, 100.0),
        0
    );

    // 1000x800 @ 150% zoom -> 666.67x533.33 logical viewport.
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 1.0, 1.5, 600.0, 100.0),
        1
    );
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 1.0, 1.5, 700.0, 100.0),
        0
    );

    // 2x HiDPI combined with 100% and 75% zoom.
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 2.0, 1.0, 950.0, 100.0),
        1
    );
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 2.0, 1.0, 1050.0, 100.0),
        0
    );
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 2.0, 0.75, 1150.0, 920.0),
        1
    );
    assert_eq!(
        clipped_probe_paints(1000.0, 800.0, 2.0, 0.75, 1400.0, 100.0),
        0
    );
}

#[test]
fn headless_vger_renders_zoomed_out_and_hidpi_edges() {
    for (os_scale, zoom) in [(1.0_f64, 0.75_f64), (2.0, 0.75), (2.0, 1.0)] {
        let root = TestRoot::new();
        let target_x = if zoom < 1.0 { 440.0 } else { 320.0 };
        let badge =
            Empty::new().style(|s| s.size(40.0, 40.0).background(Color::from_rgb8(220, 40, 60)));
        let clipped = Container::new(badge).style(move |s| {
            s.absolute()
                .inset_left(target_x)
                .inset_top(40.0)
                .size(40.0, 40.0)
                .set(OverflowX, Overflow::Hidden)
                .set(OverflowY, Overflow::Hidden)
        });
        let view = Container::new(clipped)
            .style(|s| s.size_full().background(Color::from_rgb8(20, 20, 24)))
            .window_scale(move || zoom);
        let mut harness = HeadlessHarness::new_with_size(root, view, 400.0, 300.0);
        if (os_scale - 1.0).abs() > f64::EPSILON {
            harness.set_scale(os_scale);
        }
        if harness.enable_headless_vger().is_err() {
            // Skip gracefully on machines without a Vulkan/GPU adapter.
            return;
        }
        harness.rebuild();
        let Some((w, h, rgba)) = harness.render_to_rgba() else {
            return;
        };
        assert_eq!(w, (400.0 * os_scale) as u32);
        assert_eq!(h, (300.0 * os_scale) as u32);

        // Sample the center of the badge in physical pixel coordinates.
        let eff = os_scale * zoom;
        let px = ((target_x + 20.0) * eff) as u32;
        let py = ((40.0 + 20.0) * eff) as u32;
        let idx = ((py * w + px) * 4) as usize;
        assert!(
            rgba[idx] > 180 && rgba[idx + 1] < 80,
            "expected red badge pixel at ({px},{py}) for os_scale={os_scale}, zoom={zoom}, got {:?}",
            &rgba[idx..idx + 4]
        );
    }
}

#[test]
fn class_context_propagates_through_non_matching_intermediate_views() {
    let root = TestRoot::new();
    let active = RwSignal::new(false);
    let target = Empty::new()
        .class(TestBadgeClass)
        .style(|s| s.size(20.0, 20.0));
    let target_id = target.id();

    // Intermediate containers do NOT have TestBadgeClass.
    let mid = Container::new(Container::new(target));
    let outer = Container::new(mid).style(move |s| {
        let color = if active.get() {
            Color::from_rgb8(10, 200, 30)
        } else {
            Color::from_rgb8(200, 10, 30)
        };
        s.size_full()
            .class(TestBadgeClass, move |s| s.background(color))
    });

    let mut harness = HeadlessHarness::new_with_size(root, outer, 200.0, 200.0);
    harness.rebuild();

    assert_eq!(
        harness
            .get_computed_style(target_id)
            .get(floem::style::Background),
        Some(Color::from_rgb8(200, 10, 30).into())
    );

    active.set(true);
    harness.rebuild();
    assert_eq!(
        harness
            .get_computed_style(target_id)
            .get(floem::style::Background),
        Some(Color::from_rgb8(10, 200, 30).into())
    );
}

#[test]
fn inherited_property_change_updates_extracted_child_props() {
    let root = TestRoot::new();
    let big = RwSignal::new(false);
    // Child sizes itself in `em` units so its layout depends on Phase 7's
    // extracted `layout_props.font_size_cx()` inherited from its parent.
    let child = Empty::new().style(|s| s.width(2.0.em()).height(20.0));
    let child_id = child.id();
    let parent = Container::new(child).style(move |s| {
        let s = s.size_full().font_size(if big.get() { 24.0 } else { 12.0 });
        if big.get() {
            s.color(Color::from_rgb8(10, 200, 30))
        } else {
            s.color(Color::from_rgb8(200, 10, 30))
        }
    });

    let mut harness = HeadlessHarness::new_with_size(root, parent, 200.0, 200.0);
    harness.rebuild();
    assert!(
        (harness.get_layout_rect(child_id).width() - 24.0).abs() < 0.5,
        "expected 2em @ 12px = 24, got {}",
        harness.get_layout_rect(child_id).width()
    );
    assert_eq!(
        harness
            .get_computed_style(child_id)
            .get(floem::style::TextColor),
        Some(Color::from_rgb8(200, 10, 30))
    );

    big.set(true);
    harness.rebuild();
    assert!(
        (harness.get_layout_rect(child_id).width() - 48.0).abs() < 0.5,
        "expected 2em @ 24px = 48 after inherited font_size change, got {}",
        harness.get_layout_rect(child_id).width()
    );
    assert_eq!(
        harness
            .get_computed_style(child_id)
            .get(floem::style::TextColor),
        Some(Color::from_rgb8(10, 200, 30))
    );
}

#[test]
fn structural_selector_on_view_class_restyles_when_siblings_change() {
    let root = TestRoot::new();
    let items = RwSignal::new(vec!["a", "b"]);
    let ids: Rc<std::cell::RefCell<Vec<(&'static str, ViewId)>>> = Default::default();
    let ids_clone = ids.clone();

    let list = dyn_stack(
        move || items.get(),
        |item| *item,
        move |item| {
            let lbl = Label::new(item);
            ids_clone.borrow_mut().push((item, lbl.id()));
            lbl
        },
    )
    .style(|s| {
        s.flex_col().class(LabelClass, |s| {
            s.color(Color::from_rgb8(50, 50, 50))
                .first_child(|s| s.color(Color::from_rgb8(255, 0, 0)))
        })
    });

    let mut harness = HeadlessHarness::new_with_size(root, list, 200.0, 200.0);
    harness.rebuild();

    let id_of = |name: &str| {
        ids.borrow()
            .iter()
            .rev()
            .find(|(n, _)| *n == name)
            .unwrap()
            .1
    };

    assert_eq!(
        harness
            .get_computed_style(id_of("a"))
            .get(floem::style::TextColor),
        Some(Color::from_rgb8(255, 0, 0))
    );
    assert_eq!(
        harness
            .get_computed_style(id_of("b"))
            .get(floem::style::TextColor),
        Some(Color::from_rgb8(50, 50, 50))
    );

    // Prepend "z" so "a" is no longer :first-child.
    items.set(vec!["z", "a", "b"]);
    harness.rebuild();

    assert_eq!(
        harness
            .get_computed_style(id_of("z"))
            .get(floem::style::TextColor),
        Some(Color::from_rgb8(255, 0, 0))
    );
    assert_eq!(
        harness
            .get_computed_style(id_of("a"))
            .get(floem::style::TextColor),
        Some(Color::from_rgb8(50, 50, 50))
    );
    assert_eq!(
        harness
            .get_computed_style(id_of("b"))
            .get(floem::style::TextColor),
        Some(Color::from_rgb8(50, 50, 50))
    );
}

#[test]
fn custom_style_transition_schedules_animation() {
    use floem::style::CustomStyle;

    let root = TestRoot::new();
    let on = RwSignal::new(false);
    let lbl = Label::new("hi").style(move |s| {
        let base = LabelCustomStyle::new().transition(
            floem::style::Background,
            Transition::linear(std::time::Duration::from_millis(200)),
        );
        s.apply(Style::from(base))
            .background(if on.get() { Color::WHITE } else { Color::BLACK })
    });
    let mut harness = HeadlessHarness::new_with_size(root, lbl, 100.0, 40.0);
    harness.rebuild();
    assert!(!harness.has_scheduled_updates());

    on.set(true);
    harness.rebuild();
    assert!(
        harness.has_scheduled_updates(),
        "changing a transitioned property set via CustomStyle::transition must schedule transition updates"
    );
}

#[test]
fn box_sync_invalidates_on_translate_and_scroll_for_hit_testing() {
    let root = TestRoot::new();
    let offset_y = RwSignal::new(0.0);
    let clicks = Rc::new(Cell::new(0usize));
    let clicks_c = clicks.clone();

    let button = Empty::new()
        .style(|s| s.size(60.0, 30.0))
        .on_event_stop(listener::Click, move |_, _| {
            clicks_c.set(clicks_c.get() + 1)
        });
    let btn_id = button.id();

    let shifted = Container::new(button).style(move |s| s.translate_y(offset_y.get()).z_index(2));
    let scroller = Stack::vertical((shifted, Empty::new().style(|s| s.size(60.0, 600.0))))
        .scroll()
        .style(|s| s.size(200.0, 200.0));

    let mut harness = HeadlessHarness::new_with_size(root, scroller, 200.0, 200.0);
    harness.rebuild();

    // Click at (20, 15) hits the button.
    harness.click(20.0, 15.0);
    assert_eq!(clicks.get(), 1);

    // Move via CSS translate_y to y=80.
    offset_y.set(80.0);
    harness.rebuild();
    let rect = btn_id.get_visual_rect_no_clip();
    assert!(
        (rect.y0 - 80.0).abs() < 1.0,
        "expected y0≈80, got {}",
        rect.y0
    );

    harness.click(20.0, 15.0);
    assert_eq!(clicks.get(), 1, "old location should no longer hit");
    harness.click(20.0, 95.0);
    assert_eq!(clicks.get(), 2, "translated location should hit");

    // Also verify ViewId::set_transform invalidates box_sync.
    btn_id.set_transform(Affine::translate((0.0, 30.0)));
    harness.rebuild();
    let rect2 = btn_id.get_visual_rect_no_clip();
    assert!(
        (rect2.y0 - 110.0).abs() < 1.0,
        "expected y0≈110, got {}",
        rect2.y0
    );
    harness.click(20.0, 125.0);
    assert_eq!(clicks.get(), 3);

    // Also verify scrolling moves the button back up and hit-testing follows.
    harness.scroll_down(100.0, 100.0, 60.0);
    harness.rebuild();
    let rect3 = btn_id.get_visual_rect_no_clip();
    assert!(
        rect3.y0 < 80.0,
        "scrolling down should move button upward, got y0={}",
        rect3.y0
    );
    harness.click(20.0, rect3.y0 + 15.0);
    assert_eq!(clicks.get(), 4, "scrolled location should hit");
}

#[test]
fn remove_view_cleans_up_deep_subtree_and_preserves_siblings() {
    let root = TestRoot::new();
    let show = RwSignal::new(true);
    let sibling_clicks = Rc::new(Cell::new(0usize));
    let sibling_clicks_c = sibling_clicks.clone();
    let doomed_clicks = Rc::new(Cell::new(0usize));
    let doomed_clicks_c = doomed_clicks.clone();
    let doomed_ids: Rc<std::cell::RefCell<Vec<ViewId>>> = Default::default();
    let doomed_ids_c = doomed_ids.clone();

    let dynamic = floem::views::dyn_container(
        move || show.get(),
        move |visible| {
            if visible {
                let rows: Vec<_> = (0..12)
                    .map(|i| {
                        let dc = doomed_clicks_c.clone();
                        let v = Container::new(Label::new(format!("row {i}")))
                            .style(|s| s.size(100.0, 10.0))
                            .on_event_stop(listener::Click, move |_, _| dc.set(dc.get() + 1));
                        doomed_ids_c.borrow_mut().push(v.id());
                        v
                    })
                    .collect();
                Stack::from_iter(rows).style(|s| s.flex_col()).into_any()
            } else {
                Empty::new().into_any()
            }
        },
    );

    let sibling = Empty::new()
        .style(|s| s.size(100.0, 40.0))
        .on_event_stop(listener::Click, move |_, _| {
            sibling_clicks_c.set(sibling_clicks_c.get() + 1)
        });
    let sibling_id = sibling.id();

    let view = Stack::vertical((sibling, dynamic)).style(|s| s.size(200.0, 300.0));
    let mut harness = HeadlessHarness::new_with_size(root, view, 200.0, 300.0);
    harness.rebuild();

    assert_eq!(doomed_ids.borrow().len(), 12);
    harness.click(10.0, 10.0);
    assert_eq!(sibling_clicks.get(), 1);

    // Tear down the whole dynamic subtree.
    show.set(false);
    harness.rebuild();

    for id in doomed_ids.borrow().iter() {
        assert!(
            !id.is_valid(),
            "removed descendant {id:?} should be invalid"
        );
    }
    assert!(sibling_id.is_valid());
    harness.click(10.0, 10.0);
    assert_eq!(sibling_clicks.get(), 2);
}

#[test]
fn shaped_text_cache_distinguishes_attrs_and_supports_clear() {
    TextLayout::clear_shaped_text_cache();

    let make = |attrs: Attrs<'_>, wrap: TextWrapMode, overflow: OverflowWrap| {
        let mut tl = TextLayout::new();
        tl.set_text_wrap_mode(wrap);
        tl.set_overflow_wrap(overflow);
        tl.set_text("hello world", AttrsList::new(attrs), None);
        tl
    };

    let a1 = make(
        Attrs::new().font_size(12.0),
        TextWrapMode::Wrap,
        OverflowWrap::Normal,
    );
    let a2 = make(
        Attrs::new().font_size(24.0),
        TextWrapMode::Wrap,
        OverflowWrap::Normal,
    );
    assert!(
        a2.size().width > a1.size().width * 1.5,
        "different font sizes must not collide in shaped text cache"
    );

    let bold = make(
        Attrs::new().font_size(14.0).weight(FontWeight::BOLD),
        TextWrapMode::Wrap,
        OverflowWrap::Normal,
    );
    let italic = make(
        Attrs::new().font_size(14.0).font_style(FontStyle::Italic),
        TextWrapMode::Wrap,
        OverflowWrap::Normal,
    );
    let mono_family = [FamilyOwned::Monospace];
    let mono = make(
        Attrs::new().font_size(14.0).family(&mono_family),
        TextWrapMode::Wrap,
        OverflowWrap::Normal,
    );
    assert!(bold.size().width > 0.0 && italic.size().width > 0.0 && mono.size().width > 0.0);

    // Clear and re-shape produces identical dimensions.
    let w_before = a1.size().width;
    TextLayout::clear_shaped_text_cache();
    let a1_after = make(
        Attrs::new().font_size(12.0),
        TextWrapMode::Wrap,
        OverflowWrap::Normal,
    );
    assert_eq!(w_before, a1_after.size().width);

    // Ensure TextInput still lays out cleanly alongside Label changes.
    let root = TestRoot::new();
    let val = RwSignal::new("abc".to_string());
    let mut harness = HeadlessHarness::new_with_size(root, TextInput::new(val), 200.0, 40.0);
    harness.rebuild();
    harness.paint();
}
