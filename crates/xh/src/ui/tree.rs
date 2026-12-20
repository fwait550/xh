//! Linear exchanges stay aligned. Only a fork adds a connector and a gutter.
use super::{Frame, Line, Tone, sanitize_inline, truncate_line};
use crate::protocol::Node;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use std::collections::HashMap;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Close,
    Redraw,
    Select(u64, String),
}

#[derive(Debug)]
struct Entry {
    node: Node,
    parent: Option<usize>,
    active: bool,
    folded: bool,
    search: String,
}
#[derive(Debug)]
struct Row {
    index: usize,
    parent: Option<usize>,
    prefix: String,
    children: bool,
}
#[derive(Debug)]
pub(super) struct Tree {
    seq: u64,
    entries: Vec<Entry>,
    rows: Vec<Row>,
    query: String,
    selected: usize,
    page: usize,
}

impl Tree {
    pub(super) fn new(seq: u64, nodes: Vec<Node>, active: Option<&str>) -> Self {
        // The store emits every parent before its children, even across branches.
        let mut ids = HashMap::new();
        let mut entries: Vec<_> = nodes
            .into_iter()
            .enumerate()
            .map(|(index, mut node)| {
                let parent = node.parent.as_ref().and_then(|id| ids.get(id)).copied();
                ids.insert(node.id.clone(), index);
                let search = format!("{} {}", node.kind, node.label).to_lowercase();
                if node.kind == "assistant" {
                    let mut line = Line::default();
                    let summary = node
                        .label
                        .split_once("```")
                        .map(|(text, _)| text.trim())
                        .filter(|text| !text.is_empty())
                        .unwrap_or(&node.label);
                    super::markdown::Markdown::default().push(&mut line, summary, usize::MAX);
                    node.label = line.text;
                }
                Entry {
                    node,
                    parent,
                    active: false,
                    folded: false,
                    search,
                }
            })
            .collect();
        let selected = active.and_then(|id| ids.get(id)).copied();
        let mut cursor = selected;
        while let Some(index) = cursor {
            entries[index].active = true;
            cursor = entries[index].parent;
        }
        let mut tree = Self {
            seq,
            entries,
            rows: vec![],
            query: String::new(),
            selected: 0,
            page: 1,
        };
        tree.rebuild(selected);
        tree
    }

    fn rebuild(&mut self, focus: Option<usize>) {
        let query = self.query.to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        let root = self.entries.len();
        let mut visible = vec![root; root];
        let mut children = vec![Vec::new(); root + 1];
        for (i, entry) in self.entries.iter().enumerate() {
            let parent = entry.parent.map_or(root, |p| visible[p]);
            if terms.iter().all(|term| entry.search.contains(term)) {
                visible[i] = i;
                children[parent].push(i);
            } else {
                visible[i] = parent;
            }
        }
        for list in children.iter_mut().filter(|list| list.len() > 1) {
            if let Some(pos) = list.iter().position(|&i| self.entries[i].active) {
                list[..=pos].rotate_right(1);
            }
        }
        self.rows.clear();
        let mut stack = vec![(root, String::new(), None)];
        while let Some((parent, gutter, parent_row)) = stack.pop() {
            if let Some(row) = parent_row {
                self.rows.push(row);
                if self.entries[parent].folded {
                    continue;
                }
            }
            let siblings = &children[parent];
            let fork = siblings.len() > 1;
            for (n, &index) in siblings.iter().enumerate().rev() {
                let last = n + 1 == siblings.len();
                let has_children = !children[index].is_empty();
                let folded = self.entries[index].folded && has_children;
                let mut prefix = gutter.clone();
                if fork {
                    prefix.push(if last { '└' } else { '├' });
                    prefix.push_str(if folded {
                        "⊞ "
                    } else if has_children {
                        "⊟ "
                    } else {
                        "─ "
                    });
                } else if folded {
                    prefix.push_str("⊞ ");
                }
                let mut next = gutter.clone();
                if fork {
                    next.push_str(if last { "   " } else { "│  " });
                }
                // Bound indentation even for a deeply branched history.
                if next.len() > 120 {
                    next.drain(..if next.starts_with('│') { 5 } else { 3 });
                }
                stack.push((
                    index,
                    next,
                    Some(Row {
                        index,
                        parent: (parent != root).then_some(parent),
                        prefix,
                        children: has_children,
                    }),
                ));
            }
        }
        self.selected = focus
            .and_then(|i| self.rows.iter().position(|row| row.index == visible[i]))
            .unwrap_or_else(|| self.rows.len().saturating_sub(1));
    }
    fn search(&mut self, text: &str) {
        let focus = self.rows.get(self.selected).map(|r| r.index);
        self.query.push_str(text);
        self.query.truncate(self.query.floor_char_boundary(256));
        for entry in &mut self.entries {
            entry.folded = false;
        }
        self.rebuild(focus);
    }
    fn branch(&mut self, right: bool) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        let index = row.index;
        if row.children && self.entries[index].folded == right {
            self.entries[index].folded = !right;
            self.rebuild(Some(index));
        } else if right && row.children {
            self.selected += 1;
        } else if !right
            && let Some(parent) = row.parent
            && let Some(pos) = self.rows.iter().position(|r| r.index == parent)
        {
            self.selected = pos;
        }
    }
    pub(super) fn handle(&mut self, event: Event) -> Option<Outcome> {
        let last = self.rows.len().saturating_sub(1);
        let key = match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => k,
            Event::Resize(..) => return Some(Outcome::Redraw),
            Event::Paste(text) => {
                self.search(&sanitize_inline(&text));
                return Some(Outcome::Redraw);
            }
            Event::Mouse(mouse) => {
                match mouse.kind {
                    MouseEventKind::ScrollUp => self.selected = self.selected.saturating_sub(1),
                    MouseEventKind::ScrollDown => self.selected = (self.selected + 1).min(last),
                    _ => return None,
                }
                return Some(Outcome::Redraw);
            }
            _ => return None,
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c' | 'd') if ctrl => return Some(Outcome::Close),
            KeyCode::Esc if self.query.is_empty() => return Some(Outcome::Close),
            KeyCode::Esc | KeyCode::Char('u') if ctrl || key.code == KeyCode::Esc => {
                self.query.clear();
                self.search("");
            }
            KeyCode::Char(c) if !ctrl && !c.is_control() => self.search(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace => {
                self.query.pop()?;
                self.search("");
            }
            KeyCode::Up => self.selected = self.selected.checked_sub(1).unwrap_or(last),
            KeyCode::Down => {
                self.selected = if self.selected == last {
                    0
                } else {
                    self.selected + 1
                }
            }
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(self.page),
            KeyCode::PageDown => self.selected = (self.selected + self.page).min(last),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = last,
            KeyCode::Left | KeyCode::Right => self.branch(key.code == KeyCode::Right),
            KeyCode::Enter => {
                let node = &self.entries[self.rows.get(self.selected)?.index].node;
                return Some(Outcome::Select(self.seq, node.id.clone()));
            }
            _ => return None,
        }
        Some(Outcome::Redraw)
    }
    pub(super) fn frame(&mut self, width: usize, height: usize) -> Frame {
        let (width, height) = (width.max(1), height.max(1));
        let mut lines = Vec::with_capacity(height);
        if height >= 2 {
            let mut head = Line::new(Tone::Bold, truncate_line("  Session tree", width));
            head.right(
                Tone::Muted,
                &format!(
                    "  {} / {}",
                    (self.selected + 1).min(self.rows.len()),
                    self.rows.len()
                ),
                width.saturating_sub(1),
            );
            lines.push(head);
        }
        if height >= 4 {
            let mut search = Line::new(Tone::Accent, truncate_line("  / ", width));
            if self.query.is_empty() {
                push(
                    &mut search,
                    width,
                    Tone::Muted,
                    "Search messages and tools…",
                );
            } else {
                push(&mut search, width, Tone::Text, &self.query);
            }
            lines.push(search);
        }
        let footer = height >= 3;
        self.page = height - lines.len() - usize::from(footer);
        let start = self
            .selected
            .saturating_sub(self.page / 2)
            .min(self.rows.len().saturating_sub(self.page));
        if self.rows.is_empty() {
            let msg = if self.entries.is_empty() {
                "  No messages yet"
            } else {
                "  No matches"
            };
            lines.push(Line::new(Tone::Muted, truncate_line(msg, width)));
        }
        for (pos, row) in self.rows.iter().enumerate().skip(start).take(self.page) {
            let entry = &self.entries[row.index];
            let selected = pos == self.selected;
            let tone = |t| if selected { Tone::SelectedText } else { t };
            let marker = if selected { "› " } else { "  " };
            let mut line = Line::new(tone(Tone::Text), truncate_line(marker, width));
            let prefix_chars = row
                .prefix
                .chars()
                .count()
                .saturating_sub(width.saturating_sub(24));
            push(
                &mut line,
                width,
                tone(Tone::Rule),
                &row.prefix.chars().skip(prefix_chars).collect::<String>(),
            );
            if entry.active {
                push(&mut line, width, tone(Tone::Accent), "• ");
            }
            let (label, color) = match entry.node.kind.as_str() {
                "user" => ("user: ", Tone::Accent),
                "tool" => ("[tool] ", Tone::Violet),
                _ => ("assistant: ", Tone::Success),
            };
            push(&mut line, width, tone(color), label);
            push(
                &mut line,
                width,
                tone(Tone::Text),
                &sanitize_inline(&entry.node.label),
            );
            if selected {
                line.fill(Tone::Selected, width);
            }
            lines.push(line);
        }
        lines.resize_with(height - usize::from(footer), Line::default);
        if footer {
            lines.push(Line::new(
                Tone::Muted,
                truncate_line(
                    "  ↑↓ select   ←→ fold or expand   Enter continue   Esc back",
                    width,
                ),
            ));
        }
        Frame {
            lines,
            spinner: None,
            cursor: None,
        }
    }
}
fn push(line: &mut Line, width: usize, tone: Tone, text: &str) {
    line.push(
        tone,
        &truncate_line(text, width.saturating_sub(line.width())),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    fn graph() -> Tree {
        let nodes = [
            ("start", None, "user"),
            ("read", Some("start"), "tool"),
            ("old", Some("read"), "assistant"),
            ("new", Some("read"), "user"),
            ("reply", Some("new"), "assistant"),
        ];
        Tree::new(
            12,
            nodes
                .into_iter()
                .map(|(id, parent, kind)| Node {
                    id: id.into(),
                    parent: parent.map(str::to_owned),
                    label: id.into(),
                    kind: kind.into(),
                })
                .collect(),
            Some("reply"),
        )
    }
    #[test]
    fn active_branch_first_and_only_forks_increase_indent() {
        let mut tree = graph();
        assert_eq!(
            tree.rows.iter().map(|row| row.index).collect::<Vec<_>>(),
            [0, 1, 3, 4, 2]
        );
        assert_eq!(
            tree.rows
                .iter()
                .map(|row| row.prefix.as_str())
                .collect::<Vec<_>>(),
            ["", "", "├⊟ ", "│  ", "└─ "]
        );
        tree.handle(key(KeyCode::Left));
        tree.handle(key(KeyCode::Left));
        assert_eq!(tree.rows.len(), 4);
        assert!(tree.rows[2].prefix.contains('⊞'));
        tree.handle(key(KeyCode::Right));
        assert_eq!(tree.rows.len(), 5);
        tree.handle(key(KeyCode::Up));
        assert_eq!(
            tree.handle(key(KeyCode::Enter)),
            Some(Outcome::Select(12, "read".into()))
        );
        tree.handle(Event::Paste("tool read".into()));
        assert_eq!(tree.rows.len(), 1);
        assert_eq!(tree.handle(key(KeyCode::Esc)), Some(Outcome::Redraw));
        assert_eq!(tree.handle(key(KeyCode::Esc)), Some(Outcome::Close));
    }
    #[test]
    fn tree_handles_narrow_screens_and_empty_search() {
        let mut tree = graph();
        for _ in 0..2 {
            for width in 1..48 {
                for height in 1..=8 {
                    let frame = tree.frame(width, height);
                    assert_eq!(frame.lines.len(), height);
                    assert!(
                        frame.lines.iter().all(|line| line.width() <= width
                            && !line.text.chars().any(char::is_control))
                    );
                }
            }
            tree.handle(Event::Paste("空\x1b[2J".into()));
            assert_eq!(tree.handle(key(KeyCode::Enter)), None);
        }
    }
}
