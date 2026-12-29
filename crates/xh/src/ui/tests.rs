use super::drafts::{
    DraftCommand, WebDraft, load_web_draft, parse_draft_command, parse_web_drafts,
    web_drafts_message,
};
use super::editor::{Editor, LARGE_PASTE_CHARS, LARGE_PASTE_LINES, sanitize_input};
use super::text::{draft_rows, layout_draft, truncate_line, wrap_plain};
use super::*;
use crate::protocol::{MAX_IMAGES, Turn, image_label};
use crate::theme::Palette;
use crossterm::event::{KeyEvent, KeyModifiers, MouseEvent};

impl State {
    fn handle_event(&mut self, event: Event) -> Option<Action> {
        self.input(event, &snapshot(vec![]))
    }
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn ctrl(c: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

fn turn(id: &str, prompt: &str, output: &str, status: Status) -> Turn {
    Turn {
        guidance: vec![],
        boundary: None,
        context_tokens: None,
        choice: None,
        max_requests: None,
        stats: None,
        id: id.to_string(),
        agent: None,
        prompt: prompt.to_string(),
        output: output.to_string(),
        status,
        steering: false,
        tools: Vec::new(),
        error: None,
    }
}

fn snapshot(turns: Vec<Turn>) -> Snapshot {
    Snapshot {
        choice: None,
        id: "sess-1".to_string(),
        title: "demo".to_string(),
        seq: 7,
        turns,
    }
}

impl Frame {
    pub(super) fn text(&self) -> String {
        self.lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn assert_frame_safe(frame: &Frame, width: usize, height: usize) {
    assert_eq!(frame.lines.len(), height);
    if let Some((col, row)) = frame.dot {
        let line = &frame.lines[usize::from(row)];
        assert_eq!(
            line.text.chars().nth(usize::from(col)),
            ACTIVITY_DOT.chars().next()
        );
    }
    for line in &frame.lines {
        assert!(line.width() <= width, "line {line:?} exceeds width {width}");
        assert!(!line.text.chars().any(|c| c.is_control()), "line {line:?}");
    }
    if let Some((col, row)) = frame.cursor {
        assert!((col as usize) < width);
        assert!((row as usize) < height);
    }
}

#[test]
fn editor_editing_and_unicode_cursor() {
    let mut editor = Editor::default();
    assert!(editor.insert_char('a'));
    assert!(editor.insert_char('你'));
    assert!(editor.insert_char('b'));
    assert_eq!(editor.text, "a你b");
    assert_eq!(editor.cursor, "a你b".len());
    assert!(editor.move_left());
    assert_eq!(editor.cursor, "a你".len());
    assert!(editor.insert_char('X'));
    assert_eq!(editor.text, "a你Xb");
    assert_eq!(editor.cursor, "a你X".len());
    assert!(editor.backspace());
    assert_eq!(editor.text, "a你b");
    assert_eq!(editor.cursor, "a你".len());
    assert!(editor.move_home());
    assert!(!editor.move_left());
    assert!(editor.delete());
    assert_eq!(editor.text, "你b");
    assert!(editor.move_end());
    assert!(!editor.move_right());
    assert!(!editor.delete());
    assert!(editor.move_left());
    assert!(editor.backspace());
    assert_eq!(editor.text, "b");
    assert_eq!(editor.cursor, 0);
    assert!(!editor.backspace());
}

#[test]
fn editor_vertical_movement_keeps_column_across_hard_lines() {
    let mut editor = Editor::default();
    editor.restore("abcdef\nxy\nabcdef".into());
    assert_eq!(editor.cursor, 16);
    assert!(editor.move_up(80));
    assert_eq!(editor.cursor, 9);
    assert_eq!(editor.preferred_visual_col, Some(6));
    assert!(editor.move_up(80));
    assert_eq!(editor.cursor, 6);
    assert_eq!(editor.preferred_visual_col, None);
    assert!(!editor.move_up(80));
    assert_eq!(editor.cursor, 6);

    assert!(editor.move_down(80));
    assert_eq!(editor.cursor, 9);
    assert_eq!(editor.preferred_visual_col, Some(6));
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor, 16);
    assert_eq!(editor.preferred_visual_col, None);
    assert!(!editor.move_down(80));
}

#[test]
fn editor_vertical_movement_handles_unicode_and_snapping() {
    let mut editor = Editor::default();
    editor.restore("你a\nbcd".into());
    editor.cursor = "你".len();
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor, "你a\nbc".len());
    assert!(editor.move_up(80));
    assert_eq!(editor.cursor, "你".len());

    editor.restore("ab\n你好\nabcd".into());
    editor.cursor = 1;
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor, "ab\n".len());
    assert_eq!(editor.preferred_visual_col, Some(1));
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor, "ab\n你好\na".len());
    assert_eq!(editor.preferred_visual_col, None);
    assert!(editor.move_up(80));
    assert_eq!(editor.cursor, "ab\n".len());
    assert!(editor.move_up(80));
    assert_eq!(editor.cursor, 1);

    editor.restore("你好\nabcd".into());
    editor.cursor = "你".len();
    assert!(editor.move_down(80));
    assert_eq!(editor.cursor, "你好\nab".len());
}

#[test]
fn editor_vertical_movement_follows_soft_wrap() {
    let mut editor = Editor::default();
    editor.restore("abcdefghij".into());
    assert!(editor.move_up(4));
    assert_eq!(editor.cursor, 6);
    assert!(editor.move_up(4));
    assert_eq!(editor.cursor, 2);
    assert!(editor.move_down(4));
    assert_eq!(editor.cursor, 6);
    assert!(editor.move_down(4));
    assert_eq!(editor.cursor, 10);
    assert!(!editor.move_down(4));

    editor.restore("one two three".into());
    editor.cursor = 12;
    assert!(editor.move_up(5));
    assert_eq!(editor.cursor, 7);
    assert_eq!(editor.preferred_visual_col, Some(4));
    assert!(editor.move_up(5));
    assert_eq!(editor.cursor, 3);
    assert_eq!(editor.preferred_visual_col, Some(4));
    assert!(editor.move_down(5));
    assert_eq!(editor.cursor, 7);
    assert_eq!(editor.preferred_visual_col, Some(4));
    assert!(editor.move_down(5));
    assert_eq!(editor.cursor, 12);
    assert_eq!(editor.preferred_visual_col, None);
    assert!(editor.move_down(5));
    assert_eq!(editor.cursor, 13);
    assert!(!editor.move_down(5));
    assert!(editor.move_up(5));
    assert_eq!(editor.cursor, 12);
}

#[test]
fn vertical_keys_return_to_full_width_end_and_skip_attachments() {
    let mut editor = Editor::default();
    editor.restore("abcd".into());
    assert!(editor.move_up(4));
    assert_eq!(editor.cursor, 0);
    assert!(editor.move_down(4));
    assert_eq!(editor.cursor, 4);
    let mut state = State::new(0, ThinkingDisplay::default());
    state
        .add_image(
            ImageData::from_bytes(&crate::raster::test_png()).unwrap(),
            None,
        )
        .unwrap();
    state.editor.insert_text("\nabc");
    state.handle_event(key(KeyCode::Up));
    assert_eq!(state.editor.cursor, 0);
    state.handle_event(key(KeyCode::Down));
    assert_eq!(state.editor.cursor, state.editor.text.len());
}

#[test]
fn editor_vertical_movement_preserves_single_line_behavior() {
    let mut editor = Editor::default();
    editor.restore("abc".into());
    assert!(!editor.move_up(80));
    assert!(!editor.move_down(80));
    assert_eq!(editor.cursor, 3);
    editor.cursor = 1;
    assert!(!editor.move_up(80));
    assert!(!editor.move_down(80));
    assert_eq!(editor.cursor, 1);
}

#[test]
fn draft_rows_reuse_layout_and_track_trailing_exact_wrap() {
    for text in [
        "",
        "abc",
        "a\nb",
        "a\n\n",
        "one two three",
        "中文测试。",
        "abcdefghij",
    ] {
        for width in 2..=8 {
            let (rows, _, _) = draft_rows(text, 0, width);
            let actual: Vec<&str> = rows.iter().map(|row| &text[row.clone()]).collect();
            assert_eq!(
                actual,
                layout_draft(text, 0, width).lines,
                "{text:?} {width}"
            );
        }
    }

    let (rows, line, col) = draft_rows("abcd", 4, 4);
    assert_eq!(rows.len(), 2);
    assert_eq!((line, col), (1, 0));
    assert_eq!(rows[1], 4..4);

    let (rows, line, col) = draft_rows("abcdef", 4, 4);
    assert_eq!(rows.len(), 2);
    assert_eq!((line, col), (1, 0));
}

#[test]
fn paste_sanitizes_controls_and_normalizes_newlines() {
    let mut editor = Editor::default();
    assert!(editor.insert_text("hi\r\nthere\x1b[31m!\x07\tend"));
    assert_eq!(editor.text, "hi\nthere[31m!    end");
    assert!(!editor.text.chars().any(|c| c.is_control() && c != '\n'));
    assert_eq!(editor.cursor, editor.text.len());
    assert!(!editor.insert_text("\x1b\x07"));
    assert_eq!(editor.text, "hi\nthere[31m!    end");
}

#[test]
fn paste_at_cursor_and_restore_round_trip() {
    let mut editor = Editor::default();
    editor.insert_text("hello");
    editor.move_home();
    assert!(editor.insert_text("你"));
    assert_eq!(editor.text, "你hello");
    assert_eq!(editor.cursor, "你".len());
    assert!(editor.insert_char('!'));
    assert_eq!(editor.text, "你!hello");

    let mut state = State::default();
    state.editor.restore("hi 你".to_string());
    assert_eq!(state.editor.text, "hi 你");
    assert_eq!(state.editor.cursor, "hi 你".len());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Submit("hi 你".to_string()))
    );
    assert!(state.editor.text.is_empty());
}

#[test]
fn submit_empty_keeps_draft_and_commands_dispatch() {
    let mut state = State::default();
    assert_eq!(state.handle_event(key(KeyCode::Enter)), None);
    state.editor.restore("   ".to_string());
    assert_eq!(state.handle_event(key(KeyCode::Enter)), None);
    assert_eq!(state.editor.text, "   ");

    for ch in "hello".chars() {
        assert_eq!(
            state.handle_event(key(KeyCode::Char(ch))),
            Some(Action::Redraw)
        );
    }
    state.editor.clear();
    state.editor.restore("hello".to_string());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Submit("hello".to_string()))
    );
    assert!(state.editor.text.is_empty());

    state.editor.restore(" /cancel ".to_string());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Cancel)
    );
    assert!(state.editor.text.is_empty());

    state.editor.restore("/detach".to_string());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Detach)
    );
    assert!(state.editor.text.is_empty());
}

#[test]
fn escape_cancels_active_work_without_arming_the_idle_tree_shortcut() {
    let mut state = State::default();
    let active = snapshot(vec![turn("id", "run", "", Status::Running)]);
    let idle = snapshot(vec![turn("id", "run", "", Status::Cancelled)]);
    let esc = || key(KeyCode::Esc);
    assert_eq!(state.input(esc(), &idle), None);
    assert_eq!(state.input(esc(), &active), Some(Action::Cancel));
    assert!(state.last_escape.is_none());
    assert_eq!(state.input(esc(), &idle), None);
    assert_eq!(state.input(esc(), &idle), Some(Action::Tree));
    state.editor.restore("draft".into());
    state
        .add_image(
            ImageData::from_bytes(&crate::raster::test_png()).unwrap(),
            None,
        )
        .unwrap();
    let text = state.editor.text.clone();
    state.menu.hint = NO_THINKING.into();
    assert_eq!(state.input(esc(), &active), Some(Action::Cancel));
    assert_eq!(state.editor.text, text);
    assert_eq!(state.images.len(), 1);
    assert_eq!(state.input(esc(), &idle), None);
    for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
        let event = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Esc,
            KeyModifiers::NONE,
            kind,
        ));
        assert_eq!(state.input(event, &active), None);
    }
    state.focus = Some("idle-child".into());
    assert_eq!(state.input(esc(), &active), None);
    state.compaction.phase = crate::protocol::CompactionPhase::Summarizing;
    assert_eq!(state.input(esc(), &idle), Some(Action::Cancel));
}

#[test]
fn ctrl_c_clears_drafts_before_confirming_exit_on_empty_input() {
    let mut state = State::default();
    state.editor.restore("/draft\nsecond line".into());
    state
        .add_image(
            ImageData::from_bytes(&crate::raster::test_png()).unwrap(),
            None,
        )
        .unwrap();
    state.editor.limit_hit = true;
    let active = snapshot(vec![turn("id", "task", "partial", Status::Running)]);
    let press = ctrl('c');
    let hint = "Press Ctrl+C again to exit";
    assert_eq!(state.input(press.clone(), &active), Some(Action::Redraw));
    assert!(state.editor.text.is_empty() && state.images.is_empty());
    assert!(state.editor.thumbnails.is_empty() && !state.editor.limit_hit);
    assert!(!state.frame(&active, 1, "", 80, 24).text().contains(hint));
    assert_eq!(state.input(press.clone(), &active), Some(Action::Redraw));
    assert!(state.frame(&active, 1, "", 80, 24).text().contains(hint));
    for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
        let key = KeyEvent::new_with_kind(KeyCode::Char('c'), KeyModifiers::CONTROL, kind);
        assert_eq!(state.input(Event::Key(key), &active), None);
    }
    assert_eq!(state.input(press, &active), Some(Action::Detach));
}

#[test]
fn ctrl_d_detaches_and_navigation_preserves_the_draft() {
    let mut state = State::default();
    state.editor.restore("draft".to_string());
    assert_eq!(state.handle_event(ctrl('d')), Some(Action::Detach));
    assert_eq!(state.editor.text, "draft");

    let release = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    ));
    assert_eq!(state.handle_event(release), None);
    assert_eq!(state.editor.text, "draft");

    state.editor.restore("abc".to_string());
    assert_eq!(state.handle_event(ctrl('a')), Some(Action::Redraw));
    assert_eq!(state.editor.cursor, 0);
    assert_eq!(state.handle_event(ctrl('e')), Some(Action::Redraw));
    assert_eq!(state.editor.cursor, 3);
    assert_eq!(
        state.handle_event(Event::Resize(30, 10)),
        Some(Action::Redraw)
    );
}

#[test]
fn shortcuts_require_exact_modifiers_and_keep_legacy_controls() {
    let both = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
    let chord = |code| Event::Key(KeyEvent::new(code, both));
    let alias = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    let mut state = State::default();
    state.editor.restore("draft".into());
    for event in [
        chord(KeyCode::Char('o')),
        chord(KeyCode::Char('O')),
        alias('O'),
        Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL | KeyModifiers::SUPER,
        )),
        Event::Key(KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL | KeyModifiers::META,
        )),
        chord(KeyCode::Char('u')),
        alias('U'),
        chord(KeyCode::Char('d')),
        alias('D'),
        chord(KeyCode::Enter),
        alias('\r'),
        chord(KeyCode::Char('j')),
    ] {
        assert_eq!(state.handle_event(event), None);
        assert_eq!(state.editor.text, "draft");
    }
    assert!(!state.switcher.is_open());
    assert!(shifted_ctrl(KeyEvent::new(KeyCode::Char('c'), both), 'c'));
    assert!(shifted_ctrl(
        KeyEvent::new(KeyCode::Char('C'), KeyModifiers::CONTROL),
        'c'
    ));
    assert!(!shifted_ctrl(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        'c'
    ));
    assert!(!shifted_ctrl(
        KeyEvent::new(KeyCode::Char('C'), both | KeyModifiers::ALT),
        'c'
    ));
    assert!(state.handle_event(ctrl('o')).is_some());
    assert_eq!(state.handle_event(ctrl('d')), Some(Action::Detach));
    assert_eq!(state.handle_event(ctrl('u')), Some(Action::Redraw));
    assert!(state.editor.text.is_empty());
    state.editor.restore("draft".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Submit("draft".into()))
    );
    state.editor.restore("a".into());
    assert_eq!(
        state.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::SHIFT
        ))),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "a\n");
    assert_eq!(state.handle_event(ctrl('j')), Some(Action::Redraw));
    assert_eq!(state.editor.text, "a\n\n");
}

#[test]
fn input_limit_counts_bytes_and_clears_after_backspace() {
    assert_eq!(MAX_PROMPT_BYTES, 256 * 1024);
    let mut editor = Editor::default();
    let long = "a".repeat(MAX_PROMPT_BYTES + 5);
    assert!(editor.insert_text(&long));
    assert_eq!(editor.text.len(), MAX_PROMPT_BYTES);
    assert!(editor.limit_hit);
    assert!(!editor.insert_char('b'));
    assert!(!editor.insert_text("b"));
    assert!(editor.backspace());
    assert!(!editor.limit_hit);
    assert!(editor.insert_char('b'));
    assert!(!editor.limit_hit);
    assert_eq!(editor.text.len(), MAX_PROMPT_BYTES);

    // Clipping still allows submitting the clipped draft and resets limit_hit.
    let mut clipped = State::default();
    assert!(clipped.editor.insert_text(&long));
    assert!(clipped.editor.limit_hit);
    let notice = clipped.frame(&snapshot(vec![]), 1, "", 100, 12).text();
    assert!(
        notice.contains("Input clipped at 256 KiB · Enter to send or Ctrl+U to clear"),
        "{notice}"
    );
    assert_eq!(
        clipped.handle_event(key(KeyCode::Enter)),
        Some(Action::Submit("a".repeat(MAX_PROMPT_BYTES)))
    );
    assert!(!clipped.editor.limit_hit);
    assert!(clipped.editor.text.is_empty());

    if MAX_PROMPT_BYTES >= 3 {
        let mut cjk = Editor::default();
        let long_cjk = "你".repeat(MAX_PROMPT_BYTES / 3 + 2);
        assert!(cjk.insert_text(&long_cjk));
        assert!(cjk.limit_hit);
        assert_eq!(cjk.text.len(), (MAX_PROMPT_BYTES / 3) * 3);
        assert_eq!(cjk.text.chars().count(), MAX_PROMPT_BYTES / 3);
        assert_eq!(cjk.cursor, cjk.text.len());
    }
}

#[test]
fn paste_event_and_scroll_events() {
    let mut state = State::default();
    assert_eq!(
        state.handle_event(Event::Paste("hi\x1b[31m".to_string())),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "hi[31m");
    assert_eq!(state.handle_event(Event::Paste(String::new())), None);
    assert_eq!(
        state.handle_event(Event::Resize(20, 5)),
        Some(Action::Redraw)
    );

    let snap = snapshot(vec![turn(
        "t1",
        "question",
        &"line\n".repeat(40),
        Status::Completed,
    )]);
    state.frame(&snap, 2, "", 40, 10);
    assert!(state.max_scroll > 0);

    let scroll_up = || {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })
    };
    let scroll_down = || {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })
    };
    assert_eq!(state.handle_event(scroll_up()), Some(Action::Redraw));
    assert_eq!(state.scroll_back, SCROLL_STEP.min(state.max_scroll));
    assert_eq!(state.handle_event(scroll_down()), Some(Action::Redraw));
    assert_eq!(state.scroll_back, 0);
    assert_eq!(state.handle_event(scroll_down()), None);

    for _ in 0..100 {
        state.handle_event(key(KeyCode::PageUp));
    }
    assert_eq!(state.scroll_back, state.max_scroll);
    assert_eq!(state.handle_event(key(KeyCode::PageUp)), None);

    let mut small = snapshot(vec![turn("t1", "q", "short", Status::Completed)]);
    small.seq = snap.seq + 1;
    // A 10-row terminal can still scroll past the version and separator.
    state.frame(&small, 2, "", 40, 10);
    assert_eq!(state.scroll_back, 2);
    state.frame(&small, 2, "", 40, 12);
    assert_eq!(state.scroll_back, 0);
}

#[test]
fn up_down_moves_to_edge_then_browses_prompts_without_scrolling() {
    let snap = snapshot(vec![turn(
        "t1",
        "question",
        &"line\n".repeat(40),
        Status::Completed,
    )]);
    let mut state = State::default();
    state.editor.restore("abc\ndef".into());
    state.frame(&snap, 2, "", 40, 10);
    assert!(state.max_scroll > 0);

    assert_eq!(state.handle_event(key(KeyCode::Up)), Some(Action::Redraw));
    assert_eq!(state.editor.cursor, 3);
    assert_eq!(state.scroll_back, 0);
    assert_eq!(state.handle_event(key(KeyCode::Up)), Some(Action::Redraw));
    assert_eq!(state.editor.cursor, 0);
    state.input(key(KeyCode::Up), &snap);
    assert_eq!(state.editor.text, "question");
    assert_eq!(state.editor.cursor, 0);
    assert_eq!(state.input(key(KeyCode::Up), &snap), None);
    state.input(key(KeyCode::Down), &snap);
    assert!(state.switcher.is_open());
    assert_eq!(state.editor.text, "abc\ndef");
    assert_eq!(state.scroll_back, 0);
    state.input(key(KeyCode::Esc), &snap);
    state.editor.move_end();
    state.input(key(KeyCode::Down), &snap);
    assert_eq!(state.editor.cursor, 4);
    assert!(!state.switcher.is_open());
    state.input(key(KeyCode::Down), &snap);
    assert!(state.switcher.is_open());
}

#[test]
fn escape_restores_draft_and_edits_become_the_new_draft() {
    let snap = snapshot(vec![turn("1", "old", "", Status::Completed)]);
    let mut state = State::default();
    state.editor.insert_text("draft");
    for code in [KeyCode::Up, KeyCode::Up, KeyCode::Esc] {
        state.input(key(code), &snap);
    }
    assert_eq!(state.editor.text, "draft");
    for code in [
        KeyCode::Up,
        KeyCode::Char('x'),
        KeyCode::Up,
        KeyCode::Up,
        KeyCode::Down,
    ] {
        state.input(key(code), &snap);
    }
    assert_eq!(state.editor.text, "xold");
    assert!(state.switcher.is_open());
}

#[test]
fn prompt_history_tracks_ids_and_restores_attachments() {
    let mut snap = snapshot(vec![
        turn("1", "first", "", Status::Completed),
        turn("2", "second", "", Status::Completed),
    ]);
    let mut state = State::default();
    state
        .add_image(
            ImageData::from_bytes(&crate::raster::test_png()).unwrap(),
            None,
        )
        .unwrap();
    state.input(key(KeyCode::Up), &snap);
    assert_eq!(state.editor.cursor, 0);
    state.input(key(KeyCode::Up), &snap);
    assert_eq!(state.editor.text, "second");
    assert!(state.images.is_empty());
    snap.turns.push(turn("3", "third", "", Status::Running));
    for (code, text) in [
        (KeyCode::Up, "first"),
        (KeyCode::Down, "second"),
        (KeyCode::Down, "third"),
    ] {
        state.input(key(code), &snap);
        assert_eq!(state.editor.text, text);
    }
    state.input(key(KeyCode::Down), &snap);
    assert_eq!(state.images.len(), 1);
    assert_eq!(state.editor.text, image_label(0));
    assert!(state.switcher.is_open());
}

#[test]
fn new_command_never_becomes_a_model_prompt() {
    for focus in [None, Some("checker".to_owned())] {
        let mut state = State {
            focus,
            ..State::default()
        };
        state.editor.restore("/n".into());
        assert_eq!(state.handle_event(key(KeyCode::Tab)), Some(Action::Redraw));
        assert_eq!(state.editor.text, "/new");
        assert_eq!(state.handle_event(key(KeyCode::Enter)), Some(Action::New));
        assert!(state.editor.text.is_empty());
        state.editor.restore("/new extra".into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw)
        );
        assert_eq!(state.editor.text, "/new extra");
    }
}

#[test]
fn model_command_lists_sorted_cross_provider_models_and_switches_in_place() {
    use crate::protocol::{Choice, Model};
    let snap = snapshot(vec![]);
    let mut state = State {
        provider: Some("magpie".into()),
        model: Some("group/deepseek-flash".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    state.menu.set_models(vec![
        Model {
            provider: "magpie".into(),
            id: "group/gpt-6.3-astra".into(),
            efforts: vec!["high".into()],
            context_window: None,
        },
        Model {
            provider: "google".into(),
            id: "gemini-4-neon".into(),
            efforts: vec!["medium".into(), "high".into()],
            context_window: None,
        },
        Model {
            provider: "magpie".into(),
            id: "group/deepseek-flash".into(),
            efforts: vec!["low".into(), "high".into()],
            context_window: None,
        },
        Model {
            provider: "google".into(),
            id: "gemini-4-flash".into(),
            efforts: vec!["low".into()],
            context_window: None,
        },
    ]);

    // /provider is removed from slash completions.
    state.editor.restore("/pro".into());
    assert!(state.menu_lines(80, 6).is_empty());

    // /model sorts by provider_id asc, then model_id asc, formatted `[<provider-id>] <model-id>`.
    state.editor.restore("/model ".into());
    let labels: Vec<String> = state
        .menu_lines(100, 6)
        .into_iter()
        .map(|l| l.text)
        .collect();
    let g_flash = labels
        .iter()
        .position(|l| l.contains("[google] gemini-4-flash"))
        .unwrap();
    let g_neon = labels
        .iter()
        .position(|l| l.contains("[google] gemini-4-neon"))
        .unwrap();
    let m_flash = labels
        .iter()
        .position(|l| l.contains("[magpie] group/deepseek-flash"))
        .unwrap();
    let m_astra = labels
        .iter()
        .position(|l| l.contains("[magpie] group/gpt-6.3-astra"))
        .unwrap();
    assert!(
        g_flash < g_neon && g_neon < m_flash && m_flash < m_astra,
        "{labels:?}"
    );
    assert!(labels[m_flash].contains("current"));

    // Filtering by provider + model substring and pressing Enter switches provider + model in-place.
    state.editor.restore("/model google neon".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Select(Choice {
            provider: Some("google".into()),
            model: "gemini-4-neon".into(),
            effort: Some("high".into()),
        }))
    );

    // Ctrl+P cycles across providers in the exact sorted order.
    assert_eq!(
        state.next_model(),
        Action::Select(Choice {
            provider: Some("magpie".into()),
            model: "group/gpt-6.3-astra".into(),
            effort: Some("high".into()),
        })
    );

    // Unknown model keeps the draft and sets a hint.
    state.editor.restore("/model missing".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "/model missing");
    assert!(state.menu.hint.contains("Unknown model"));

    // Focus on subagent blocks /model changes.
    state.focus = Some("worker".into());
    state.editor.restore("/model [google] gemini-4-neon".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert!(state.menu.hint.contains("Select main"));
    state.focus = None;

    state.menu.hint.clear();
    state.show_status = true;
    let status = state.frame(&snap, 1, "", 80, 24).text();
    assert!(status.contains("1 connected  ·  magpie"), "{status}");
    for width in [1, 5, 10, 20, 40, 80] {
        for height in [1, 2, 3, 5, 10, 24] {
            let frame = state.frame(&snap, 1, "", width, height);
            assert_frame_safe(&frame, width, height);
        }
    }
}

#[test]
fn an_unbound_session_can_pick_its_only_model() {
    let mut state = State::default();
    state.menu.set_models(vec![crate::protocol::Model {
        provider: "renamed".into(),
        id: "demo".into(),
        efforts: vec![],
        context_window: None,
    }]);
    assert!(
        state
            .frame(&snapshot(vec![]), 1, "", 80, 24)
            .text()
            .contains("/model")
    );
    let select = Action::Select(crate::protocol::Choice {
        provider: Some("renamed".into()),
        model: "demo".into(),
        effort: None,
    });
    assert_eq!(state.next_model(), select);
    state.editor.restore("/model".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert_eq!(state.handle_event(key(KeyCode::Enter)), Some(select));
}

#[test]
fn compact_command_is_local_and_escape_cancels_compaction() {
    let mut state = State::default();
    state.editor.restore("/compact".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Compact)
    );
    assert!(state.editor.text.is_empty());
    state.editor.restore("/compact extra".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "/compact extra");

    // Escape cancels session compaction even in a focused agent view.
    state.focus = Some("checker".into());
    state.compaction = crate::protocol::CompactionState {
        started_at_ms: None,
        phase: crate::protocol::CompactionPhase::Summarizing,
        percent: 35,
        automatic: false,
        message: Some("1/4 parts".into()),
        ..Default::default()
    };
    assert!(state.compaction.is_active());
    assert_eq!(state.handle_event(ctrl('c')), Some(Action::Redraw));
    assert!(state.editor.text.is_empty());
    assert_eq!(state.handle_event(key(KeyCode::Esc)), Some(Action::Cancel));
    let snap = snapshot(vec![turn("a", "question", "answer", Status::Completed)]);
    let frame = state.frame(&snap, 1, "", 100, 24);
    assert_frame_safe(&frame, 100, 24);
    assert!(frame.text().contains("Compacting · Summarizing 35%"));
    assert!(frame.text().contains("Esc to cancel"));

    // A focused agent's own stop action is unchanged once compaction ends.
    state.compaction = crate::protocol::CompactionState::idle();
    state.roster.push(crate::protocol::AgentInfo {
        name: "checker".into(),
        running: true,
        ..Default::default()
    });
    assert_eq!(
        state.handle_event(key(KeyCode::Esc)),
        Some(Action::Agents(crate::protocol::AgentOp::Stop(
            "checker".into()
        )))
    );
}

#[test]
fn status_keeps_tool_mode_and_id_when_the_title_is_long() {
    use crate::protocol::{ToolMode, Workspace};
    let root = tempfile::tempdir().unwrap();
    let mut state = State {
        workspace: Some(
            Workspace::at(root.path().canonicalize().unwrap(), ToolMode::Full).unwrap(),
        ),
        show_status: true,
        ..State::default()
    };
    let mut snap = snapshot(vec![]);
    snap.id = "0123456789abcdef0123456789abcdef".into();
    snap.title = "a long session title ".repeat(5);
    let status = state.frame(&snap, 2, "", 80, 24).text();
    assert!(
        status.contains("2 connected  ·  full") && status.contains(&snap.id),
        "{status}"
    );
    state.focus = Some("reader".into());
    let mut child = snapshot(vec![]);
    child.id = "internal-agent-id".into();
    child.title.clear();
    state.child = Some(child);
    let status = state.frame(&snap, 2, "", 80, 24).text();
    assert!(!status.contains("internal-agent-id"));
    assert!(
        status.contains("2 connected  ·  full") && status.contains(&snap.id),
        "{status}"
    );
    state.roster.push(crate::protocol::AgentInfo {
        name: "reader".into(),
        profile: "inspector".into(),
        ..Default::default()
    });
    let status = state.frame(&snap, 2, "", 80, 24).text();
    assert!(
        status.contains("session full · inspector") && status.contains(&snap.id),
        "{status}"
    );
}

#[test]
fn stats_command_shows_latest_finished_turn_with_statistics() {
    let mut state = State::default();
    assert_eq!(state.slash("/stats".into()), Action::Redraw);
    assert!(state.menu.hint.contains("No completed turn statistics"));
    let stats = crate::metrics::Stats {
        requests: 1,
        tool_calls: 2,
        elapsed_ms: 34,
        ..Default::default()
    };
    let expected = "requests 1 · tools 2 · elapsed 34ms".to_string();
    let mut older = turn("older", "question", "answer", Status::Completed);
    older.stats = Some(Box::new(stats));
    let snap = snapshot(vec![
        older,
        turn("latest", "question", "answer", Status::Completed),
    ]);
    let frame = state.frame(&snap, 1, "", 80, 24);
    assert_frame_safe(&frame, 80, 24);
    state.menu.hint.clear();
    assert_eq!(state.slash("/stats".into()), Action::Redraw);
    assert_eq!(state.menu.hint, expected);
    let frame = state.frame(&snap, 1, "", 80, 24);
    assert_frame_safe(&frame, 80, 24);
    let narrow = state.frame(&snap, 1, "", 40, 24).text();
    assert!(
        narrow.contains("requests 1")
            && narrow.contains("tools 2")
            && narrow.contains("elapsed 34ms"),
        "{narrow}"
    );
    for width in [1, 5, 10, 20, 40, 80] {
        for height in [1, 2, 3, 8, 24] {
            let frame = state.frame(&snap, 1, "", width, height);
            assert_frame_safe(&frame, width, height);
        }
    }

    let mut active = State::default();
    let running_snap = snapshot(vec![turn("run", "question", "", Status::Running)]);
    let frame = active.frame(&running_snap, 1, "", 80, 24);
    assert_frame_safe(&frame, 80, 24);
    assert_eq!(active.slash("/stats".into()), Action::Stats);
    assert_eq!(
        stats_summary(&crate::metrics::Stats {
            requests: 2,
            tool_calls: 3,
            elapsed_ms: 5,
            ..Default::default()
        }),
        "requests 2 · tools 3 · elapsed 5ms"
    );
    let mut usage = crate::metrics::Stats {
        requests: 2,
        cached_tokens: Some(300),
        cache_input_tokens: Some(400),
        cache_reports: 1,
        ..Default::default()
    };
    assert!(stats_summary(&usage).ends_with("cache hit 75.0% (partial)"));
    usage.cache_reports = 2;
    assert!(stats_summary(&usage).ends_with("cache hit 75.0%"));
    usage
        .phases
        .entry(crate::metrics::Phase::Edit)
        .or_default()
        .model_ms = 15;
    usage
        .phases
        .entry(crate::metrics::Phase::Explore)
        .or_default()
        .model_ms = 40;
    assert!(stats_summary(&usage).ends_with("longest explore 40ms"));

    state.menu.hint.clear();
    state.editor.restore("/status".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    let frame = state.frame(&snap, 1, "", 80, 24);
    assert_frame_safe(&frame, 80, 24);
    assert!(frame.text().contains("1 connected"));
    state.editor.restore("/".into());
    let menu = state.frame(&snap, 1, "", 120, 30).text();
    assert!(
        menu.contains("/stats") && menu.contains("latest completed turn"),
        "{menu}"
    );
}

#[test]
fn version_scrolls_away_and_status_is_local_and_temporary() {
    let snap = Snapshot {
        choice: None,
        id: "0123456789abcdef0123456789abcdef".into(),
        title: "Review the parser".into(),
        seq: 0,
        turns: vec![],
    };
    let mut state = State::default();
    let frame = state.frame(&snap, 2, "", 80, 24);
    assert_frame_safe(&frame, 80, 24);
    let text = frame.text();
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    assert_eq!(frame.lines[0].text.trim(), version);
    for hidden in [
        "X Harness",
        "▄",
        "Review the parser",
        "connected",
        "Connecting",
        "01234567",
    ] {
        assert!(!text.contains(hidden), "{hidden} was visible");
    }
    assert_eq!(state.frame(&snap, 3, "", 80, 24).lines, frame.lines);
    state.editor.restore("/status".to_owned());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert!(state.editor.text.is_empty());
    let status = state.frame(&snap, 2, "", 80, 24).text();
    assert!(status.contains("2 connected") && status.contains("Review the parser"));
    assert!(
        state
            .frame(&snap, 1, "", 80, 24)
            .text()
            .contains("1 connected")
    );
    assert_eq!(state.handle_event(key(KeyCode::Esc)), Some(Action::Redraw));
    assert_eq!(state.frame(&snap, 1, "", 80, 24).lines, frame.lines);
    state.editor.restore("/status".into());
    state.handle_event(key(KeyCode::Enter));
    state.handle_event(key(KeyCode::Char('a')));
    let draft = state.frame(&snap, 1, "", 80, 24).text();
    assert!(draft.contains("  a") && !draft.contains("connected"));
    let history = snapshot(
        (0..10)
            .map(|i| turn(&i.to_string(), "question", "answer", Status::Completed))
            .collect(),
    );
    assert!(
        !state
            .frame(&history, 1, "", 80, 12)
            .text()
            .contains(version)
    );
    state.scroll_up(usize::MAX);
    let top = state.frame(&history, 1, "", 80, 12);
    assert_eq!(top.lines[0].text.trim(), version);
    assert!(text.contains("No model configured"));
    assert!(!text.contains("Type a message"));
    assert!(
        frame.lines[frame.cursor.unwrap().1 as usize]
            .text
            .trim()
            .is_empty()
    );
    assert!(!text.contains(&snap.id));
    assert!(!text.contains("seq 0") && !text.contains("queued 0"));
    assert!(
        frame.cursor.unwrap().1 == 21,
        "anchor the composer above its rule and footer"
    );
}

#[test]
fn composer_survives_short_windows_and_long_titles() {
    let mut state = State::default();
    let mut snap = snapshot(vec![turn("a", "prompt", "response", Status::Running)]);
    snap.title = "会话".repeat(40);
    state.editor.restore("多行输入\nsecond line".into());
    for height in 1..=18 {
        for width in [1, 3, 7, 8, 14, 20, 32, 47, 48, 60, 80, 120] {
            for notice in ["", "Unable to send"] {
                let frame = state.frame(&snap, 12, notice, width, height);
                assert_frame_safe(&frame, width, height);
                assert!(frame.cursor.is_some());
                if width >= 32 && height >= 6 {
                    assert!(!frame.text().contains("connected"));
                    assert!(frame.text().contains("second line"));
                    assert!(frame.text().contains(notice));
                }
            }
        }
    }
}

#[test]
fn activity_follows_the_current_turn_even_with_hidden_thinking() {
    use crate::detail::{Detail, Kind};
    use crate::protocol::{Anchor, Guidance, ToolStatus, ToolStep};
    let mut state = State::new(0, ThinkingDisplay::Hidden);
    let mut snap = snapshot(vec![turn("t", "question", "", Status::Running)]);
    let rule = |state: &mut State, snap: &Snapshot| {
        let frame = state.frame(snap, 1, "", 64, 18);
        frame.lines[frame.cursor.unwrap().1 as usize - 1]
            .text
            .clone()
    };
    assert!(rule(&mut state, &snap).starts_with("── • Working ─"));
    state.transcript.update(
        false,
        vec![Detail {
            turn: "t".into(),
            at: Anchor { offset: 0, seq: 1 },
            kind: Kind::Thinking,
            text: "not for display".into(),
            preview: None,
            started_ms: Some(1),
            elapsed_ms: None,
        }],
    );
    assert!(rule(&mut state, &snap).starts_with("── • Thinking ─"));
    assert!(
        !state
            .frame(&snap, 1, "", 64, 18)
            .text()
            .contains("not for display")
    );
    snap.turns[0].tools.push(ToolStep {
        index: 0,
        name: "shell".into(),
        status: ToolStatus::Running,
        at: Anchor { offset: 0, seq: 2 },
        agent: None,
    });
    assert!(rule(&mut state, &snap).starts_with("── • Running ─"));
    snap.turns[0].tools[0].status = ToolStatus::Done;
    assert!(rule(&mut state, &snap).starts_with("── • Running ─"));
    snap.turns[0].output = "answer".into();
    assert!(rule(&mut state, &snap).starts_with("── • Generating ─"));
    snap.turns[0].guidance.push(Guidance {
        id: "g".into(),
        prompt: "continue".into(),
        at: Anchor { offset: 6, seq: 5 },
    });
    assert!(rule(&mut state, &snap).starts_with("── • Working ─"));
    for status in [Status::Completed, Status::Cancelled, Status::Interrupted] {
        snap.turns[0].status = status;
        assert_eq!(rule(&mut state, &snap), "─".repeat(64));
    }
}

#[test]
fn frame_shows_chat_running_queue_notice_and_cursor() {
    let snap = Snapshot {
        choice: None,
        id: "sess-42".to_string(),
        title: "demo".to_string(),
        seq: 9,
        turns: vec![
            turn("t1", "first prompt", "first output", Status::Completed),
            turn("t2", "second prompt", "working...", Status::Running),
            turn("t3", "third prompt", "", Status::Queued),
        ],
    };
    let mut state = State::default();
    state.editor.restore("abc".to_string());
    let frame = state.frame(&snap, 3, "notice here", 80, 26);
    assert_frame_safe(&frame, 80, 26);
    let joined = frame.text();
    assert!(!joined.contains("sess-42"));
    assert!(!joined.contains("connected"));
    assert!(joined.contains("No model configured"));
    assert!(!joined.contains("demo"));
    assert!(!joined.contains("3 turns"));
    assert!(joined.contains("── • Generating · 1 queued ─"));
    assert!(!joined.contains("cancelled 0"));
    assert!(joined.contains("  first prompt"));
    assert!(joined.contains("  first output"));
    assert!(joined.contains("  second prompt"));
    assert!(joined.contains("  working..."));
    assert!(joined.contains("  third prompt"));
    assert!(joined.contains("○ Queued"));
    assert!(!joined.contains("[completed]"));
    assert!(joined.contains("notice here"));
    assert!(joined.contains("  abc"));
    assert!(!joined.contains("Ctrl+T") && !joined.contains("Ctrl+O"));
    assert!(!joined.contains("/ commands") && !joined.contains("●"));
    let (col, row) = frame.cursor.unwrap();
    assert_eq!(col, 5);
    assert_eq!(frame.lines[row as usize].text, "  abc");
}

#[test]
fn frame_distinguishes_pending_steering_from_queued() {
    let mut steering_turn = turn("t2", "steer prompt", "", Status::Queued);
    steering_turn.steering = true;
    let only_steering = Snapshot {
        choice: None,
        id: "sess-1".to_string(),
        title: "demo".to_string(),
        seq: 10,
        turns: vec![
            turn("t1", "first prompt", "working...", Status::Running),
            steering_turn.clone(),
        ],
    };
    let mut state = State::default();
    let frame = state.frame(&only_steering, 1, "", 80, 20);
    assert_frame_safe(&frame, 80, 20);
    let text = frame.text();
    assert!(text.contains("── • Generating · 1 steering ─"));
    assert!(!text.contains("queued"));
    assert!(text.contains("↳ Steering"));
    assert!(!text.contains("○ Queued"));

    let mut both = Snapshot {
        seq: 11,
        turns: vec![
            turn("t1", "first prompt", "working...", Status::Running),
            steering_turn,
            turn("t3", "queued prompt", "", Status::Queued),
        ],
        ..only_steering
    };
    let frame = state.frame(&both, 1, "", 80, 24);
    assert_frame_safe(&frame, 80, 24);
    let text = frame.text();
    assert!(text.contains("── • Generating · 1 steering · 1 queued ─"));
    assert!(text.contains("↳ Steering"));
    assert!(text.contains("○ Queued"));

    both.seq = 12;
    both.turns[0].status = Status::Completed;
    both.turns[1].steering = false;
    let frame = state.frame(&both, 1, "", 80, 24);
    assert_frame_safe(&frame, 80, 24);
    let text = frame.text();
    assert!(text.contains("── 2 queued ─"));
    assert!(!text.contains("steering"));
    assert!(!text.contains("↳ Steering"));
    assert!(text.contains("○ Queued"));
}

#[test]
fn unconfigured_model_is_independent_of_title() {
    let unconfigured = Snapshot {
        choice: None,
        id: "no-model".to_string(),
        title: "历史会话".to_string(),
        seq: 0,
        turns: Vec::new(),
    };
    let mut state = State::default();
    let frame = state.frame(&unconfigured, 0, "", 80, 6);
    let joined = frame.text();
    assert!(joined.contains("No model configured"));
    assert!(!joined.contains("历史会话"));

    let live = Snapshot {
        choice: None,
        id: "abc".to_string(),
        title: "real".to_string(),
        seq: 0,
        turns: Vec::new(),
    };
    let frame = state.frame(&live, 0, "", 80, 6);
    assert!(frame.text().contains("No model configured"));
}

#[test]
fn ansi_control_characters_never_reach_frame_lines() {
    let evil = "\x1b[2J\x1b[31mRED\x07\r\nline2\tend";
    let snap = Snapshot {
        choice: None,
        id: "id\x1b[31m".to_string(),
        title: "title\x1b[2J".to_string(),
        seq: 1,
        turns: vec![turn(
            "t",
            &format!("prompt {evil}"),
            &format!("output {evil}"),
            Status::Completed,
        )],
    };
    let mut state = State::default();
    state.editor.restore("draft\x1b[2J".to_string());
    let frame = state.frame(&snap, 1, &format!("notice {evil}"), 40, 12);
    assert_frame_safe(&frame, 40, 12);
    let joined = frame.text();
    assert!(joined.contains("RED"));
    assert!(!joined.contains('\x1b'));
    assert!(!joined.contains('\x07'));
    assert!(!joined.contains('\r'));
}

#[test]
fn short_chats_end_one_row_above_the_composer_and_keep_the_version_first() {
    let mut state = State::default();
    let snap = snapshot(vec![turn("a", "hi", "hello", Status::Completed)]);
    for height in [12, 25, 42] {
        let frame = state.frame(&snap, 1, "", 80, height);
        let input = frame.cursor.unwrap().1 as usize;
        assert_eq!(
            frame.lines[0].text.trim(),
            concat!("v", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(frame.lines[input - 3].text.trim(), "hello");
        assert_eq!(frame.lines[input - 6].text.trim(), "hi");
        assert!(frame.lines[input - 2].text.is_empty());
        for index in [input - 7, input - 6, input - 5] {
            let mut bytes = Vec::new();
            frame.lines[index].write(
                &mut bytes,
                &Palette::choose(
                    &Default::default(),
                    "xterm-256color",
                    "truecolor",
                    "",
                    false,
                ),
            );
            assert!(
                String::from_utf8(bytes)
                    .unwrap()
                    .contains("[38;2;205;214;244;48;2;49;50;68m")
            );
        }
    }
}

#[test]
fn prompt_and_reply_keep_text_without_decorations_or_color() {
    let snap = snapshot(vec![
        turn("a", "中文\n多行", "partial", Status::Interrupted),
        turn("b", "next", "", Status::Queued),
    ]);
    let mut bytes = Vec::new();
    let mut transcript = transcript::Transcript::default();
    let count = transcript.layout(&snap, 32);
    let lines = transcript.visible(0, count);
    for start in 0..=count {
        for size in 0..=count {
            assert_eq!(
                transcript.visible(start, size),
                lines[start..(start + size).min(count)]
            );
        }
    }
    for row in &lines {
        row.write(&mut bytes, &Palette::default());
        bytes.push(b'\n');
        assert!(row.width() <= 32);
    }
    let text = String::from_utf8(bytes).unwrap();
    assert!(!text.contains('\x1b'));
    assert!(text.contains("中文") && text.contains("多行"));
    assert!(text.contains("partial\n ! Interrupted"));
    assert!(text.contains("next") && text.contains("○ Queued"));
}

#[test]
fn full_response_scrolls_past_the_version_and_back_to_the_first_row() {
    let output = (0..80)
        .map(|i| format!("row-{i:02} {}\n", "word ".repeat(12)))
        .collect::<String>();
    let snap = snapshot(vec![turn("t", "question", &output, Status::Completed)]);
    let mut state = State::default();
    let mut frame = state.frame(&snap, 2, "", 80, 14);
    assert!(frame.text().contains("row-79"));
    assert!(!frame.text().contains(env!("CARGO_PKG_VERSION")));
    let mut pages = String::new();
    loop {
        assert_frame_safe(&frame, 80, 14);
        pages.push_str(&frame.text());
        if state.handle_event(key(KeyCode::PageUp)).is_none() {
            break;
        }
        frame = state.frame(&snap, 2, "", 80, 14);
    }
    assert!(frame.lines[0].text.contains(env!("CARGO_PKG_VERSION")));
    for i in 0..80 {
        assert!(pages.contains(&format!("row-{i:02}")), "missing row {i}");
    }
    assert!(frame.text().contains("  question"));
    state.scroll_down(usize::MAX);
    assert!(state.frame(&snap, 2, "", 80, 14).text().contains("row-79"));
}

#[test]
fn menu_and_fold_widths_preserve_the_local_draft() {
    let snap = snapshot(vec![turn(
        "s",
        "中文",
        "# 结果\n```rust\nlet x = 1;\n```",
        Status::Completed,
    )]);
    let mut state = State {
        model: Some("group/deepseek-flash".into()),
        effort: Some("persistent".into()),
        ..State::default()
    };
    state.menu.skills.push(("sample".into(), "中文指令".into()));
    state.editor.restore("/skill s".into());
    for width in 1..=100 {
        for height in [1, 2, 3, 5, 7, 12, 24] {
            let frame = state.frame(&snap, 1, "", width, height);
            assert_frame_safe(&frame, width, height);
        }
    }
    assert_eq!(state.handle_event(key(KeyCode::Tab)), Some(Action::Redraw));
    assert_eq!(state.editor.text, "/skill sample ");
    state.handle_event(ctrl('t'));
    state.handle_event(ctrl('o'));
    assert_eq!(state.editor.text, "/skill sample ");
    assert!(state.transcript.thinking && state.transcript.expanded);
}

#[test]
fn narrow_unicode_sizes_never_overflow_or_panic() {
    let snap = Snapshot {
        choice: None,
        id: "s".to_string(),
        title: "标题".to_string(),
        seq: 1,
        turns: vec![turn(
            "t",
            "你好世界",
            "输出很长的内容\n第二行",
            Status::Running,
        )],
    };
    for width in 1..=14usize {
        for height in 1..=8usize {
            let mut state = State::default();
            state.editor.restore("草稿abc".to_string());
            let frame = state.frame(&snap, 1, "提示", width, height);
            assert_frame_safe(&frame, width, height);
            assert!(frame.cursor.is_some());
        }
    }
}

#[test]
fn typing_and_presence_changes_reuse_layout_until_a_revision_or_resize() {
    let mut state = State::default();
    let mut snap = snapshot(vec![turn(
        "a",
        "first message",
        "first output",
        Status::Running,
    )]);
    let wide = state.frame(&snap, 1, "", 80, 20);
    let cached = state.transcript.first_buffer();
    state.editor.restore("local draft".to_string());
    let typed = state.frame(&snap, 2, "", 80, 20);
    assert_eq!(cached, state.transcript.first_buffer());
    assert!(typed.text().contains("local draft") && !typed.text().contains("connected"));
    assert!(wide.text().contains("first output"));
    snap.turns[0].output.push_str(" continues");
    snap.seq += 1;
    let delta = state.frame(&snap, 2, "", 80, 20);
    assert!(delta.text().contains("first output continues"));
    let narrow = state.frame(&snap, 2, "", 16, 20);
    assert_frame_safe(&narrow, 16, 20);
    assert!(narrow.text().contains("continues"));
    let restored = state.frame(&snap, 2, "", 80, 20);
    assert_eq!(delta.lines, restored.lines);
    snap.id = "different".to_owned();
    snap.turns.clear();
    assert!(
        !state
            .frame(&snap, 2, "", 80, 20)
            .text()
            .contains("first output")
    );
}

#[test]
fn scrolling_reveals_older_lines_and_clamps() {
    let turns = (0..5)
        .map(|i| {
            turn(
                &format!("t{i}"),
                &format!("prompt {i}"),
                &format!("output {i}"),
                Status::Completed,
            )
        })
        .collect();
    let snap = snapshot(turns);
    let mut state = State::default();
    let bottom = state.frame(&snap, 0, "", 50, 10);
    let bottom_text = bottom.text();
    assert!(bottom_text.contains("prompt 4"));
    assert!(!bottom_text.contains("prompt 0"));
    assert_eq!(state.max_scroll, 26);

    state.scroll_back = state.max_scroll;
    let top = state.frame(&snap, 0, "", 50, 10);
    let top_text = top.text();
    assert!(top_text.contains("prompt 0"));
    assert!(top_text.contains(chat::JUMP_HINT));
    assert!(!top_text.contains('↑'));

    let mut newer = snap.clone();
    newer.seq += 1;
    newer
        .turns
        .push(turn("5", "new task", "new reply", Status::Completed));
    let unchanged = state.frame(&newer, 2, "", 50, 10);
    assert_eq!(top.lines[1..6], unchanged.lines[1..6]);
    let mut other = State::default();
    let bottom = other.frame(&newer, 2, "", 50, 10);
    assert!(bottom.text().contains("new reply"));
}

#[test]
fn jump_hit_tracks_the_visible_label_and_keeps_menu_and_caret() {
    let snap = snapshot(vec![turn(
        "id",
        "q",
        &"long answer\n".repeat(50),
        Status::Completed,
    )]);
    for width in [1, 5, 10, 20, 36, 80] {
        for height in [2, 3, 5, 8, 12, 25] {
            let mut state = State::default();
            state.editor.restore("/st".into());
            state.frame(&snap, 1, "", width, height);
            state.scroll_up(usize::MAX);
            let frame = state.frame(&snap, 1, "", width, height);
            assert_frame_safe(&frame, width, height);
            if let Some((row, span)) = &state.jump_hit {
                assert!(*row < height && !span.is_empty() && span.end <= width);
                assert!(frame.lines[*row].text.contains('↓'));
            }
            if width == 80 && height >= 12 {
                assert!(frame.text().contains(chat::JUMP_HINT));
                let (row, span) = state.jump_hit.clone().unwrap();
                let outside = Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                    column: span.end as u16,
                    row: row as u16,
                    modifiers: KeyModifiers::NONE,
                });
                assert_eq!(state.handle_event(outside), None);
                assert_eq!(
                    state.handle_event(Event::Key(KeyEvent::new(
                        KeyCode::End,
                        KeyModifiers::CONTROL
                    ))),
                    Some(Action::Redraw)
                );
                let bottom = state.frame(&snap, 1, "", width, height);
                assert!(!bottom.text().contains(chat::JUMP_HINT));
                assert!(bottom.text().contains("/status"));
                assert_eq!(state.editor.cursor, 3);
                assert_eq!(state.editor.text, "/st");
            }
        }
    }
}

#[test]
fn composer_wraps_and_keeps_cursor_visible() {
    let snap = snapshot(Vec::new());
    let mut state = State::default();
    state.editor.restore("a".repeat(200));
    let frame = state.frame(&snap, 0, "", 20, 20);
    assert_frame_safe(&frame, 20, 20);
    let (col, row) = frame.cursor.unwrap();
    assert_eq!(col, 10);
    assert!(frame.lines[row as usize].text.ends_with(&"a".repeat(8)));
    assert!(!frame.text().contains('›'));

    state.editor.restore("ab\ncd".to_string());
    let frame = state.frame(&snap, 0, "", 20, 10);
    assert_frame_safe(&frame, 20, 10);
    let (col, row) = frame.cursor.unwrap();
    assert_eq!(col, 4);
    assert_eq!(frame.lines[row as usize].text, "  cd");
}

#[test]
fn word_wrap_and_deletion_keep_user_perceived_characters_intact() {
    let combined = "e\u{301}";
    let joined = "\u{1f469}\u{200d}\u{1f4bb}";
    let mut editor = Editor::default();
    editor.restore(format!("{combined}{joined}x"));
    assert!(editor.move_left());
    assert!(editor.backspace());
    assert_eq!(editor.text, format!("{combined}x"));
    assert!(editor.move_home());
    assert!(editor.delete());
    assert_eq!(editor.text, "x");
    assert_eq!(wrap_plain(joined, 2), [joined]);
    assert_eq!(wrap_plain("你好", 1), ["?", "?"]);
    assert_eq!(truncate_line(joined, 2), joined);
    assert_eq!(wrap_plain("one two three", 9), ["one two", "three"]);
    assert_eq!(wrap_plain("hello world", 5), ["hello", "world"]);
    assert_eq!(wrap_plain("  abcd", 5), ["  abc", "d"]);
    assert_eq!(wrap_plain("a\n\nb", 4), ["a", "", "b"]);
    let draft = layout_draft("one two three", 8, 9);
    assert_eq!((draft.cursor_line, draft.cursor_col), (1, 0));
    assert_eq!(draft.lines.concat(), "one two three");
    let draft = layout_draft(joined, joined.len(), 2);
    assert_eq!((draft.cursor_line, draft.cursor_col), (1, 0));
    let mut limited = Editor::default();
    limited.insert_text(&format!("{}{combined}", "x".repeat(MAX_PROMPT_BYTES - 1)));
    assert_eq!(limited.text.len(), MAX_PROMPT_BYTES - 1);
    assert!(limited.limit_hit);
}

#[test]
fn draft_layout_maps_wrap_boundary_cursor() {
    let layout = layout_draft("abcd", 2, 2);
    assert_eq!(layout.lines, vec!["ab".to_string(), "cd".to_string()]);
    assert_eq!(layout.cursor_line, 1);
    assert_eq!(layout.cursor_col, 0);

    let layout = layout_draft("ab\ncd", 3, 10);
    assert_eq!(layout.lines, vec!["ab".to_string(), "cd".to_string()]);
    assert_eq!(layout.cursor_line, 1);
    assert_eq!(layout.cursor_col, 0);
}

#[test]
fn agents_menu_shows_main_snapshot_model_and_keeps_the_local_draft() {
    let now = agents::now_ms();
    let reviewer = crate::protocol::AgentInfo {
        name: "reviewer".into(),
        profile: "review".into(),
        running: true,
        queued: 0,
        task: Some("Review parser".into()),
        started_at_ms: Some(now.saturating_sub(39_000)),
        progress: Some(crate::protocol::AgentProgress::default()),
        ..Default::default()
    };
    let mut state = State {
        model: Some("group/example-2".into()),
        effort: Some("low".into()),
        ..State::default()
    };
    state.roster = vec![reviewer];
    let snap = snapshot(vec![
        turn("done", "older question", "answer", Status::Completed),
        turn("run", "current main task", "", Status::Running),
    ]);
    state.editor.restore("draft".into());
    assert_eq!(state.handle_event(ctrl('x')), Some(Action::Redraw));
    assert!(state.switcher.is_open());
    let frame = state.frame(&snap, 1, "", 120, 32);
    assert_frame_safe(&frame, 120, 32);
    let start = frame
        .lines
        .iter()
        .position(|line| line.text.contains("Agents 2"))
        .unwrap();
    let menu = &frame.lines[start..start + 5];
    assert_eq!(menu[0].text.trim(), "Agents 2");
    assert!(menu[1].text.is_empty());
    for expected in ["main", "current main task", "example-2 low"] {
        assert!(menu[2].text.contains(expected), "{:?}", menu[2].text);
    }
    for expected in ["reviewer", "Review parser", "working", "unknown", "review"] {
        assert!(menu[3].text.contains(expected), "{:?}", menu[3].text);
    }
    assert!(
        menu[4]
            .text
            .contains("↑↓ preview   Enter switch   Esc back")
    );
    assert!(!menu[2].text.contains("older question"));

    assert_eq!(state.handle_event(key(KeyCode::Down)), Some(Action::Redraw));
    assert_eq!(state.focus.as_deref(), Some("reviewer"));
    let frame = state.frame(&snap, 1, "", 120, 32);
    assert_frame_safe(&frame, 120, 32);
    assert_eq!(state.handle_event(key(KeyCode::Esc)), Some(Action::Redraw));
    assert_eq!(state.focus, None);
    assert_eq!(state.editor.text, "draft");
    assert!(!state.switcher.is_open());

    let mut idle = snapshot(vec![turn(
        "latest",
        "latest main prompt",
        "done",
        Status::Completed,
    )]);
    idle.seq += 1;
    state.editor.restore("draft".into());
    state.handle_event(ctrl('x'));
    let frame = state.frame(&idle, 1, "", 120, 32);
    let start = frame
        .lines
        .iter()
        .position(|line| line.text.contains("Agents 2"))
        .unwrap();
    let menu = &frame.lines[start..start + 5];
    assert!(menu[2].text.contains("main"));
    assert!(
        menu[2].text.contains("latest main prompt"),
        "{:?}",
        menu[2].text
    );
    assert!(!menu[2].text.contains("older question"));
    state.handle_event(key(KeyCode::Esc));
    assert_eq!(state.editor.text, "draft");
}

#[test]
fn approval_commands_show_request_details_and_route_through_agents_action() {
    use crate::protocol::{AgentApproval, AgentInfo, AgentOp};
    let agent = |name: &str, approval: Option<AgentApproval>| AgentInfo {
        name: name.into(),
        running: true,
        approval,
        ..Default::default()
    };
    let approval = AgentApproval {
        id: "req-123".into(),
        tool: "shell".into(),
        summary: "Run cargo test".into(),
        user_only: true,
    };
    let mut state = State::default();
    state.agents(
        vec![
            agent("reviewer", Some(approval.clone())),
            agent("helper", None),
        ],
        false,
    );
    let hint = state.approval_hint.clone();
    assert!(
        hint.contains("req-123")
            && hint.contains("shell")
            && hint.contains("Run cargo test")
            && hint.contains("arguments")
    );
    assert!(state.menu.approvals.iter().any(|(name, desc)| {
        name == "reviewer" && desc.contains("shell") && desc.contains("req-123")
    }));
    let snap = snapshot(vec![]);
    let frame = state.frame(&snap, 1, "", 160, 24);
    assert_frame_safe(&frame, 160, 24);
    assert!(frame.text().contains("req-123"));

    state.editor.restore("/approve reviewer".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert!(
        state.menu.hint.contains("req-123")
            && state.menu.hint.contains("shell")
            && state.menu.hint.contains("Run cargo test")
            && state.menu.hint.contains("arguments")
    );
    assert_eq!(state.editor.text, "/approve reviewer ");

    state.editor.restore("/approve reviewer wrong".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert!(state.menu.hint.contains("does not match"));
    assert_eq!(state.editor.text, "/approve reviewer wrong");

    for (command, op) in [
        (
            "/approve reviewer req-123",
            AgentOp::Approve {
                name: "reviewer".into(),
                id: "req-123".into(),
            },
        ),
        (
            "/deny reviewer req-123",
            AgentOp::Deny {
                name: "reviewer".into(),
                id: "req-123".into(),
            },
        ),
    ] {
        state.editor.restore(command.into());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Agents(op))
        );
    }

    state.editor.restore("/approve helper req-123".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert!(state.menu.hint.contains("no pending approval"));
    assert_eq!(state.editor.text, "/approve helper req-123");

    state.editor.restore("/approve ".into());
    assert_eq!(state.handle_event(key(KeyCode::Tab)), Some(Action::Redraw));
    assert_eq!(state.editor.text, "/approve reviewer req-123");
    let mut next = approval;
    next.id = "req-456".into();
    state.agents(vec![agent("reviewer", Some(next))], false);
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert!(state.menu.hint.contains("does not match"));

    state.agents(vec![agent("reviewer", None)], false);
    assert!(state.approval_hint.is_empty());
}

#[test]
fn focused_agent_footer_and_context_use_actual_model_and_effort() {
    use crate::protocol::{AgentInfo, Model};
    let now = agents::now_ms();
    let mut reviewer = AgentInfo {
        name: "reviewer".into(),
        running: true,
        model: Some("group/example-2".into()),
        effort: Some("high".into()),
        context_window: Some(200_000),
        started_at_ms: Some(now.saturating_sub(5_000)),
        ..Default::default()
    };
    reviewer.progress = Some(crate::protocol::AgentProgress::default());
    let mut state = State {
        model: Some("group/deepseek-flash".into()),
        effort: Some("persistent".into()),
        focus: Some("reviewer".into()),
        ..State::default()
    };
    state.menu.set_models(vec![
        Model {
            provider: String::new(),
            id: "group/deepseek-flash".into(),
            efforts: vec!["persistent".into()],
            context_window: Some(100_000),
        },
        Model {
            provider: String::new(),
            id: "group/example-2".into(),
            efforts: vec!["high".into()],
            context_window: Some(999_999),
        },
    ]);
    state.roster = vec![reviewer.clone()];
    let mut child = snapshot(vec![turn("t", "review", "done", Status::Completed)]);
    child.turns[0].context_tokens = Some(50_000);
    state.child = Some(child);
    let frame = state.frame(&snapshot(vec![]), 1, "", 120, 24);
    assert_frame_safe(&frame, 120, 24);
    let text = frame.text();
    assert!(text.contains("@reviewer · group/example-2"), "{text}");
    assert!(text.contains("50,000 / 200,000 (25%)"), "{text}");
    assert!(!text.contains("999,999"), "{text}");
    assert!(text.contains("high"), "{text}");

    state.provider = Some("work".into());
    reviewer.provider = Some("other".into());
    state.roster = vec![reviewer.clone()];
    let frame = state.frame(&snapshot(vec![]), 1, "", 120, 24);
    let text = frame.text();
    assert!(text.contains("@reviewer · other/group/example-2"), "{text}");

    reviewer.model = None;
    reviewer.effort = None;
    reviewer.context_window = None;
    reviewer.provider = None;
    state.provider = None;
    state.roster = vec![reviewer];
    let frame = state.frame(&snapshot(vec![]), 1, "", 120, 24);
    let text = frame.text();
    assert!(text.contains("@reviewer · unknown"), "{text}");
    assert!(!text.contains("persistent"), "{text}");
}

#[test]
fn archived_agents_are_readonly_but_can_be_viewed_and_leave() {
    use crate::protocol::AgentInfo;
    let archived_name = "archive-0123456789abcdef0123456789abcdef";
    let archived = AgentInfo {
        name: archived_name.into(),
        archived_name: Some("reviewer".into()),
        profile: "review".into(),
        state: Some("completed".into()),
        elapsed_ms: Some(123_000),
        ..Default::default()
    };
    let active = AgentInfo {
        name: "worker".into(),
        profile: "implement".into(),
        ..Default::default()
    };
    let mut state = State {
        focus: Some(archived_name.into()),
        ..State::default()
    };
    state.agents(vec![archived.clone(), active], false);
    state.focus = Some(archived_name.into());
    assert!(
        !state
            .menu
            .live
            .iter()
            .any(|(name, _)| name.as_str() == archived_name)
    );
    assert!(state.menu.live.iter().any(|(name, _)| name == "worker"));
    state.child = Some(snapshot(vec![turn(
        "done",
        "look at parser",
        "done",
        Status::Completed,
    )]));
    let frame = state.frame(&snapshot(vec![]), 1, "", 120, 24);
    assert_frame_safe(&frame, 120, 24);
    assert!(
        frame.text().contains("@reviewer [archived]"),
        "{}",
        frame.text()
    );

    state.editor.restore("hello".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert!(state.menu.hint.contains("read-only"), "{}", state.menu.hint);
    assert_eq!(state.editor.text, "hello");

    let alt_enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    assert_eq!(state.handle_event(alt_enter), Some(Action::Redraw));
    assert!(state.menu.hint.contains("read-only"), "{}", state.menu.hint);
    assert_eq!(state.editor.text, "hello");

    for command in [
        format!("/stop {archived_name}"),
        format!("/close {archived_name}"),
        format!("/agent {archived_name} hello"),
        format!("/approve {archived_name} req-123"),
    ] {
        state.editor.restore(command.clone());
        assert_eq!(
            state.handle_event(key(KeyCode::Enter)),
            Some(Action::Redraw),
            "{command}"
        );
        assert!(state.menu.hint.contains("read-only"), "{command}");
        assert_eq!(state.editor.text, command);
    }

    assert_eq!(state.handle_event(ctrl('x')), Some(Action::Redraw));
    assert!(state.switcher.is_open());
    let frame = state.frame(&snapshot(vec![]), 1, "", 120, 24);
    assert!(
        frame.text().contains("reviewer [archived]"),
        "{}",
        frame.text()
    );
    assert_eq!(state.handle_event(key(KeyCode::Up)), Some(Action::Redraw));
    assert_eq!(state.focus, None);
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert!(!state.switcher.is_open());
    assert_eq!(state.focus, None);
}

#[test]
fn archived_and_recreated_same_name_stay_distinct() {
    use crate::protocol::AgentInfo;
    let archived_name = "archive-0123456789abcdef0123456789abcdef";
    let archived = AgentInfo {
        name: archived_name.into(),
        archived_name: Some("reviewer".into()),
        profile: "review".into(),
        state: Some("completed".into()),
        elapsed_ms: Some(1_000),
        ..Default::default()
    };
    let active = AgentInfo {
        name: "reviewer".into(),
        profile: "review".into(),
        ..Default::default()
    };
    let mut state = State::default();
    state.agents(vec![archived, active], false);
    assert!(state.menu.live.iter().any(|(name, _)| name == "reviewer"));
    assert!(
        !state
            .menu
            .live
            .iter()
            .any(|(name, _)| name == archived_name)
    );

    state.focus = Some(archived_name.into());
    state.child = Some(snapshot(vec![]));
    let frame = state.frame(&snapshot(vec![]), 1, "", 120, 24);
    assert!(
        frame.text().contains("@reviewer [archived]"),
        "{}",
        frame.text()
    );
    state.focus = Some("reviewer".into());
    let frame = state.frame(&snapshot(vec![]), 1, "", 120, 24);
    assert!(frame.text().contains("@reviewer ·"), "{}", frame.text());
    assert!(
        !frame.text().contains("@reviewer [archived]"),
        "{}",
        frame.text()
    );

    state.editor.restore("/stop reviewer".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Agents(crate::protocol::AgentOp::Stop(
            "reviewer".into()
        )))
    );
    state.editor.restore("/agent reviewer task".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Submit("/agent reviewer task".into()))
    );
    state.editor.restore(format!("/stop {archived_name}"));
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert!(state.menu.hint.contains("read-only"));

    state.editor.restore(String::new());
    state.focus = Some("reviewer".into());
    assert_eq!(state.handle_event(ctrl('x')), Some(Action::Redraw));
    assert_eq!(state.handle_event(key(KeyCode::Up)), Some(Action::Redraw));
    assert_eq!(state.focus.as_deref(), Some(archived_name));
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert_eq!(state.focus.as_deref(), Some(archived_name));
    assert_eq!(state.handle_event(ctrl('x')), Some(Action::Redraw));
    assert_eq!(state.handle_event(key(KeyCode::Up)), Some(Action::Redraw));
    assert_eq!(state.focus, None);
}

#[test]
fn focus_follows_archived_identity_even_after_name_reuse() {
    use crate::protocol::AgentInfo;
    let archived_name = "archive-0123456789abcdef0123456789abcdef";
    let mut state = State::default();
    state.agents(
        vec![AgentInfo {
            agent_id: Some("original".into()),
            name: "reviewer".into(),
            profile: "review".into(),
            ..Default::default()
        }],
        false,
    );
    state.editor.restore(String::new());
    assert_eq!(state.handle_event(ctrl('x')), Some(Action::Redraw));
    assert_eq!(state.handle_event(key(KeyCode::Down)), Some(Action::Redraw));
    assert_eq!(state.focus.as_deref(), Some("reviewer"));
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    state.child = Some(snapshot(vec![]));
    let archived = AgentInfo {
        agent_id: Some("original".into()),
        name: archived_name.into(),
        archived_name: Some("reviewer".into()),
        profile: "review".into(),
        state: Some("completed".into()),
        elapsed_ms: Some(1_000),
        ..Default::default()
    };
    let active = AgentInfo {
        name: "reviewer".into(),
        profile: "review".into(),
        ..Default::default()
    };
    state.editor.restore("old draft".into());
    state.agents(vec![archived, active], false);
    assert_eq!(state.focus.as_deref(), Some(archived_name));
    assert!(!state.drafts.contains_key(&Some("reviewer".into())));
    assert!(state.child.is_none());
}

#[test]
fn archive_prefixed_live_agent_is_not_read_only() {
    use crate::protocol::AgentInfo;
    let name = "archive-worker";
    let mut state = State::default();
    state.editor.restore(String::new());
    state.agents(
        vec![AgentInfo {
            name: name.into(),
            profile: "implement".into(),
            ..Default::default()
        }],
        false,
    );
    assert_eq!(state.handle_event(ctrl('x')), Some(Action::Redraw));
    assert_eq!(state.handle_event(key(KeyCode::Down)), Some(Action::Redraw));
    assert_eq!(state.focus.as_deref(), Some(name));
    assert!(!state.focus_archived());
    assert!(!state.archived_target(name));
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    let frame = state.frame(&snapshot(vec![]), 1, "", 120, 24);
    assert_frame_safe(&frame, 120, 24);
    let text = frame.text();
    assert!(text.contains("@archive-worker"), "{text}");
    assert!(!text.contains("[archived]"), "{text}");

    state.editor.restore("hello".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::SubmitAgent {
            agent: name.into(),
            prompt: "hello".into(),
        })
    );
    state.editor.restore("again".into());
    let alt_enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    assert_eq!(
        state.handle_event(alt_enter),
        Some(Action::EnqueueAgent {
            agent: name.into(),
            prompt: "again".into(),
        })
    );
    state.editor.restore("/stop archive-worker".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Agents(crate::protocol::AgentOp::Stop(name.into())))
    );
}

#[test]
fn main_row_prefers_running_and_ignores_cancelled_queued_turn() {
    let mut state = State::default();
    state.editor.restore(String::new());
    assert_eq!(state.handle_event(ctrl('x')), Some(Action::Redraw));
    let stats = crate::metrics::Stats {
        elapsed_ms: 123_000,
        requests: 2,
        ..Default::default()
    };
    let mut done = turn("done", "question", "answer", Status::Completed);
    done.stats = Some(Box::new(stats));
    let now = agents::now_ms();
    state.main_started_at_ms = Some(now.saturating_sub(39_000));
    let snap = snapshot(vec![
        done.clone(),
        turn("run", "current task", "", Status::Running),
        turn("cancelled", "late queued", "", Status::Cancelled),
        turn("queued", "next", "", Status::Queued),
    ]);
    let frame = state.frame(&snap, 1, "", 120, 24);
    assert_frame_safe(&frame, 120, 24);
    let text = frame.text();
    let main_line = text.lines().find(|line| line.contains("main")).unwrap();
    assert!(main_line.contains("current task"), "{main_line}");
    assert!(main_line.contains("working 39s"), "{main_line}");
    assert!(main_line.contains("· 1 waiting"), "{main_line}");
    assert!(!main_line.contains("late queued"), "{main_line}");
    assert!(!main_line.contains("next"), "{main_line}");

    state.main_started_at_ms = None;
    let snap = snapshot(vec![
        done,
        turn("cancelled", "late queued", "", Status::Cancelled),
    ]);
    let frame = state.frame(&snap, 1, "", 120, 24);
    let text = frame.text();
    let main_line = text.lines().find(|line| line.contains("main")).unwrap();
    assert!(main_line.contains("question"), "{main_line}");
    assert!(main_line.contains("completed 2m3s"), "{main_line}");
    assert!(!main_line.contains("late queued"), "{main_line}");
    assert!(!main_line.contains("cancelled"), "{main_line}");
}

#[test]
fn main_row_uses_latest_actual_turn_even_in_child_view() {
    let mut state = State::default();
    state.agents(
        vec![crate::protocol::AgentInfo {
            name: "worker".into(),
            profile: "implement".into(),
            ..Default::default()
        }],
        false,
    );
    state.focus = Some("worker".into());
    state.editor.restore(String::new());
    let stats = crate::metrics::Stats {
        elapsed_ms: 123_000,
        requests: 2,
        ..Default::default()
    };
    let mut done = turn("done", "question", "answer", Status::Completed);
    done.stats = Some(Box::new(stats));
    let queued = turn("queued", "next", "", Status::Queued);
    let main_snap = snapshot(vec![done, queued]);
    state.child = Some(snapshot(vec![]));
    state.main_started_at_ms = None;
    assert_eq!(state.handle_event(ctrl('x')), Some(Action::Redraw));
    let frame = state.frame(&main_snap, 1, "", 120, 24);
    assert_frame_safe(&frame, 120, 24);
    let text = frame.text();
    let main_line = text.lines().find(|line| line.contains("main")).unwrap();
    assert!(main_line.contains("waiting · 1"), "{main_line}");
    assert!(main_line.contains("question"), "{main_line}");
    assert!(!main_line.contains("next"), "{main_line}");

    let finished_snap = snapshot(vec![turn("done", "question", "", Status::Completed)]);
    let frame = state.frame(&finished_snap, 1, "", 120, 24);
    let main_line = frame
        .text()
        .lines()
        .find(|line| line.contains("main"))
        .unwrap()
        .to_string();
    assert!(main_line.contains("completed"), "{main_line}");

    let now = agents::now_ms();
    state.main_started_at_ms = Some(now.saturating_sub(39_000));
    state.switcher.close();
    assert_eq!(state.handle_event(ctrl('x')), Some(Action::Redraw));
    let running = snapshot(vec![turn("run", "question", "", Status::Running)]);
    let frame = state.frame(&running, 1, "", 120, 24);
    assert_frame_safe(&frame, 120, 24);
    let text = frame.text();
    let main_line = text.lines().find(|line| line.contains("main")).unwrap();
    assert!(main_line.contains("working 39s"), "{main_line}");
    assert!(!main_line.contains("completed"), "{main_line}");
}

#[test]
fn attachments_show_numbered_labels_and_submit_with_text() {
    let png = &crate::raster::test_png();
    let mut state = State::new(0, ThinkingDisplay::default());
    let snap = snapshot(vec![]);
    state
        .add_image(ImageData::from_bytes(png).unwrap(), None)
        .unwrap();
    state
        .add_image(ImageData::from_bytes(png).unwrap(), None)
        .unwrap();
    state.editor.insert_text("look");
    let frame = state.frame(&snap, 0, "", 40, 16);
    let text = frame
        .lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("[Image #1][Image #2]"), "{text}");
    assert!(text.contains("look"), "{text}");
    match state.submit().unwrap() {
        Action::SubmitWithImages { prompt, images } => {
            assert_eq!(prompt, "[Image #1][Image #2]look");
            assert_eq!(images.len(), 2);
        }
        other => panic!("unexpected action: {other:?}"),
    }
    assert!(state.images.is_empty());
    assert!(state.editor.text.is_empty());
}

#[test]
fn enter_and_alt_enter_with_attached_images_produce_submit_and_enqueue() {
    let png = &crate::raster::test_png();
    let snap = snapshot(vec![turn("t", "question", "", Status::Running)]);
    let mut state = State::new(0, ThinkingDisplay::default());
    state
        .add_image(ImageData::from_bytes(png).unwrap(), None)
        .unwrap();
    state.editor.insert_text("look");
    match state.input(key(KeyCode::Enter), &snap).unwrap() {
        Action::SubmitWithImages { prompt, images } => {
            assert_eq!(prompt, "[Image #1]look");
            assert_eq!(images.len(), 1);
        }
        other => panic!("unexpected Enter action: {other:?}"),
    }
    assert!(state.images.is_empty());
    assert!(state.editor.text.is_empty());

    state
        .add_image(ImageData::from_bytes(png).unwrap(), None)
        .unwrap();
    state.editor.insert_text("later");
    let alt_enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    match state.input(alt_enter, &snap).unwrap() {
        Action::EnqueueWithImages { prompt, images } => {
            assert_eq!(prompt, "[Image #1]later");
            assert_eq!(images.len(), 1);
        }
        other => panic!("unexpected Alt+Enter action: {other:?}"),
    }
    assert!(state.images.is_empty());
    assert!(state.editor.text.is_empty());
}

#[tokio::test]
async fn attachments_clear_data_url_limits_and_agent_view() {
    let png = &crate::raster::test_png();
    let mut state = State::new(0, ThinkingDisplay::default());
    let url = ImageData::from_bytes(png).unwrap().data_url();
    let Some(Action::PasteImage(source)) = state.handle_event(Event::Paste(url.clone())) else {
        panic!("missing paste action")
    };
    let (image, thumb) = source.prepare().await.unwrap();
    state.add_image(image, thumb).unwrap();
    assert_eq!(state.images.len(), 1);
    assert_eq!(state.editor.text, "[Image #1]");
    assert_eq!(
        state.handle_event(Event::Paste("/tmp/icon.png".into())),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "[Image #1]/tmp/icon.png");
    assert_eq!(state.images.len(), 1);
    state.editor.restore("[Image #1]".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Backspace)),
        Some(Action::Redraw)
    );
    assert!(state.images.is_empty());
    state
        .add_image(ImageData::from_bytes(png).unwrap(), None)
        .unwrap();
    state.editor.restore("draft".into());
    assert_eq!(state.handle_event(ctrl('u')), Some(Action::Redraw));
    assert!(state.editor.text.is_empty() && state.images.is_empty());

    let image = ImageData::from_bytes(png).unwrap();
    for _ in 0..MAX_IMAGES {
        state.add_image(image.clone(), None).unwrap();
    }
    assert!(state.add_image(image, None).is_err());
    assert_eq!(state.images.len(), MAX_IMAGES);

    state.images.clear();
    state.editor.clear();
    state.focus = Some("worker".into());
    assert_eq!(state.handle_event(Event::Paste(url)), Some(Action::Redraw));
    assert!(state.images.is_empty());
    assert!(state.menu.hint.contains("not supported"));
    assert!(state.editor.text.is_empty());
}

#[tokio::test]
async fn image_command_loads_relative_path_and_restores_failures() {
    let png = &crate::raster::test_png();
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("pic.png"), png).unwrap();
    let mut state = State::new(0, ThinkingDisplay::default());
    state.directory = Some(tmp.path().to_path_buf());
    let Action::PasteImage(source) = state.slash("/image pic.png".into()) else {
        panic!("missing file action")
    };
    let (image, thumb) = source.prepare().await.unwrap();
    state.editor.clear();
    state.add_image(image, thumb).unwrap();
    assert_eq!(state.images.len(), 1);
    let Action::PasteImage(source) = state.slash("/image missing.png".into()) else {
        panic!("missing file action")
    };
    assert!(
        source
            .prepare()
            .await
            .unwrap_err()
            .to_string()
            .contains("cannot open image path")
    );
    assert_eq!(state.editor.text, "/image missing.png");
    state.editor.restore("[Image #1]".into());
    match state.submit().unwrap() {
        Action::SubmitWithImages { prompt, images } => {
            assert_eq!(prompt, "[Image #1]");
            assert_eq!(images.len(), 1);
        }
        other => panic!("unexpected action: {other:?}"),
    }
}

#[test]
fn tree_panel_routes_input_cursor_and_mouse_inside_the_chat_frame() {
    let nodes = [
        crate::protocol::Node {
            id: "first".into(),
            parent: None,
            label: "question".into(),
            kind: "user".into(),
        },
        crate::protocol::Node {
            id: "second".into(),
            parent: Some("first".into()),
            label: "read".into(),
            kind: "tool".into(),
        },
    ];
    let open = |state: &mut State| {
        state.tree = Some(tree::Tree::new(7, nodes.to_vec(), Some("second")));
    };
    let main = snapshot(vec![turn("t", "question", "reply", Status::Completed)]);
    let mut state = State::new(0, ThinkingDisplay::default());
    open(&mut state);
    let frame = state.frame(&main, 0, "", 40, 16);
    assert!(frame.cursor.is_none());
    assert!(frame.text().contains("Session tree 2"));
    assert!(frame.text().contains("reply"));
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Navigate(7, "second".into()))
    );
    assert!(state.tree.is_none());
    open(&mut state);
    let frame = state.frame(&main, 0, "", 40, 16);
    let top = frame
        .lines
        .iter()
        .position(|line| line.text.starts_with("Session tree"))
        .unwrap();
    let click = Event::Mouse(MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 1,
        row: (top + 2) as u16,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(
        state.handle_event(click),
        Some(Action::Navigate(7, "first".into()))
    );
    assert!(state.tree.is_none());
    open(&mut state);
    assert_eq!(state.handle_event(ctrl('d')), Some(Action::Detach));
    assert!(state.tree.is_none());
    open(&mut state);
    assert_eq!(state.handle_event(ctrl('c')), Some(Action::Redraw));
    assert!(state.tree.is_none());
}

#[test]
fn draft_commands_parse_and_dispatch_without_submitting() {
    assert_eq!(
        parse_draft_command("/draft save line one\nline two").unwrap(),
        DraftCommand::Save("line one\nline two".into())
    );
    assert_eq!(
        parse_draft_command("/draft save\n  indented").unwrap(),
        DraftCommand::Save("  indented".into())
    );
    assert_eq!(
        parse_draft_command("/draft list").unwrap(),
        DraftCommand::List
    );
    assert_eq!(
        parse_draft_command("/draft load").unwrap(),
        DraftCommand::Load(None)
    );
    assert_eq!(
        parse_draft_command("/draft load 2").unwrap(),
        DraftCommand::Load(Some(2))
    );
    assert_eq!(
        parse_draft_command("/draft load 2 ").unwrap(),
        DraftCommand::Load(Some(2))
    );
    assert!(parse_draft_command("/draft save").is_err());
    assert!(parse_draft_command("/draft load 0").is_err());
    assert!(parse_draft_command("/draft list extra").is_err());
    assert!(parse_draft_command("/draft unknown").is_err());

    let mut state = State::default();
    state.editor.restore("/draft save keep this".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert_eq!(
        state.pending_draft,
        Some(DraftCommand::Save("keep this".into()))
    );
    assert!(state.editor.text.is_empty());

    state.pending_draft = None;
    state.editor.restore("/draft list".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert_eq!(state.pending_draft, Some(DraftCommand::List));

    state.pending_draft = None;
    state.editor.restore("/draft save".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert!(state.pending_draft.is_none());
    assert_eq!(state.editor.text, "/draft save");
    assert!(state.menu.hint.contains("Usage: /draft save TEXT"));
}

#[test]
fn draft_commands_reject_images_and_preserve_input() {
    let mut state = State::default();
    state.editor.restore("/draft save text only".into());
    state.images.push(crate::protocol::ImageData {
        mime: "image/png".into(),
        data: "AA==".into(),
    });
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "/draft save text only");
    assert_eq!(state.images.len(), 1);
    assert!(state.menu.hint.contains("text-only"));
}

#[test]
fn web_draft_list_and_load_are_safe_and_text_only() {
    let drafts = parse_web_drafts(serde_json::json!({
        "drafts": [
            {"device": "web", "name": "Laptop", "text": "first\nline", "revision": 3},
            {"device": "phone", "name": "Phone", "text": "second", "revision": 7}
        ]
    }))
    .unwrap();
    let message = web_drafts_message(&drafts);
    assert!(message.contains("[1] web/Laptop r3: first line"));
    assert!(message.contains("[2] phone/Phone r7: second"));
    assert!(!message.contains('\n'));

    let mut state = State::default();
    let loaded = load_web_draft(&mut state, &drafts[0], 1).unwrap();
    assert_eq!(loaded, "Loaded draft 1 from web/Laptop");
    assert_eq!(state.editor.text, "first\nline");

    let keep = state.editor.text.clone();
    assert!(load_web_draft(&mut state, &drafts[1], 2).is_err());
    assert_eq!(state.editor.text, keep);

    let mut state = State::default();
    let too_large = WebDraft {
        device: "web".into(),
        name: "Laptop".into(),
        text: "x".repeat(MAX_PROMPT_BYTES + 1),
        revision: 1,
    };
    let error = load_web_draft(&mut state, &too_large, 1).unwrap_err();
    assert!(error.contains("too large"));
    assert!(state.editor.text.is_empty());
    assert!(parse_web_drafts(serde_json::json!({"drafts": "bad"})).is_err());
    assert_eq!(web_drafts_message(&[]), "No saved drafts");
}

#[test]
fn truncation_handles_wide_characters_and_controls() {
    assert_eq!(truncate_line("abc", 3), "abc");
    assert_eq!(truncate_line("abcd", 3), "ab…");
    assert_eq!(truncate_line("你好世界", 5), "你好…");
    assert_eq!(truncate_line("\x1b[31mred", 10), "[31mred");
    assert_eq!(truncate_line("abc", 0), "");
}

fn detail(turn: &str, kind: crate::detail::Kind, text: &str) -> crate::detail::Detail {
    crate::detail::Detail {
        at: Default::default(),
        turn: turn.into(),
        kind,
        preview: None,
        text: text.into(),
        started_ms: None,
        elapsed_ms: None,
    }
}

fn details_reply(session: &str, rows: Vec<crate::detail::Detail>) -> crate::protocol::Reply {
    crate::protocol::Reply::Details {
        session: session.into(),
        reset: false,
        rows,
    }
}

#[test]
fn missing_details_load_in_batches_and_isolate_stale_replies() {
    use crate::detail::Kind;
    use crate::protocol::Request;

    let mut main = snapshot(
        (0..70)
            .map(|i| turn(&format!("t{i}"), "q", "a", Status::Completed))
            .collect(),
    );
    let mut state = State::default();
    state.snapshot_reset(&main);
    let first = state.take_load(&main).unwrap();
    let Request::Details {
        session,
        agent: None,
        turns,
        focus: None,
    } = &first.request
    else {
        panic!("expected batch details request");
    };
    assert_eq!(session, "sess-1");
    assert_eq!(turns.len(), 64);
    assert_eq!(turns[0], "t0");
    assert!(state.take_load(&main).is_none());

    // An in-flight reply from an old branch/reconnect generation is ignored.
    let mut branch = snapshot(vec![turn("b0", "q", "a", Status::Completed)]);
    branch.id = "sess-2".into();
    state.snapshot_reset(&branch);
    state.finish_load(
        &first,
        &mut branch,
        details_reply("sess-2", vec![detail("t0", Kind::Thinking, "stale")]),
    );
    assert!(!state.transcript.has_details("t0"));

    let second = state.take_load(&branch).unwrap();
    assert!(matches!(
        &second.request,
        Request::Details { session, agent: None, turns, focus: None }
            if session == "sess-2" && turns == &vec!["b0".to_string()]
    ));
    // Rows for turns outside the requested active branch are not rendered.
    state.finish_load(
        &second,
        &mut branch,
        details_reply(
            "sess-2",
            vec![
                detail("b0", Kind::Thinking, "public"),
                detail("secret", Kind::Thinking, "private replay"),
            ],
        ),
    );
    assert!(state.transcript.has_details("b0"));
    assert!(!state.transcript.has_details("secret"));
    assert!(state.take_load(&branch).is_none());

    // The remaining six turns of the first snapshot form the next batch.
    state.snapshot_reset(&main);
    let batch = state.take_load(&main).unwrap();
    state.finish_load(&batch, &mut main, details_reply("sess-1", vec![]));
    let Request::Details { turns, .. } = &state.take_load(&main).unwrap().request else {
        panic!("expected next batch");
    };
    assert_eq!(turns.len(), 6);
    assert_eq!(turns[0], "t64");
}

#[test]
fn missing_tool_details_refetch_one_turn_on_expand() {
    use crate::detail::Kind;
    use crate::protocol::{Request, ToolStatus, ToolStep};

    let mut first = turn("t1", "question", "", Status::Completed);
    first.tools.push(ToolStep {
        agent: None,
        at: Default::default(),
        index: 0,
        name: "read".into(),
        status: ToolStatus::Done,
    });
    let mut main = snapshot(vec![first]);
    let mut state = State::default();
    state.snapshot_reset(&main);
    let batch = state.take_load(&main).unwrap();
    assert!(matches!(
        &batch.request,
        Request::Details { turns, focus: None, .. } if turns == &vec!["t1".to_string()]
    ));
    // Long turns may be dropped whole from the batch reply.
    state.finish_load(
        &batch,
        &mut snapshot(vec![]),
        details_reply("sess-1", vec![]),
    );
    assert!(state.take_load(&main).is_none());

    let frame = state.frame(&main, 0, "", 60, 18);
    let row = frame
        .lines
        .iter()
        .position(|line| line.text.contains("read"))
        .expect("tool row");
    let click = Event::Mouse(MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 3,
        row: row as u16,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(state.handle_event(click), Some(Action::Redraw));
    let focus = state.take_load(&main).unwrap();
    assert!(matches!(
        &focus.request,
        Request::Details { session, agent: None, turns, focus: Some(Kind::Call(0)) }
            if session == "sess-1" && turns == &vec!["t1".to_string()]
    ));
    state.finish_load(
        &focus,
        &mut main,
        details_reply("sess-1", vec![detail("t1", Kind::Call(0), "full")]),
    );
    assert!(state.transcript.has_details("t1"));
}

#[test]
fn partially_resident_turn_fetches_missing_tool_details_once() {
    use crate::detail::Kind;
    use crate::protocol::{Request, ToolStatus, ToolStep};

    let mut turn1 = turn("t1", "inspect", "done", Status::Completed);
    for index in 0..2 {
        turn1.tools.push(ToolStep {
            agent: None,
            at: Default::default(),
            index,
            name: "read".into(),
            status: ToolStatus::Done,
        });
    }
    let mut main = snapshot(vec![turn1]);
    let mut state = State::default();
    state.snapshot_reset(&main);
    // Simulate an attach snapshot where only tool 1 survived in memory.
    state.transcript.update(
        false,
        vec![
            detail("t1", Kind::Call(1), r#"{"path":"second.txt"}"#),
            detail("t1", Kind::Result(1), "1\tline"),
        ],
    );
    assert!(state.transcript.has_details("t1"));

    let load = state
        .take_load(&main)
        .expect("partially resident turn must request missing details");
    assert!(matches!(
        &load.request,
        Request::Details { turns, focus: None, .. } if turns == &vec!["t1".to_string()]
    ));
    state.finish_load(
        &load,
        &mut main,
        details_reply(
            "sess-1",
            vec![
                detail("t1", Kind::Call(0), r#"{"path":"first.txt"}"#),
                detail("t1", Kind::Result(0), "1\tfirst"),
                detail("t1", Kind::Call(1), r#"{"path":"second.txt"}"#),
                detail("t1", Kind::Result(1), "1\tline"),
            ],
        ),
    );
    assert!(state.take_load(&main).is_none());
    let frame = state.frame(&main, 0, "", 80, 20);
    let text = frame
        .lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("read first.txt"), "{text}");
    assert!(text.contains("read second.txt"), "{text}");
}

#[test]
fn child_details_are_scoped_to_the_active_agent() {
    use crate::detail::Kind;
    use crate::protocol::Request;

    let main = snapshot(vec![turn("m1", "q", "a", Status::Completed)]);
    let child = Snapshot {
        id: "agent-1".into(),
        title: "child".into(),
        seq: 1,
        choice: None,
        turns: vec![turn("c1", "q", "a", Status::Completed)],
    };
    let mut state = State::default();
    state.snapshot_reset(&main);
    state.focus = Some("worker".into());
    state.child_view.update(true, vec![]);
    state.child = Some(child.clone());
    let load = state.take_load(&main).unwrap();
    assert!(matches!(
        &load.request,
        Request::Details { agent: Some(agent), turns, focus: None, .. }
            if agent == "agent-1" && turns == &vec!["c1".to_string()]
    ));

    // Switching preview to another agent rejects the old reply.
    let mut other = child.clone();
    other.id = "agent-2".into();
    other.turns = vec![turn("c2", "q", "a", Status::Completed)];
    state.child_view.update(true, vec![]);
    state.child = Some(other);
    state.finish_load(
        &load,
        &mut snapshot(vec![]),
        details_reply("sess-1", vec![detail("c1", Kind::Thinking, "old agent")]),
    );
    assert!(!state.child_view.has_details("c1"));
    assert!(!state.transcript.has_details("c1"));

    let next = state.take_load(&main).unwrap();
    assert!(matches!(
        &next.request,
        Request::Details { agent: Some(agent), turns, .. }
            if agent == "agent-2" && turns == &vec!["c2".to_string()]
    ));
    let mut main_turn = main.clone();
    state.finish_load(
        &next,
        &mut main_turn,
        details_reply("sess-1", vec![detail("c2", Kind::Thinking, "new agent")]),
    );
    assert!(state.child_view.has_details("c2"));
    assert!(!state.transcript.has_details("c2"));
}

#[test]
fn page_up_at_history_top_loads_older_page_without_moving_scroll() {
    use crate::protocol::{Reply, Request};

    let body = "line\n".repeat(20);
    let mut main = snapshot(vec![
        turn("t2", "q2", &body, Status::Completed),
        turn("t3", "q3", &body, Status::Completed),
    ]);
    let mut state = State::default();
    state.snapshot_reset(&main);
    let _ = state.frame(&main, 0, "", 40, 12);
    state.scroll_back = state.max_scroll;
    let before = state.scroll_back;
    assert!(before > 0);
    let event = key(KeyCode::PageUp);
    assert_eq!(state.input(event, &main), Some(Action::Redraw));
    let load = state.take_load(&main).unwrap();
    assert!(matches!(
        &load.request,
        Request::History { session, agent: None, before: Some(cursor) }
            if session == "sess-1" && cursor == "t2"
    ));
    state.finish_load(
        &load,
        &mut main,
        Reply::History {
            session: "sess-1".into(),
            turns: vec![turn("t1", "q1", &body, Status::Completed)],
        },
    );
    assert_eq!(
        main.turns.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        vec!["t1", "t2", "t3"]
    );
    assert_eq!(state.scroll_back, before);
    let _ = state.frame(&main, 0, "", 40, 12);
    assert_eq!(state.scroll_back, before);

    // An empty page stops further PageUp history requests.
    state.scroll_back = state.max_scroll;
    assert_eq!(
        state.input(key(KeyCode::PageUp), &main),
        Some(Action::Redraw)
    );
    let load = state.take_load(&main).unwrap();
    assert!(
        matches!(&load.request, Request::History { before: Some(cursor), .. } if cursor == "t1")
    );
    state.finish_load(
        &load,
        &mut main,
        Reply::History {
            session: "sess-1".into(),
            turns: vec![],
        },
    );
    assert!(!state.has_older);
    assert!(state.input(key(KeyCode::PageUp), &main).is_none());
}

#[test]
fn short_pastes_remain_inline_without_folding() {
    let mut state = State::default();
    let ten_lines = (1..=10)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        state.handle_event(Event::Paste(ten_lines.clone())),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, ten_lines);
    assert!(state.editor.pasted.is_empty());

    state.editor.clear();
    let thousand_chars = "a".repeat(LARGE_PASTE_CHARS);
    assert_eq!(
        state.handle_event(Event::Paste(thousand_chars.clone())),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, thousand_chars);
    assert!(state.editor.pasted.is_empty());

    // More than 10 lines but shorter than its folded label stays inline so
    // expanded_len() >= text.len() always holds.
    state.editor.clear();
    let bare_newlines = "\n".repeat(LARGE_PASTE_LINES + 1);
    assert_eq!(
        state.handle_event(Event::Paste(bare_newlines.clone())),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, bare_newlines);
    assert!(state.editor.pasted.is_empty());
    assert_eq!(state.editor.expanded_len(), state.editor.text.len());
}

#[test]
fn large_and_multiline_pastes_fold_move_delete_and_expand() {
    let png = &crate::raster::test_png();
    let mut state = State::new(0, ThinkingDisplay::default());

    // Multi-line (> 10 lines) paste with CRLF, tabs, and control chars.
    let multiline_raw = (1..=12)
        .map(|i| format!("row\t{i}\x1b[31m"))
        .collect::<Vec<_>>()
        .join("\r\n")
        + "\r\n";
    let multiline_clean = sanitize_input(&multiline_raw);
    state.editor.insert_text("before ");
    assert_eq!(
        state.handle_event(Event::Paste(multiline_raw)),
        Some(Action::Redraw)
    );
    state.editor.insert_text(" after");
    assert_eq!(state.editor.text, "before [Pasted text #1, 12 lines] after");
    assert_eq!(state.editor.pasted.len(), 1);
    assert_eq!(state.editor.pasted[0].id, 1);
    assert_eq!(state.editor.pasted[0].start, "before ".len());
    assert_eq!(
        state.editor.expanded_text(),
        format!("before {multiline_clean} after")
    );
    assert_eq!(
        state.editor.expanded_len(),
        state.editor.expanded_text().len()
    );

    // Atomic Left/Right movement across the folded token.
    let block_start = "before ".len();
    let block_end = block_start + "[Pasted text #1, 12 lines]".len();
    state.editor.cursor = block_end;
    assert_eq!(state.handle_event(key(KeyCode::Left)), Some(Action::Redraw));
    assert_eq!(state.editor.cursor, block_start);
    assert_eq!(
        state.handle_event(key(KeyCode::Right)),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.cursor, block_end);

    // Atomic Up/Down snapping: cursor never lands inside a folded block.
    let mut vert = State::new(0, ThinkingDisplay::default());
    vert.editor.insert_text("top line\n");
    let pasted_12 = (1..=12)
        .map(|i| format!("line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        vert.handle_event(Event::Paste(pasted_12.clone())),
        Some(Action::Redraw)
    );
    vert.editor.insert_text("\nbottom line");
    let v_start = "top line\n".len();
    let v_end = v_start + "[Pasted text #1, 12 lines]".len();
    vert.editor.cursor = 4; // column 4 on "top line"
    assert!(vert.editor.move_down(80));
    assert_eq!(vert.editor.cursor, v_end);
    assert!(vert.editor.move_down(80));
    assert_eq!(vert.editor.cursor, v_end + 1 + 4);
    assert!(vert.editor.move_up(80));
    assert_eq!(vert.editor.cursor, v_start);
    assert!(vert.editor.move_up(80));
    assert_eq!(vert.editor.cursor, 4);

    // Narrow terminal soft-wrapping inside the label also snaps cleanly via vertical_key.
    let mut narrow = State::new(0, ThinkingDisplay::default());
    narrow.handle_event(Event::Paste(pasted_12.clone()));
    assert_eq!(narrow.editor.cursor, "[Pasted text #1, 12 lines]".len());
    assert!(narrow.editor.move_up(10));
    assert_eq!(narrow.editor.cursor, 0);
    assert!(narrow.editor.move_down(10));
    assert_eq!(narrow.editor.cursor, "[Pasted text #1, 12 lines]".len());

    // Atomic Backspace and Delete remove the entire folded block.
    state.editor.cursor = block_end;
    assert_eq!(
        state.handle_event(key(KeyCode::Backspace)),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "before  after");
    assert!(state.editor.pasted.is_empty());

    // Paste again (gets #2) and delete from block.start with Delete key.
    assert_eq!(
        state.handle_event(Event::Paste(pasted_12.clone())),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "before [Pasted text #2, 12 lines] after");
    assert_eq!(state.handle_event(key(KeyCode::Left)), Some(Action::Redraw));
    assert_eq!(state.editor.cursor, "before ".len());
    assert_eq!(
        state.handle_event(key(KeyCode::Delete)),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "before  after");
    assert!(state.editor.pasted.is_empty());

    // Coexist with [Image #1], [Image #2], delete [Image #1], and submit with images.
    state.editor.clear();
    state
        .add_image(ImageData::from_bytes(png).unwrap(), None)
        .unwrap();
    state
        .add_image(ImageData::from_bytes(png).unwrap(), None)
        .unwrap();
    state.editor.insert_text(" ");
    let large_cjk = "中文代码测试fn main() { println!(\"你好\"); }\n".repeat(1200);
    assert!(large_cjk.len() > 50 * 1024);
    assert_eq!(
        state.handle_event(Event::Paste(large_cjk.clone())),
        Some(Action::Redraw)
    );
    assert_eq!(
        state.editor.text,
        "[Image #1][Image #2] [Pasted text #1, 1200 lines]"
    );
    // Delete [Image #1]; [Image #2] renames to [Image #1] and pasted span stays exact.
    state.editor.cursor = "[Image #1]".len();
    assert_eq!(
        state.handle_event(key(KeyCode::Backspace)),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "[Image #1] [Pasted text #1, 1200 lines]");
    assert_eq!(state.editor.pasted[0].start, "[Image #1] ".len());
    match state.handle_event(key(KeyCode::Enter)).unwrap() {
        Action::SubmitWithImages { prompt, images } => {
            assert_eq!(prompt, format!("[Image #1] {large_cjk}"));
            assert_eq!(images.len(), 1);
        }
        other => panic!("unexpected action: {other:?}"),
    }
    assert!(state.editor.pasted.is_empty());
    assert_eq!(state.editor.next_paste_id, 0);

    // Single-line large (> 1000 chars) paste uses singular "1 line" and expands on Alt+Enter.
    let one_line = "x".repeat(LARGE_PASTE_CHARS + 50);
    assert_eq!(
        state.handle_event(Event::Paste(one_line.clone())),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "[Pasted text #1, 1 line]");
    let alt_enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
    assert_eq!(
        state.handle_event(alt_enter.clone()),
        Some(Action::Enqueue(one_line.clone()))
    );
    assert!(state.editor.text.is_empty());
    assert!(state.editor.pasted.is_empty());

    // Focused subagent view expands folded paste on both Enter and Alt+Enter.
    state.focus = Some("worker".into());
    assert_eq!(
        state.handle_event(Event::Paste(pasted_12.clone())),
        Some(Action::Redraw)
    );
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::SubmitAgent {
            agent: "worker".into(),
            prompt: pasted_12.clone(),
        })
    );
    assert_eq!(
        state.handle_event(Event::Paste(pasted_12.clone())),
        Some(Action::Redraw)
    );
    assert_eq!(
        state.handle_event(alt_enter),
        Some(Action::EnqueueAgent {
            agent: "worker".into(),
            prompt: pasted_12.clone(),
        })
    );
    state.focus = None;

    // /draft save with folded paste expands before saving and enforces 256 KiB cap.
    state.editor.insert_text("/draft save ");
    assert_eq!(
        state.handle_event(Event::Paste(pasted_12.clone())),
        Some(Action::Redraw)
    );
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert_eq!(state.pending_draft, Some(DraftCommand::Save(pasted_12)));
    let max_draft = format!("/draft save {}", "z".repeat(MAX_PROMPT_BYTES));
    assert!(parse_draft_command(&max_draft).is_ok());
    let over_draft = format!("/draft save {}", "z".repeat(MAX_PROMPT_BYTES + 1));
    assert_eq!(
        parse_draft_command(&over_draft).unwrap_err(),
        "Draft is too large (256 KiB max)"
    );

    // Whitespace-only folded paste does not submit.
    state.editor.clear();
    let spaces = "    \n".repeat(15);
    assert_eq!(
        state.handle_event(Event::Paste(spaces)),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "[Pasted text #1, 15 lines]");
    assert_eq!(state.handle_event(key(KeyCode::Enter)), None);
}

#[test]
fn literal_pasted_label_is_never_expanded() {
    let mut state = State::default();
    let literal = "[Pasted text #1, 12 lines]";
    state.editor.insert_text(literal);
    assert!(state.editor.pasted.is_empty());
    assert_eq!(state.editor.expanded_text(), literal);
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Submit(literal.to_owned()))
    );

    // Even alongside a real folded paste with the exact same label text,
    // only the registered span expands.
    let real = (1..=12)
        .map(|i| format!("real line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    state.editor.insert_text(literal);
    state.editor.insert_text(" | ");
    assert_eq!(
        state.handle_event(Event::Paste(real.clone())),
        Some(Action::Redraw)
    );
    assert_eq!(
        state.editor.text,
        "[Pasted text #1, 12 lines] | [Pasted text #1, 12 lines]"
    );
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Submit(format!("{literal} | {real}")))
    );
}

#[test]
fn multiple_folded_pastes_track_spans_and_clip_cleanly_on_overflow() {
    let mut state = State::default();
    let first = (1..=11)
        .map(|i| format!("first-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let second = (1..=13)
        .map(|i| format!("second-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");

    // Paste #1, then move home and paste #2 before #1, plus edits around both.
    assert_eq!(
        state.handle_event(Event::Paste(first.clone())),
        Some(Action::Redraw)
    );
    state.editor.move_home();
    assert_eq!(
        state.handle_event(Event::Paste(second.clone())),
        Some(Action::Redraw)
    );
    state.editor.insert_text(" :: ");
    state.editor.move_home();
    state.editor.insert_text("HEAD ");
    state.editor.move_end();
    state.editor.insert_text(" TAIL");
    assert_eq!(
        state.editor.text,
        "HEAD [Pasted text #2, 13 lines] :: [Pasted text #1, 11 lines] TAIL"
    );
    assert_eq!(
        state.editor.expanded_text(),
        format!("HEAD {second} :: {first} TAIL")
    );
    // Delete " :: " between the two folded blocks and verify spans stay exact.
    let gap_end = "HEAD [Pasted text #2, 13 lines] :: ".len();
    state.editor.cursor = gap_end;
    for _ in 0..4 {
        assert!(state.editor.backspace());
    }
    assert_eq!(
        state.editor.text,
        "HEAD [Pasted text #2, 13 lines][Pasted text #1, 11 lines] TAIL"
    );
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Submit(format!("HEAD {second}{first} TAIL")))
    );

    // Enforce expanded_len() <= MAX_PROMPT_BYTES across multiple folded pastes,
    // clipping at grapheme boundaries on overflow while still allowing Enter.
    let chunk_a = "A".repeat(150 * 1024);
    assert_eq!(
        state.handle_event(Event::Paste(chunk_a.clone())),
        Some(Action::Redraw)
    );
    assert!(!state.editor.limit_hit);
    assert_eq!(state.editor.expanded_len(), chunk_a.len());
    assert_eq!(state.editor.text, "[Pasted text #1, 1 line]");

    let remaining = MAX_PROMPT_BYTES - chunk_a.len();
    let cjk_overflow = "你".repeat(remaining / 3 + 50);
    assert_eq!(
        state.handle_event(Event::Paste(cjk_overflow)),
        Some(Action::Redraw)
    );
    assert!(state.editor.limit_hit);
    let expected_cjk = "你".repeat(remaining / 3);
    assert_eq!(
        state.editor.expanded_len(),
        chunk_a.len() + expected_cjk.len()
    );
    assert!(state.editor.expanded_len() <= MAX_PROMPT_BYTES);
    assert_eq!(
        state.editor.text,
        "[Pasted text #1, 1 line][Pasted text #2, 1 line]"
    );

    // Submitting the clipped draft with Enter succeeds and clears limit_hit.
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Submit(format!("{chunk_a}{expected_cjk}")))
    );
    assert!(!state.editor.limit_hit);
    assert!(state.editor.text.is_empty());
    assert!(state.editor.pasted.is_empty());
}

#[test]
fn focused_subagent_accepts_full_256k_prompt_and_pages_older_history() {
    let mut state = State::default();
    let main = snapshot(vec![turn("m1", "main", "ok", Status::Completed)]);
    state.snapshot_reset(&main);

    // Full 256 KiB prompt in focused subagent view submits via Action::SubmitAgent
    // without losing any bytes to a "/agent NAME " prefix.
    state.focus = Some("worker".into());
    let full = "w".repeat(MAX_PROMPT_BYTES);
    assert_eq!(
        state.handle_event(Event::Paste(full.clone())),
        Some(Action::Redraw)
    );
    assert!(!state.editor.limit_hit);
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::SubmitAgent {
            agent: "worker".into(),
            prompt: full.clone(),
        })
    );
    assert_eq!(
        state.handle_event(Event::Paste(full.clone())),
        Some(Action::Redraw)
    );
    assert_eq!(
        state.handle_event(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT))),
        Some(Action::EnqueueAgent {
            agent: "worker".into(),
            prompt: full,
        })
    );

    // PageUp at top of focused child view triggers Request::History with agent: Some(child.id).
    let body = "line\n".repeat(20);
    let child_snap = Snapshot {
        choice: None,
        id: "aid-worker".into(),
        title: String::new(),
        seq: 0,
        turns: vec![
            turn("aid-worker-1", "q1", &body, Status::Completed),
            turn("aid-worker-2", "q2", &body, Status::Completed),
        ],
    };
    state.child = Some(child_snap);
    state.child_has_older = true;
    let _ = state.frame(&main, 0, "", 40, 12);
    state.scroll_back = state.max_scroll;
    assert!(state.scroll_back > 0);

    let mut main_mut = main.clone();
    assert_eq!(
        state.input(key(KeyCode::PageUp), &main_mut),
        Some(Action::Redraw)
    );
    let load = state.take_load(&main_mut).unwrap();
    assert!(matches!(
        &load.request,
        crate::protocol::Request::History {
            session,
            agent: Some(agent),
            before: Some(cursor),
        } if session == "sess-1" && agent == "aid-worker" && cursor == "aid-worker-1"
    ));
    state.finish_load(
        &load,
        &mut main_mut,
        crate::protocol::Reply::History {
            session: "sess-1".into(),
            turns: vec![turn("aid-worker-0", "q0", &body, Status::Completed)],
        },
    );
    assert_eq!(
        state
            .child
            .as_ref()
            .unwrap()
            .turns
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        vec!["aid-worker-0", "aid-worker-1", "aid-worker-2"]
    );
    assert!(state.child_has_older);
}

#[test]
fn login_and_logout_slash_completion_and_submission() {
    let mut state = State::default();
    let snap = snapshot(vec![]);

    // Typing /login and pressing Enter immediately dispatches Action::Login(None).
    state.editor.restore("/login".into());
    assert_eq!(
        state.input(key(KeyCode::Enter), &snap),
        Some(Action::Login(None))
    );

    // Typing /logout and pressing Enter immediately dispatches Action::Logout(None).
    state.editor.restore("/logout".into());
    assert_eq!(
        state.input(key(KeyCode::Enter), &snap),
        Some(Action::Logout(None))
    );

    // Tab completion for /login <pattern> completes all built-in providers in alphabetical order.
    state.editor.restore("/login an".into());
    let menu_text = state
        .menu_lines(80, 6)
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(menu_text.contains("ant-ling"));
    assert!(menu_text.contains("anthropic"));
    state.editor.restore("/login anth".into());
    assert_eq!(state.input(key(KeyCode::Tab), &snap), Some(Action::Redraw));
    assert_eq!(state.editor.text, "/login anthropic");
    assert_eq!(
        state.input(key(KeyCode::Enter), &snap),
        Some(Action::Login(Some("anthropic".into())))
    );

    // Before auth status is loaded, /usage and /logout must not list unlogged-in providers.
    state.editor.restore("/usage ".into());
    assert!(state.menu_lines(100, 6).is_empty());
    state.editor.restore("/logout ".into());
    assert!(state.menu_lines(100, 6).is_empty());

    // Refresh auth status and verify connected tag, /logout, and /usage filtering.
    let providers = vec![
        xh_protocol::auth::AuthProviderInfo {
            id: "anthropic".into(),
            aliases: vec!["claude".into()],
            name: "Anthropic (Claude Pro/Max)".into(),
            description: "Claude".into(),
            is_subscription: true,
            signed_in: true,
            credential_kind: Some("oauth".into()),
            account: Some("alice@example.com".into()),
            configured_in_models_json: false,
            methods: vec![xh_protocol::auth::AuthMethodInfo {
                id: "oauth".into(),
                label: "Claude Pro/Max".into(),
                description: "OAuth".into(),
                kind: "browser_pkce".into(),
                available: true,
                unavailable_reason: None,
            }],
        },
        xh_protocol::auth::AuthProviderInfo {
            id: "google".into(),
            aliases: vec!["gemini".into()],
            name: "Google Gemini".into(),
            description: "Gemini".into(),
            is_subscription: true,
            signed_in: true,
            credential_kind: Some("api_key".into()),
            account: None,
            configured_in_models_json: false,
            methods: vec![xh_protocol::auth::AuthMethodInfo {
                id: "api_key".into(),
                label: "API key".into(),
                description: "API key".into(),
                kind: "api_key".into(),
                available: true,
                unavailable_reason: None,
            }],
        },
        xh_protocol::auth::AuthProviderInfo {
            id: "magpie".into(),
            aliases: vec![],
            name: "magpie".into(),
            description: "Stored credential".into(),
            is_subscription: false,
            signed_in: true,
            credential_kind: Some("api_key".into()),
            account: None,
            configured_in_models_json: true,
            methods: vec![],
        },
        xh_protocol::auth::AuthProviderInfo {
            id: "openai-codex".into(),
            aliases: vec!["codex".into()],
            name: "OpenAI Codex (ChatGPT Plus/Pro)".into(),
            description: "Codex".into(),
            is_subscription: true,
            signed_in: false,
            credential_kind: None,
            account: None,
            configured_in_models_json: false,
            methods: vec![xh_protocol::auth::AuthMethodInfo {
                id: "oauth".into(),
                label: "ChatGPT Plus/Pro".into(),
                description: "OAuth".into(),
                kind: "browser_pkce".into(),
                available: true,
                unavailable_reason: None,
            }],
        },
        xh_protocol::auth::AuthProviderInfo {
            id: "openrouter".into(),
            aliases: vec![],
            name: "OpenRouter".into(),
            description: "OpenRouter".into(),
            is_subscription: false,
            signed_in: true,
            credential_kind: Some("api_key".into()),
            account: None,
            configured_in_models_json: false,
            methods: vec![xh_protocol::auth::AuthMethodInfo {
                id: "api_key".into(),
                label: "API key".into(),
                description: "API key".into(),
                kind: "api_key".into(),
                available: true,
                unavailable_reason: None,
            }],
        },
    ];
    state.menu.set_auth_providers(&providers);
    state.editor.restore("/login ".into());
    let login_menu = state
        .menu_lines(100, 10)
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(login_menu.contains("account"));
    assert!(login_menu.contains("api"));
    assert!(login_menu.contains("Anthropic (Claude Pro/Max) · connected (subscription)"));
    assert!(!login_menu.contains("magpie"));

    state.editor.restore("/logout ".into());
    let logout_menu = state
        .menu_lines(100, 10)
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(logout_menu.contains("anthropic"));
    assert!(logout_menu.contains("google"));
    assert!(logout_menu.contains("magpie"));
    assert!(logout_menu.contains("openrouter"));
    assert!(!logout_menu.contains("openai-codex"));
    assert_eq!(
        state.input(key(KeyCode::Enter), &snap),
        Some(Action::Logout(Some("anthropic".into())))
    );

    // /usage completes only signed-in providers whose credential kind supports remote quota.
    state.editor.restore("/usage ".into());
    let usage_menu = state
        .menu_lines(100, 10)
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(usage_menu.contains("anthropic"));
    assert!(usage_menu.contains("openrouter"));
    assert!(!usage_menu.contains("google"));
    assert!(!usage_menu.contains("magpie"));
    assert!(!usage_menu.contains("openai-codex"));

    // Signing out clears supports_usage and strips the connected suffix cleanly.
    state.menu.mark_auth_signed_in("anthropic", false);
    state.editor.restore("/usage ".into());
    let usage_after_logout = state
        .menu_lines(100, 10)
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!usage_after_logout.contains("anthropic"));
    assert!(usage_after_logout.contains("openrouter"));
    state.editor.restore("/login an".into());
    let login_after_logout = state
        .menu_lines(100, 10)
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(login_after_logout.contains("Anthropic (Claude Pro/Max)"));
    assert!(!login_after_logout.contains("connected"));

    state.editor.restore("/usage".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Usage(None))
    );
    state.editor.restore("/usage google".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Usage(Some("google".into())))
    );
    state.usage = Some(crate::ui::usage::UsageModal::loading(Some("google".into())));
    state
        .usage
        .as_mut()
        .unwrap()
        .apply_report(xh_protocol::usage::UsageReport {
            providers: vec![xh_protocol::usage::ProviderUsage {
                provider: "google".into(),
                provider_name: "Google (AI Plan & Gemini)".into(),
                account: Some("dev@example.com".into()),
                plan: Some("Google AI Plan".into()),
                status: "ok".into(),
                error: None,
                credits: None,
                windows: vec![xh_protocol::usage::UsageWindow {
                    label: "Monthly allowance".into(),
                    used_percent: Some(25.0),
                    remaining_percent: Some(75.0),
                    detail: None,
                    resets_at_ms: None,
                    limit_reached: false,
                }],
                breakdown: vec![xh_protocol::usage::UsageBreakdown {
                    label: "gemini-4-neon".into(),
                    value: "25%".into(),
                }],
                fetched_at_ms: 0,
            }],
            fetched_at_ms: 0,
        });
    let frame = state.frame(&snap, 1, "", 100, 24);
    assert_frame_safe(&frame, 100, 24);
    let rendered = frame.text();
    assert!(rendered.contains("Usage · google"), "{rendered}");
    assert!(rendered.contains("25% used (75% left)"), "{rendered}");
    assert!(rendered.contains("gemini-4-neon 25%"), "{rendered}");
    assert_eq!(
        state.input(key(KeyCode::Char('r')), &snap),
        Some(Action::Usage(Some("google".into())))
    );
    assert_eq!(state.input(key(KeyCode::Esc), &snap), Some(Action::Redraw));
    assert!(state.usage.is_none());

    // Multiple arguments show usage hint and restore draft.
    state.editor.restore("/login foo bar".into());
    assert_eq!(
        state.input(key(KeyCode::Enter), &snap),
        Some(Action::Redraw)
    );
    assert_eq!(state.menu.hint, "Usage: /login [account | api | PROVIDER]");
    assert_eq!(state.editor.text, "/login foo bar");

    state.editor.restore("/logout foo bar".into());
    assert_eq!(
        state.input(key(KeyCode::Enter), &snap),
        Some(Action::Redraw)
    );
    assert_eq!(state.menu.hint, "Usage: /logout [PROVIDER]");

    // Disallowed in subagent focus view.
    state.focus = Some("worker".into());
    state.editor.restore("/login".into());
    assert_eq!(
        state.input(key(KeyCode::Enter), &snap),
        Some(Action::Redraw)
    );
    assert_eq!(state.menu.hint, "Select main to manage provider logins");
    state.editor.restore("/logout".into());
    assert_eq!(
        state.input(key(KeyCode::Enter), &snap),
        Some(Action::Redraw)
    );
    assert_eq!(state.menu.hint, "Select main to manage provider logins");
}

#[test]
fn auth_modal_renders_safely_in_chat_frame_and_intercepts_input() {
    let mut state = State::default();
    let snap = snapshot(vec![]);
    state.auth = Some(auth::AuthModal::from_flow(
        xh_protocol::auth::AuthFlowView {
            flow_id: "flow-1".into(),
            provider: "anthropic".into(),
            provider_name: "Anthropic (Claude Pro/Max)".into(),
            method: "api_key".into(),
            phase: xh_protocol::auth::AuthFlowPhase::PromptSecret,
            methods: vec![],
            auth_url: None,
            user_code: None,
            instructions: Some("Paste your Anthropic API key:".into()),
            prompt_label: Some("Anthropic API key".into()),
            prompt_placeholder: Some("Paste API key".into()),
            secret_input: true,
            error: None,
            account: None,
            active_provider: None,
            available_providers: vec![],
        },
    ));

    assert_eq!(
        state.input(Event::Paste("sk-ant-top-secret".into()), &snap),
        Some(Action::Redraw)
    );
    // Secret must never appear in rendered chat frame across standard and small sizes.
    for (w, h) in [(24, 10), (40, 14), (80, 24), (100, 30)] {
        let frame = state.frame(&snap, 1, "", w, h);
        assert_frame_safe(&frame, w, h);
        let text = frame.text();
        assert!(!text.contains("sk-ant-top-secret"));
    }
    assert_eq!(
        state.input(key(KeyCode::Enter), &snap),
        Some(Action::Auth(AuthCommand::Input {
            flow_id: "flow-1".into(),
            input: "sk-ant-top-secret".into(),
        }))
    );

    // Esc cancels active flow and closes modal.
    assert_eq!(
        state.input(key(KeyCode::Esc), &snap),
        Some(Action::Auth(AuthCommand::Cancel {
            flow_id: "flow-1".into(),
        }))
    );
    assert!(state.auth.is_none());
}

#[test]
fn top_rule_displays_retry_progress_during_running_turn() {
    let mut state = State::new(0, crate::provider::ThinkingDisplay::default());
    let snap = snapshot(vec![turn("t1", "hi", "", Status::Running)]);

    state.retry = Some(crate::protocol::RetryState {
        attempt: 2,
        max_attempts: 3,
        delay_ms: 4_000,
        reason: "Cannot connect to provider".into(),
    });
    let frame = state.frame(&snap, 1, "", 100, 20);
    assert_frame_safe(&frame, 100, 20);
    assert!(
        frame
            .text()
            .contains("Retrying 2/3 in 4s · Cannot connect to provider"),
        "{}",
        frame.text()
    );

    // Narrow terminals truncate the retry label cleanly without panicking.
    let narrow = state.frame(&snap, 1, "", 32, 12);
    assert_frame_safe(&narrow, 32, 12);
    assert!(narrow.text().contains("Retrying 2/3"), "{}", narrow.text());

    // Clearing retry returns to normal activity label.
    state.retry = None;
    let cleared = state.frame(&snap, 1, "", 100, 20);
    assert_frame_safe(&cleared, 100, 20);
    assert!(!cleared.text().contains("Retrying"));
}

#[test]
fn reload_command_completes_and_rejects_bad_use_without_losing_input() {
    let mut state = State::default();
    state.editor.restore("/rel".into());
    assert_eq!(state.handle_event(key(KeyCode::Tab)), Some(Action::Redraw));
    assert_eq!(state.editor.text, "/reload");
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Reload)
    );
    assert!(state.editor.text.is_empty());

    // Only the exact spelling is a local command.
    assert!(matches!(state.slash("/Reload".into()), Action::Submit(_)));

    state.editor.restore("/reload now".into());
    assert_eq!(
        state.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert_eq!(state.editor.text, "/reload now");
    assert_eq!(state.menu.hint, "Use /reload without arguments");

    let mut child = State {
        focus: Some("checker".into()),
        ..State::default()
    };
    child.editor.restore("/reload".into());
    assert_eq!(
        child.handle_event(key(KeyCode::Enter)),
        Some(Action::Redraw)
    );
    assert_eq!(child.editor.text, "/reload");
    assert_eq!(child.menu.hint, "Select main to reload settings");
}

#[test]
fn reload_display_applies_padding_and_thinking_and_keeps_draft_and_session() {
    use crate::provider::ThinkingDisplay;
    let mut state = State::default();
    state.editor.restore("unsent draft".into());
    let snap = snapshot(vec![turn("t1", "hi", "hello", Status::Completed)]);
    state.transcript.layout(&snap, 80);

    state.reload_display(5, ThinkingDisplay::Expanded);
    assert_eq!(state.padding, 5);
    assert_eq!(state.thinking_display, ThinkingDisplay::Expanded);
    assert!(state.transcript.thinking);
    assert_eq!(state.editor.text, "unsent draft");
    assert!(state.frame(&snap, 1, "", 80, 20).text().contains("hello"));

    state.reload_display(1, ThinkingDisplay::Hidden);
    assert_eq!(state.padding, 1);
    assert_eq!(state.thinking_display, ThinkingDisplay::Hidden);
    assert!(!state.transcript.thinking);
    assert_eq!(state.editor.text, "unsent draft");
    assert!(state.frame(&snap, 1, "", 80, 20).text().contains("hello"));
}
