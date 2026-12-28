//! Keyboard, mouse, paste, attachment, prompt-history, and scroll dispatch for `State`.
use super::{
    Action, EXIT_CONFIRMATION, Editor, PromptHistory, SCROLL_STEP, State, agents, auth, ctrl_char,
    draft_rows, is_draft_command, plain_ctrl_c, plain_key, sanitize_input, terminal_size, text_key,
    tree, usage,
};
use crate::protocol::{ImageData, MAX_IMAGES, MAX_PROMPT_BYTES, Snapshot, image_label};
use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};

impl State {
    pub(super) fn input(&mut self, event: Event, main: &Snapshot) -> Option<Action> {
        if self.pictures.is_open() {
            match event {
                Event::Resize(..) => return Some(Action::Redraw),
                Event::Key(key)
                    if key.kind == KeyEventKind::Press
                        && (plain_ctrl_c(key) || key.code == KeyCode::Esc) => {}
                Event::Mouse(mouse)
                    if mouse.kind == MouseEventKind::Down(crossterm::event::MouseButton::Left) => {}
                _ => return None,
            }
            self.pictures.close();
            return Some(Action::Redraw);
        }
        if self.auth.is_some() {
            if let Event::Key(key) = &event
                && ctrl_char(*key, 'd')
            {
                if key.kind != KeyEventKind::Press {
                    return None;
                }
                self.auth = None;
                return Some(Action::Detach);
            }
            return match self.auth.as_mut().unwrap().handle(event) {
                None => None,
                Some(auth::Outcome::Redraw) => Some(Action::Redraw),
                Some(auth::Outcome::Close) => {
                    self.auth = None;
                    Some(Action::Redraw)
                }
                Some(auth::Outcome::Command(cmd)) => {
                    if matches!(
                        cmd,
                        auth::AuthCommand::Cancel { .. } | auth::AuthCommand::Logout { .. }
                    ) {
                        self.auth = None;
                    }
                    Some(Action::Auth(cmd))
                }
            };
        }
        if self.usage.is_some() {
            if let Event::Key(key) = &event
                && ctrl_char(*key, 'd')
            {
                if key.kind != KeyEventKind::Press {
                    return None;
                }
                self.usage = None;
                return Some(Action::Detach);
            }
            return match self.usage.as_mut().unwrap().handle(event) {
                None => None,
                Some(usage::Outcome::Redraw) => Some(Action::Redraw),
                Some(usage::Outcome::Close) => {
                    self.usage = None;
                    Some(Action::Redraw)
                }
                Some(usage::Outcome::Refresh(provider)) => Some(Action::Usage(provider)),
            };
        }
        if self.tree.is_some() {
            if let Event::Key(key) = &event
                && ctrl_char(*key, 'd')
            {
                if key.kind != KeyEventKind::Press {
                    return None;
                }
                self.tree = None;
                return Some(Action::Detach);
            }
            return match self.tree.as_mut().unwrap().handle(event) {
                None => None,
                Some(tree::Outcome::Redraw) => Some(Action::Redraw),
                Some(tree::Outcome::Close) => {
                    self.tree = None;
                    Some(Action::Redraw)
                }
                Some(tree::Outcome::Select(seq, target)) => {
                    self.tree = None;
                    Some(Action::Navigate(seq, target))
                }
            };
        }
        if let Event::Key(key) = &event
            && plain_ctrl_c(*key)
            && !self.queue.is_open()
            && !self.switcher.is_open()
        {
            if key.kind != KeyEventKind::Press {
                return None;
            }
            self.last_escape = None;
            self.menu.reset();
            self.show_status = false;
            if !self.editor.text.is_empty() || !self.images.is_empty() {
                return Some(self.clear_draft());
            }
            let now = std::time::Instant::now();
            if self.exit_until.is_some_and(|end| now < end) {
                return Some(Action::Detach);
            }
            self.exit_until = Some(now + EXIT_CONFIRMATION);
            return Some(Action::Redraw);
        }
        let dismiss_exit = match &event {
            Event::Key(key) => key.kind != KeyEventKind::Release,
            Event::Paste(_) | Event::Mouse(_) | Event::FocusLost => true,
            _ => false,
        } && self.exit_until.take().is_some();
        let action = match event {
            Event::Key(key) => self.handle_key(key, main),
            Event::Paste(_) | Event::Mouse(_) if self.queue.is_open() => None,
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::Down(crossterm::event::MouseButton::Left)
                    if !self.switcher.is_open() =>
                {
                    let (column, row) = (usize::from(mouse.column), usize::from(mouse.row));
                    if self
                        .jump_hit
                        .as_ref()
                        .is_some_and(|(y, cols)| *y == row && cols.contains(&column))
                    {
                        return self.scroll_down(usize::MAX);
                    }
                    let view = if self.focus.is_some() {
                        &mut self.child_view
                    } else {
                        &mut self.transcript
                    };
                    view.click(column, row).then_some(Action::Redraw)
                }
                MouseEventKind::ScrollUp => self.scroll_up(SCROLL_STEP),
                MouseEventKind::ScrollDown => self.scroll_down(SCROLL_STEP),
                _ => None,
            },
            Event::Paste(text) => {
                self.last_escape = None;
                self.switcher.close();
                self.menu.reset();
                let trimmed = text.trim();
                if trimmed
                    .get(..11)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:image/"))
                {
                    if self.focus.is_some() {
                        return Some(self.hint("Images are not supported in agent view"));
                    }
                    return Some(Action::PasteImage(crate::clipboard::Source::DataUrl(text)));
                }
                if self.editor.paste_text(&text) {
                    self.show_status = false;
                    Some(Action::Redraw)
                } else {
                    None
                }
            }
            Event::Resize(_, _) => Some(Action::Redraw),
            _ => None,
        };
        action.or_else(|| dismiss_exit.then_some(Action::Redraw))
    }

    fn clear_draft(&mut self) -> Action {
        self.show_status = false;
        self.exit_until = None;
        self.editor.clear();
        self.images.clear();
        Action::Redraw
    }

    fn browse_prompts(&mut self, main: &Snapshot, down: bool) -> Option<Action> {
        let snapshot = if self.focus.is_some() {
            self.child.as_ref()
        } else {
            Some(main)
        };
        let mut prompts = snapshot
            .into_iter()
            .flat_map(|s| &s.turns)
            .flat_map(|turn| {
                std::iter::once((&turn.id, &turn.prompt))
                    .chain(turn.guidance.iter().map(|g| (&g.id, &g.prompt)))
            })
            .filter(|(_, text)| {
                // Completed attachments have no recoverable image bytes.
                !text.trim().is_empty()
                    && !text.contains("[Image #")
                    && text.len() <= MAX_PROMPT_BYTES
            });
        let current = self.editor.history.as_ref().map(|h| &h.id);
        let target = if down {
            current.and_then(|id| {
                prompts
                    .find(|(key, _)| *key == id)
                    .and_then(|_| prompts.next())
            })
        } else {
            prompts.take_while(|(id, _)| Some(*id) != current).last()
        };
        if let Some((id, text)) = target {
            let text = sanitize_input(text);
            if text.len() > MAX_PROMPT_BYTES {
                return None;
            }
            let mut history = self.editor.history.take().unwrap_or_else(|| {
                Box::new(PromptHistory {
                    id: String::new(),
                    draft: std::mem::take(&mut self.editor),
                    images: std::mem::take(&mut self.images),
                })
            });
            history.id.clone_from(id);
            self.editor = Editor {
                text,
                history: Some(history),
                ..Editor::default()
            };
            self.menu.reset();
            return Some(Action::Redraw);
        }
        if !down {
            return None;
        }
        self.restore_history_draft();
        Some(self.open_agents())
    }

    fn restore_history_draft(&mut self) -> bool {
        let Some(history) = self.editor.history.take() else {
            return false;
        };
        self.editor = history.draft;
        self.images = history.images;
        self.menu.reset();
        true
    }

    fn vertical_key(&mut self, main: &Snapshot, down: bool) -> Option<Action> {
        let width = terminal_size().0;
        let width = width - 2 * self.horizontal_padding(width);
        let previous = self.editor.cursor;
        let moved = if down {
            self.editor.move_down(width)
        } else {
            self.editor.move_up(width)
        };
        if !moved {
            let (rows, row, _) = draft_rows(&self.editor.text, previous, width);
            let start = rows[row].start;
            if previous == start {
                return self.browse_prompts(main, down);
            }
            self.editor.cursor = start;
            self.editor.preferred_visual_col = None;
        }
        for index in 0..self.images.len() {
            let label = image_label(index);
            if let Some(start) = self.editor.text.find(&label) {
                let end = start + label.len();
                if start < self.editor.cursor && self.editor.cursor < end {
                    // Jump across an attachment as a unit, just like Left/Right.
                    self.editor.cursor = if down && moved { end } else { start };
                    self.editor
                        .preferred_visual_col
                        .get_or_insert_with(|| draft_rows(&self.editor.text, previous, width).2);
                    break;
                }
            }
        }
        self.editor.snap_cursor_out_of_pasted(
            down && moved,
            draft_rows(&self.editor.text, previous, width).2,
        );
        Some(Action::Redraw)
    }

    fn handle_key(&mut self, key: KeyEvent, main: &Snapshot) -> Option<Action> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let last_escape = self.last_escape.take();
        if self.queue.is_open() {
            if ctrl_char(key, 'd') {
                return Some(Action::Detach);
            }
            return Some(self.queue.key(key));
        }
        if self.switcher.is_open() {
            if ctrl_char(key, 'd') {
                return Some(Action::Detach);
            }
            self.switcher.key(key, &self.roster);
            self.change_focus();
            return Some(Action::Redraw);
        }
        if ctrl_char(key, 'x') {
            return Some(self.open_agents());
        }
        if self.show_status && key.code == KeyCode::Esc && plain_key(key) {
            self.show_status = false;
            return Some(Action::Redraw);
        }
        let ctrl = key.modifiers == KeyModifiers::CONTROL;
        let alt = key.modifiers == KeyModifiers::ALT;
        // Resolve newlines before slash completion, submission and live steering.
        if matches!(key.code, KeyCode::Enter | KeyCode::Char('\r' | '\n'))
            && key.modifiers == KeyModifiers::SHIFT
            || ctrl_char(key, 'j')
            || key.code == KeyCode::Char('\n') && plain_key(key)
        {
            self.show_status = false;
            self.menu.reset();
            return self.editor.insert_text("\n").then_some(Action::Redraw);
        }
        if alt {
            match key.code {
                KeyCode::Up if self.focus.is_none() => {
                    return Some(match self.queue.latest() {
                        Some(id) => Action::Recall(id),
                        None => self.hint("No queued messages"),
                    });
                }
                KeyCode::Enter | KeyCode::Char('\r' | '\n') => {
                    return self.submit().map(|action| match action {
                        Action::Submit(text) => Action::Enqueue(text),
                        Action::SubmitAgent { agent, prompt } => {
                            Action::EnqueueAgent { agent, prompt }
                        }
                        Action::SubmitWithImages { prompt, images } => {
                            Action::EnqueueWithImages { prompt, images }
                        }
                        other => other,
                    });
                }
                _ => (),
            }
        }
        match key.code {
            KeyCode::BackTab if key.modifiers == KeyModifiers::SHIFT => {
                return Some(self.next_level());
            }
            KeyCode::Tab if key.modifiers == KeyModifiers::SHIFT => {
                return Some(self.next_level());
            }
            KeyCode::Tab if plain_key(key) => return self.accept_menu(false),
            KeyCode::Up if plain_key(key) && self.move_menu(false) => return Some(Action::Redraw),
            KeyCode::Down if plain_key(key) && self.move_menu(true) => return Some(Action::Redraw),
            KeyCode::Esc => {
                if key.kind != KeyEventKind::Press || !key.modifiers.is_empty() {
                    return None;
                }
                let active = self.compaction.is_active()
                    || match &self.focus {
                        Some(name) => self
                            .roster
                            .iter()
                            .any(|agent| agent.name == *name && agent.running),
                        None => main.running().is_some(),
                    };
                if self.dismiss_menu(active) || self.restore_history_draft() {
                    return Some(Action::Redraw);
                }
                if active {
                    self.menu.hint.clear();
                    return Some(self.cancel_action());
                }
                if self.focus.is_some() || !self.editor.text.is_empty() {
                    return None;
                }
                if last_escape
                    .is_some_and(|time| time.elapsed() < std::time::Duration::from_millis(500))
                {
                    return Some(Action::Tree);
                }
                self.last_escape = Some(std::time::Instant::now());
                return None;
            }
            KeyCode::Enter if plain_key(key) => {
                if let Some(action) = self.accept_menu(true) {
                    return Some(action);
                }
            }
            KeyCode::Char(_) if text_key(key) => self.menu.reset(),
            KeyCode::Backspace | KeyCode::Delete if plain_key(key) => self.menu.reset(),
            _ => (),
        }
        if ctrl {
            match key.code {
                KeyCode::End => return self.scroll_down(usize::MAX),
                KeyCode::Char('t') => return Some(self.toggle_detail(true)),
                KeyCode::Char('o') => return Some(self.toggle_detail(false)),
                KeyCode::Char('p') => return Some(self.next_model()),
                KeyCode::Char('d') => return Some(Action::Detach),
                KeyCode::Char('u') => {
                    return Some(self.clear_draft());
                }
                KeyCode::Char('a') => {
                    return self.editor.move_home().then_some(Action::Redraw);
                }
                KeyCode::Char('e') => {
                    return self.editor.move_end().then_some(Action::Redraw);
                }
                _ => {}
            }
        }
        if let KeyCode::Char(c) = key.code
            && text_key(key)
            && !c.is_control()
        {
            self.show_status = false;
            return self.editor.insert_char(c).then_some(Action::Redraw);
        }
        if !plain_key(key) {
            return None;
        }
        match key.code {
            KeyCode::Enter => self.submit(),
            KeyCode::Char('\r') => self.submit(),
            KeyCode::Backspace | KeyCode::Delete | KeyCode::Left | KeyCode::Right
                if self.image_key(key.code) =>
            {
                Some(Action::Redraw)
            }
            KeyCode::Backspace => self.editor.backspace().then_some(Action::Redraw),
            KeyCode::Delete => self.editor.delete().then_some(Action::Redraw),
            KeyCode::Left => self.editor.move_left().then_some(Action::Redraw),
            KeyCode::Right => self.editor.move_right().then_some(Action::Redraw),
            KeyCode::Home => self.editor.move_home().then_some(Action::Redraw),
            KeyCode::End => self.editor.move_end().then_some(Action::Redraw),
            KeyCode::Up => self.vertical_key(main, false),
            KeyCode::Down => self.vertical_key(main, true),
            KeyCode::PageUp => {
                let page = self.page.max(1);
                match self.scroll_up(page) {
                    Some(action) => Some(action),
                    None => {
                        if self.focus.is_some() {
                            if self.child_has_older
                                && !self.child_want_older
                                && self.child.as_ref().is_some_and(|c| !c.turns.is_empty())
                            {
                                self.child_want_older = true;
                                Some(Action::Redraw)
                            } else {
                                None
                            }
                        } else if self.has_older && !self.want_older && !main.turns.is_empty() {
                            self.want_older = true;
                            Some(Action::Redraw)
                        } else {
                            None
                        }
                    }
                }
            }
            KeyCode::PageDown => {
                let page = self.page.max(1);
                self.scroll_down(page)
            }
            _ => None,
        }
    }

    fn cancel_action(&mut self) -> Action {
        if self.compaction.is_active() {
            return Action::Cancel;
        }
        if self.focus_archived() {
            return self.hint(agents::ARCHIVED_READ_ONLY);
        }
        self.focus.as_ref().map_or(Action::Cancel, |name| {
            Action::Agents(crate::protocol::AgentOp::Stop(name.clone()))
        })
    }

    pub(super) fn add_image(
        &mut self,
        image: ImageData,
        thumbnail: Option<crate::raster::Raster>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.focus.is_none(),
            "Images are not supported in agent view"
        );
        anyhow::ensure!(
            self.images.len() < MAX_IMAGES,
            "Too many images (limit {MAX_IMAGES})"
        );
        let label = image_label(self.images.len());
        anyhow::ensure!(
            !self.editor.expanded_text().contains(&label),
            "Remove the duplicate {label} before attaching"
        );
        anyhow::ensure!(
            self.editor.expanded_len() + label.len() <= MAX_PROMPT_BYTES,
            "No room for the image placeholder"
        );
        self.editor.insert_text(&label);
        if self.editor.thumbnails.len() == self.images.len() {
            self.editor.thumbnails.push(thumbnail);
        }
        self.images.push(image);
        self.show_status = false;
        self.menu.reset();
        Ok(())
    }

    // Each attachment moves and deletes as one editor token. Ordinary text
    // that happens to look like a label has no effect without an attachment.
    fn image_key(&mut self, key: KeyCode) -> bool {
        let before = matches!(key, KeyCode::Backspace | KeyCode::Left);
        let cursor = self.editor.cursor;
        for i in 0..self.images.len() {
            let label = image_label(i);
            let Some(start) = self.editor.text.find(&label) else {
                continue;
            };
            let end = start + label.len();
            if cursor != if before { end } else { start } {
                continue;
            }
            if matches!(key, KeyCode::Left | KeyCode::Right) {
                self.editor.preferred_visual_col = None;
                self.editor.cursor = if before { start } else { end };
                return true;
            }
            self.editor.replace_text_range(start..end, "");
            self.editor.cursor = start;
            self.editor.preferred_visual_col = None;
            self.editor.limit_hit = false;
            self.images.remove(i);
            if i < self.editor.thumbnails.len() {
                self.editor.thumbnails.remove(i);
            }
            for slot in i..self.images.len() {
                let from = image_label(slot + 1);
                let to = image_label(slot);
                let mut search_from = 0;
                while let Some(rel) = self.editor.text[search_from..].find(&from) {
                    let pos = search_from + rel;
                    self.editor.replace_text_range(pos..pos + from.len(), &to);
                    if self.editor.cursor > pos {
                        self.editor.cursor = self.editor.cursor - from.len() + to.len();
                    }
                    search_from = pos + to.len();
                }
            }
            return true;
        }
        false
    }

    pub(super) fn submit(&mut self) -> Option<Action> {
        if !self.images.is_empty() {
            if self.focus_archived() {
                return Some(self.hint(agents::ARCHIVED_READ_ONLY));
            }
            let expanded = self.editor.expanded_text();
            if is_draft_command(&expanded) {
                return Some(self.hint("Drafts are text-only · remove images"));
            }
            if !(0..self.images.len()).all(|i| expanded.matches(&image_label(i)).count() == 1) {
                return Some(self.hint("Missing or duplicate image placeholder · Ctrl+U to clear"));
            }
            return Some(Action::SubmitWithImages {
                prompt: self.editor.take(),
                images: std::mem::take(&mut self.images),
            });
        }
        match self.editor.submit()? {
            Action::Cancel => Some(self.cancel_action()),
            Action::Submit(text) if text.trim_start().starts_with('/') => {
                self.menu.reset();
                Some(self.slash(text))
            }
            Action::Submit(text) if self.focus.is_some() => {
                if self.focus_archived() {
                    self.editor.restore(text);
                    return Some(self.hint(agents::ARCHIVED_READ_ONLY));
                }
                Some(Action::SubmitAgent {
                    agent: self.focus.clone().unwrap(),
                    prompt: text,
                })
            }
            action => Some(action),
        }
    }

    pub(super) fn scroll_up(&mut self, amount: usize) -> Option<Action> {
        if self.max_scroll == 0 {
            return None;
        }
        let next = self.scroll_back.saturating_add(amount).min(self.max_scroll);
        if next == self.scroll_back {
            None
        } else {
            self.scroll_back = next;
            Some(Action::Redraw)
        }
    }

    pub(super) fn scroll_down(&mut self, amount: usize) -> Option<Action> {
        let next = self.scroll_back.saturating_sub(amount);
        if next == self.scroll_back {
            None
        } else {
            self.scroll_back = next;
            Some(Action::Redraw)
        }
    }
}
