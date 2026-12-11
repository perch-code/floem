use floem::event::Event;
use floem::headless::{HeadlessHarness, TestRoot};
use floem::kurbo::Point;
use floem::reactive::{SignalGet, SignalUpdate, SignalWith};
use floem::ui_events::keyboard::{Code, Key, KeyState, KeyboardEvent, Modifiers, NamedKey};
use floem::ui_events::pointer::{
    PointerButton, PointerButtonEvent, PointerEvent, PointerId, PointerInfo, PointerState,
    PointerType,
};
use floem::views::editor::Editor;
use floem::views::editor::core::cursor::{Cursor, CursorAffinity, CursorMode};
use floem::views::editor::core::mode::Mode;
use floem::views::editor::core::selection::Selection;
use floem::views::{Decorators, text_editor};

const TEXT: &str = "the quick brown fox\njumps over\nthe lazy dog\n";

/// An editor over `TEXT`, laid out so points map to offsets.
fn editor() -> (HeadlessHarness, Editor) {
    let root = TestRoot::new();
    let view = text_editor(TEXT).style(|s| s.size(400.0, 200.0));
    let editor = view.editor().clone();
    let mut harness = HeadlessHarness::new_with_size(root, view, 400.0, 200.0);
    harness.rebuild();
    harness.paint();
    (harness, editor)
}

/// The pointer over the middle of the character at `offset`, pressed
/// `count` times.
fn pointer_at(ed: &Editor, offset: usize, count: u8) -> PointerState {
    let line = ed.line_of_offset(offset);
    let left = ed.line_point_of_offset(offset, CursorAffinity::Forward).x;
    let right = ed
        .line_point_of_offset(offset + 1, CursorAffinity::Backward)
        .x;
    let line_height = f64::from(ed.line_height(line));
    let point = Point::new(
        (left + right) / 2.0,
        line as f64 * line_height + line_height / 2.0,
    );
    let mut state = PointerState::default();
    state.position.x = point.x;
    state.position.y = point.y;
    state.count = count;
    state
}

/// The one selected range, anchor end first.
fn selection(ed: &Editor) -> (usize, usize) {
    ed.cursor.with(|c| (c.start_offset(), c.offset()))
}

/// A double click on macOS reaches the editor as a press, then a move with
/// the button down, often without the pointer leaving the character. The
/// move used to drag the selection's end back under the pointer, cutting
/// the word off there.
#[test]
fn a_double_click_selects_the_whole_word_through_the_move_that_follows_it() {
    let (_harness, ed) = editor();
    let quick = pointer_at(&ed, 6, 2);
    ed.pointer_down_primary(&quick);
    assert_eq!(selection(&ed), (4, 9), "the press selects the word");

    ed.pointer_move(&quick);
    assert_eq!(
        selection(&ed),
        (4, 9),
        "and a move within it keeps the word"
    );

    ed.pointer_up(&quick);
    assert_eq!(selection(&ed), (4, 9));
}

#[test]
fn dragging_after_a_double_click_grows_the_selection_by_words() {
    let (_harness, ed) = editor();
    ed.pointer_down_primary(&pointer_at(&ed, 6, 2));

    ed.pointer_move(&pointer_at(&ed, 11, 0));
    assert_eq!(
        selection(&ed),
        (4, 15),
        "to the right, to the end of the word under the pointer"
    );

    ed.pointer_move(&pointer_at(&ed, 1, 0));
    assert_eq!(
        selection(&ed),
        (9, 0),
        "to the left, to the start of the word there, anchored at the pressed word's end"
    );

    ed.pointer_move(&pointer_at(&ed, 5, 0));
    assert_eq!(
        selection(&ed),
        (4, 9),
        "back on the pressed word, just that"
    );

    ed.pointer_move(&pointer_at(&ed, 21, 0));
    assert_eq!(selection(&ed), (4, 25), "and across a line, the same");
}

#[test]
fn dragging_after_a_triple_click_grows_the_selection_by_lines() {
    let (_harness, ed) = editor();
    ed.pointer_down_primary(&pointer_at(&ed, 22, 3));
    assert_eq!(selection(&ed), (20, 31), "the press selects the line");

    ed.pointer_move(&pointer_at(&ed, 25, 0));
    assert_eq!(selection(&ed), (20, 31), "a move along it changes nothing");

    ed.pointer_move(&pointer_at(&ed, 33, 0));
    assert_eq!(
        selection(&ed),
        (20, 44),
        "down, the next line comes in whole"
    );

    ed.pointer_move(&pointer_at(&ed, 6, 0));
    assert_eq!(selection(&ed), (31, 0), "up, the line above does");
}

#[test]
fn dragging_after_a_click_still_selects_by_characters() {
    let (_harness, ed) = editor();
    ed.pointer_down_primary(&pointer_at(&ed, 6, 1));
    assert_eq!(selection(&ed), (6, 6));

    ed.pointer_move(&pointer_at(&ed, 11, 0));
    assert_eq!(selection(&ed), (6, 11));
}

/// An editor with the keyboard, as a press on it leaves it.
fn focused_editor() -> (HeadlessHarness, Editor) {
    let (mut harness, ed) = editor();
    let view = ed
        .editor_view_id
        .get_untracked()
        .expect("the editor's view");
    view.request_focus();
    harness.rebuild();
    assert!(harness.is_focused(view), "the editor takes the keyboard");
    (harness, ed)
}

fn key(key: Key, code: Code, modifiers: Modifiers) -> Event {
    Event::Key(KeyboardEvent {
        state: KeyState::Down,
        key,
        code,
        location: Default::default(),
        modifiers,
        repeat: false,
        is_composing: false,
    })
}

/// A trackpad's tap-drag and three-finger drag hold the button for a
/// moment after the fingers lift, so Backspace can come before the
/// release. The pointer's next move used to select again, from the caret
/// Backspace left to wherever the pointer went.
#[test]
fn a_key_that_edits_ends_the_drag() {
    let (mut harness, ed) = focused_editor();
    ed.pointer_down_primary(&pointer_at(&ed, 20, 1));
    ed.pointer_move(&pointer_at(&ed, 25, 0));
    assert_eq!(selection(&ed), (20, 25), "the drag selects");

    harness.dispatch_event(key(
        Key::Named(NamedKey::Backspace),
        Code::Backspace,
        Modifiers::empty(),
    ));
    assert_eq!(
        ed.doc().text().to_string(),
        "the quick brown fox\n over\nthe lazy dog\n"
    );
    assert_eq!(selection(&ed), (20, 20), "Backspace takes the selection");

    ed.pointer_move(&pointer_at(&ed, 6, 0));
    assert_eq!(selection(&ed), (20, 20), "and the pointer selects no more");

    ed.pointer_up(&pointer_at(&ed, 6, 0));
    assert_eq!(selection(&ed), (20, 20));
}

#[test]
fn a_typed_character_ends_the_drag() {
    let (mut harness, ed) = focused_editor();
    ed.pointer_down_primary(&pointer_at(&ed, 20, 1));
    ed.pointer_move(&pointer_at(&ed, 25, 0));

    harness.dispatch_event(key(
        Key::Character("x".into()),
        Code::KeyX,
        Modifiers::empty(),
    ));
    assert_eq!(
        ed.doc().text().to_string(),
        "the quick brown fox\nx over\nthe lazy dog\n"
    );
    assert_eq!(selection(&ed), (21, 21));

    ed.pointer_move(&pointer_at(&ed, 6, 0));
    assert_eq!(selection(&ed), (21, 21), "the pointer selects no more");
}

#[test]
fn a_key_that_moves_the_caret_ends_the_drag() {
    let (mut harness, ed) = focused_editor();
    ed.pointer_down_primary(&pointer_at(&ed, 20, 1));
    ed.pointer_move(&pointer_at(&ed, 25, 0));

    harness.dispatch_event(key(
        Key::Named(NamedKey::ArrowRight),
        Code::ArrowRight,
        Modifiers::empty(),
    ));
    let caret = selection(&ed);
    assert_eq!(caret.0, caret.1, "the arrow leaves a caret");

    ed.pointer_move(&pointer_at(&ed, 6, 0));
    assert_eq!(selection(&ed), caret, "the pointer selects no more");
}

/// A modifier on its own is no command: Shift goes down in the middle of
/// many drags, and the drag goes on.
#[test]
fn a_modifier_alone_leaves_the_drag_going() {
    let (mut harness, ed) = focused_editor();
    ed.pointer_down_primary(&pointer_at(&ed, 20, 1));
    ed.pointer_move(&pointer_at(&ed, 25, 0));

    harness.dispatch_event(key(
        Key::Named(NamedKey::Shift),
        Code::ShiftLeft,
        Modifiers::SHIFT,
    ));
    ed.pointer_move(&pointer_at(&ed, 27, 0));
    assert_eq!(selection(&ed), (20, 27));
}

#[test]
fn the_press_after_a_key_ended_a_drag_drags_again() {
    let (mut harness, ed) = focused_editor();
    ed.pointer_down_primary(&pointer_at(&ed, 20, 1));
    ed.pointer_move(&pointer_at(&ed, 25, 0));
    harness.dispatch_event(key(
        Key::Named(NamedKey::Backspace),
        Code::Backspace,
        Modifiers::empty(),
    ));
    ed.pointer_up(&pointer_at(&ed, 6, 0));

    ed.pointer_down_primary(&pointer_at(&ed, 4, 1));
    ed.pointer_move(&pointer_at(&ed, 9, 0));
    assert_eq!(selection(&ed), (4, 9));
}

fn primary_button(x: f64, y: f64, down: bool) -> Event {
    let mut state = PointerState::default();
    state.position.x = x;
    state.position.y = y;
    state.count = 1;
    let event = PointerButtonEvent {
        state,
        button: Some(PointerButton::Primary),
        pointer: PointerInfo {
            pointer_id: Some(PointerId::PRIMARY),
            persistent_device_id: None,
            pointer_type: PointerType::Mouse,
        },
    };
    Event::Pointer(if down {
        PointerEvent::Down(event)
    } else {
        PointerEvent::Up(event)
    })
}

/// A 12-line editor whose viewport fits `visible_lines` lines, with the caret
/// at the end when `at_end` is true so it opens scrolled to the bottom.
fn scrolled_editor(visible_lines: f64, at_end: bool) -> (HeadlessHarness, Editor, f64) {
    let root = TestRoot::new();
    let text = (0..12)
        .map(|i| format!("line {i} some text here"))
        .collect::<Vec<_>>()
        .join("\n");
    let view = text_editor(text).editor_style(|s| s.hide_gutter(true));
    let ed = view.editor().clone();
    let lh = f64::from(ed.line_height(0));
    let visible_height = visible_lines * lh;
    let view = view.style(move |s| s.size(400.0, visible_height));
    if at_end {
        let end = ed.doc().text().len();
        ed.cursor.set(Cursor::new(
            CursorMode::Insert(Selection::caret(end, CursorAffinity::Backward)),
            None,
            None,
        ));
    }
    let mut harness = HeadlessHarness::new_with_size(root, view, 400.0, visible_height);
    for _ in 0..3 {
        harness.rebuild();
        harness.paint();
    }
    (harness, ed, lh)
}

fn head_line(ed: &Editor) -> usize {
    ed.line_of_offset(ed.cursor.with_untracked(|c| c.offset()))
}

/// Dragging upward to the top visible line of a scrolled editor must not
/// scroll the line down out from under the pointer. Previously,
/// `ensure_visible` added `cursor_surrounding_lines` and vertical inflation
/// even during a drag, so the next move (or the move macOS sends on release)
/// landed on the line above.
#[test]
fn dragging_up_to_the_top_visible_line_does_not_scroll_or_jump_above() {
    let (mut harness, ed, lh) = scrolled_editor(5.0, true);
    let initial_y0 = ed.viewport.with_untracked(|v| v.y0);
    assert_eq!(initial_y0, 7.0 * lh, "opens scrolled to the bottom 5 lines");

    // Drag from the bottom visible row (line 11) up to the top visible row (line 7).
    harness.dispatch_event(primary_button(120.0, 4.5 * lh, true));
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 11);

    harness.pointer_move(80.0, 0.5 * lh);
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 7);
    assert_eq!(
        ed.viewport.with_untracked(|v| v.y0),
        initial_y0,
        "dragging onto a visible line must not scroll the viewport"
    );

    // Even at the top pixel of the top visible row, and followed by a
    // same-point move as macOS emits on mouse-up, the selection stays on line 7.
    harness.pointer_move(60.0, 0.5);
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 7);
    assert_eq!(ed.viewport.with_untracked(|v| v.y0), initial_y0);

    harness.pointer_move(60.0, 0.5);
    harness.dispatch_event(primary_button(60.0, 0.5, false));
    harness.rebuild();
    harness.paint();
    assert_eq!(
        head_line(&ed),
        7,
        "release must not jump selection to the line above"
    );
}

/// On a fractional scroll offset where the top line is partially clipped,
/// dragging up to the first full line must not scroll, and dragging onto the
/// partially visible line reveals only that line so the pointer stays on it.
#[test]
fn dragging_up_with_fractional_scroll_offset_stays_on_target_line() {
    let (mut harness, ed, lh) = scrolled_editor(5.5, true);
    let initial_y0 = ed.viewport.with_untracked(|v| v.y0);
    assert_eq!(
        initial_y0,
        6.5 * lh,
        "line 6 is half-visible at top, line 7 is first full line"
    );

    harness.dispatch_event(primary_button(120.0, 5.0 * lh, true));
    harness.rebuild();
    harness.paint();

    // Drag up onto line 7 (first full line, screen_y = 1.0 * lh -> local_y = 7.5 * lh).
    harness.pointer_move(80.0, 1.0 * lh);
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 7);
    assert_eq!(ed.viewport.with_untracked(|v| v.y0), initial_y0);

    // Same-point move on release stays on line 7.
    harness.pointer_move(80.0, 1.0 * lh);
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 7);

    // Drag onto the partially visible line 6 at screen_y = 0.0 -> reveals line 6
    // cleanly at y0 = 6 * lh without jumping to line 5 on the next move.
    harness.pointer_move(80.0, 0.0);
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 6);
    assert_eq!(ed.viewport.with_untracked(|v| v.y0), 6.0 * lh);

    harness.pointer_move(80.0, 0.0);
    harness.dispatch_event(primary_button(80.0, 0.0, false));
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 6);
}

#[test]
fn dragging_down_to_the_bottom_visible_line_does_not_scroll_or_jump_below() {
    let (mut harness, ed, lh) = scrolled_editor(5.0, false);
    assert_eq!(ed.viewport.with_untracked(|v| v.y0), 0.0);

    harness.dispatch_event(primary_button(40.0, 0.5 * lh, true));
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 0);

    harness.pointer_move(80.0, 4.5 * lh);
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 4);
    assert_eq!(ed.viewport.with_untracked(|v| v.y0), 0.0);

    harness.pointer_move(80.0, 4.5 * lh);
    harness.dispatch_event(primary_button(80.0, 4.5 * lh, false));
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 4);
}

#[test]
fn dragging_above_the_top_edge_scrolls_to_that_line_without_overshooting() {
    let (mut harness, ed, lh) = scrolled_editor(5.0, true);
    assert_eq!(ed.viewport.with_untracked(|v| v.y0), 7.0 * lh);

    harness.dispatch_event(primary_button(120.0, 4.5 * lh, true));
    harness.rebuild();
    harness.paint();

    // Drag past the top edge into line 6: scrolls just enough to reveal line 6.
    harness.pointer_move(80.0, -5.0);
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 6);
    assert_eq!(ed.viewport.with_untracked(|v| v.y0), 6.0 * lh);

    // Bringing the pointer back inside onto line 6 stops scrolling.
    harness.pointer_move(80.0, 0.5 * lh);
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 6);
    assert_eq!(ed.viewport.with_untracked(|v| v.y0), 6.0 * lh);
}

#[test]
fn exact_line_boundary_hits_the_line_starting_there() {
    let (_harness, ed) = editor();
    let lh = f64::from(ed.line_height(0));

    let ((line, _), _, _) = ed.line_col_of_point(Mode::Insert, Point::new(10.0, lh));
    assert_eq!(line, 1, "y == line_height belongs to line 1, not line 0");

    let (phantom_line, _) = ed.line_col_of_point_with_phantom(Point::new(10.0, lh));
    assert_eq!(phantom_line, 1);

    let ((last_line, _), _, _) = ed.line_col_of_point(Mode::Insert, Point::new(10.0, 100.0 * lh));
    assert_eq!(last_line, ed.last_line());
}

#[test]
fn keyboard_navigation_still_keeps_surrounding_lines_visible() {
    let (mut harness, ed, lh) = scrolled_editor(5.0, true);
    let view = ed.editor_view_id.get_untracked().expect("editor view");
    view.request_focus();
    harness.rebuild();

    // Move up from line 11 to line 7 (top visible line) with the keyboard.
    for _ in 0..4 {
        harness.dispatch_event(key(
            Key::Named(NamedKey::ArrowUp),
            Code::ArrowUp,
            Modifiers::empty(),
        ));
    }
    harness.rebuild();
    harness.paint();
    assert_eq!(head_line(&ed), 7);
    assert!(
        ed.viewport.with_untracked(|v| v.y0) <= 6.0 * lh,
        "keyboard navigation still keeps the surrounding line above visible"
    );
}
