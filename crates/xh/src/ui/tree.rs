//! Linear exchanges stay aligned. Only a fork adds a connector and a gutter.
use super::{Line, Tone, ctrl_char, plain_key, sanitize_inline, text_key, truncate_line};
use crate::protocol::Node;
use crossterm::event::{Event, KeyCode, KeyEventKind, MouseButton, MouseEventKind};
use std::collections::HashMap;
use unicode_width::UnicodeWidthStr;

const PAGE_STEP: usize = 10;
const HINTS: [&str; 5] = [
    "↑↓ select   ←→ fold   Enter jump   Esc back",
    "↑↓ select  ←→ fold  Enter  Esc back",
    "↑↓ select  ←→ fold  Enter  Esc",
    "Enter jump  Esc back",
    "Esc back",
];
const SEARCH_HINTS: [&str; 5] = [
    "↑↓ select   ←→ fold   Enter jump   Esc clear",
    "↑↓ select  ←→ fold  Enter  Esc clear",
    "↑↓ select  ←→ fold  Enter  Esc clear",
    "Enter jump  Esc clear",
    "Esc clear",
];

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
    view: usize,
    panel_height: usize,
    origin: Option<(usize, usize)>,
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
                    let summary = node
                        .label
                        .split_once("```")
                        .map(|(text, _)| text.trim())
                        .filter(|text| !text.is_empty())
                        .unwrap_or(&node.label);
                    node.label = super::markdown::Markdown::default().render(summary).text;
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
            view: 0,
            panel_height: 0,
            origin: None,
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
            list.sort_by_key(|&i| {
                let entry = &self.entries[i];
                (entry.node.kind != "thinking", !entry.active)
            });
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
            // Read-only thinking leaves annotate a node; they must not turn a
            // linear exchange into a fork or accumulate indentation.
            let fork = siblings
                .iter()
                .filter(|&&i| self.entries[i].node.kind != "thinking")
                .count()
                > 1;
            for (n, &index) in siblings.iter().enumerate().rev() {
                let last = n + 1 == siblings.len();
                let has_children = !children[index].is_empty();
                let folded = self.entries[index].folded && has_children;
                let thinking = self.entries[index].node.kind == "thinking";
                let mut prefix = gutter.clone();
                if thinking && !fork {
                    prefix.push_str("· ");
                } else if fork {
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
    pub(super) fn row_count(&self) -> usize {
        self.rows.len()
    }
    /// Panel position in terminal cells, set by chat after layout so mouse
    /// clicks can hit visible rows.
    pub(super) fn set_origin(&mut self, top: usize, left: usize) {
        self.origin = Some((top, left));
    }
    fn hit(&self, mouse: &crossterm::event::MouseEvent) -> Option<usize> {
        let (top, left) = self.origin?;
        let row = usize::from(mouse.row).checked_sub(top)?;
        if usize::from(mouse.column) < left || row >= self.panel_height {
            return None;
        }
        let heading = self.panel_height >= 3;
        let blank = heading && self.panel_height >= 4;
        let offset = row.checked_sub(usize::from(heading) + usize::from(blank))?;
        if offset >= self.page {
            return None;
        }
        let at = self.view + offset;
        (at < self.rows.len()).then_some(at)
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
                    MouseEventKind::ScrollUp => {
                        self.selected = self.selected.saturating_sub(1);
                    }
                    MouseEventKind::ScrollDown => {
                        self.selected = (self.selected + 1).min(last);
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        let at = self.hit(&mouse)?;
                        self.selected = at;
                        let node = &self.entries[self.rows[at].index].node;
                        if node.kind == "thinking" {
                            return Some(Outcome::Redraw);
                        }
                        return Some(Outcome::Select(self.seq, node.id.clone()));
                    }
                    _ => return None,
                }
                return Some(Outcome::Redraw);
            }
            _ => return None,
        };
        let plain = plain_key(key);
        match key.code {
            KeyCode::Char(_)
                if ctrl_char(key, 'c') || ctrl_char(key, 'd') || ctrl_char(key, 'x') =>
            {
                return Some(Outcome::Close);
            }
            KeyCode::Esc if plain && self.query.is_empty() => return Some(Outcome::Close),
            KeyCode::Esc if plain => {
                self.query.clear();
                self.search("");
            }
            KeyCode::Char(_) if ctrl_char(key, 'u') => {
                self.query.clear();
                self.search("");
            }
            KeyCode::Char(c) if text_key(key) && !c.is_control() && self.query.len() < 256 => {
                self.search(c.encode_utf8(&mut [0; 4]))
            }
            KeyCode::Backspace | KeyCode::Delete if plain => {
                self.query.pop()?;
                self.search("");
            }
            KeyCode::Up if plain => {
                if self.selected == 0 {
                    return Some(Outcome::Close);
                }
                self.selected -= 1;
            }
            KeyCode::Down if plain => self.selected = (self.selected + 1).min(last),
            KeyCode::PageUp if plain => {
                self.selected = self.selected.saturating_sub(PAGE_STEP);
            }
            KeyCode::PageDown if plain => {
                self.selected = (self.selected + PAGE_STEP).min(last);
            }
            KeyCode::Home if plain => self.selected = 0,
            KeyCode::End if plain => self.selected = last,
            KeyCode::Left | KeyCode::Right if plain => self.branch(key.code == KeyCode::Right),
            KeyCode::Enter if plain => {
                let node = &self.entries[self.rows.get(self.selected)?.index].node;
                if node.kind == "thinking" {
                    return Some(Outcome::Redraw);
                }
                return Some(Outcome::Select(self.seq, node.id.clone()));
            }
            _ => return None,
        }
        Some(Outcome::Redraw)
    }
    pub(super) fn page(&mut self, width: usize, height: usize) -> Vec<Line> {
        if width == 0 || height == 0 {
            self.page = 0;
            self.view = 0;
            self.panel_height = 0;
            return Vec::new();
        }
        let heading = height >= 3;
        let blank = height >= 4;
        let hint = height >= 2;
        self.panel_height = height;
        let mut lines = Vec::with_capacity(height);
        if heading {
            let mut head = Line::new(
                Tone::Bold,
                truncate_line(&format!("Session tree {}", self.rows.len()), width),
            );
            if !self.query.is_empty() && head.width() < width {
                let query = sanitize_inline(&self.query);
                let remaining = width - head.width();
                let suffix = truncate_line(&format!("  / {query}"), remaining);
                head.push(Tone::Muted, &suffix);
            }
            lines.push(head);
            if blank {
                lines.push(Line::default());
            }
        }
        let body =
            height.saturating_sub(usize::from(heading) + usize::from(blank) + usize::from(hint));
        self.page = body;
        let start = self
            .selected
            .saturating_sub(body / 2)
            .min(self.rows.len().saturating_sub(body));
        self.view = start;
        if body > 0 {
            if self.rows.is_empty() {
                let msg = if self.entries.is_empty() {
                    "No messages yet"
                } else {
                    "No matching messages"
                };
                lines.push(Line::new(Tone::Muted, truncate_line(msg, width)));
            }
            for (pos, row) in self.rows.iter().enumerate().skip(start).take(body) {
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
                    "tool" => ("[tool] ", Tone::Accent),
                    "thinking" => ("thinking: ", Tone::Muted),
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
        }
        lines.resize_with(height.saturating_sub(usize::from(hint)), Line::default);
        if hint {
            let variants = if self.query.is_empty() {
                &HINTS
            } else {
                &SEARCH_HINTS
            };
            let hint = variants
                .iter()
                .copied()
                .find(|hint| hint.width() <= width)
                .unwrap_or(variants[variants.len() - 1]);
            lines.push(Line::new(Tone::Muted, truncate_line(hint, width)));
        }
        lines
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
    use crossterm::event::{KeyEvent, KeyModifiers, MouseEvent};

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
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
    fn text(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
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
    fn panel_matches_agents_size_and_small_terminal_layout() {
        let mut tree = graph();
        let lines = tree.page(80, 13);
        assert_eq!(lines.len(), 13);
        assert_eq!(lines[0].text, "Session tree 5");
        assert_eq!(lines[1].text, "");
        let rows = text(&lines[2..]);
        assert!(rows.contains("user: start") && rows.contains("[tool] read"));
        assert_eq!(lines[12].text, HINTS[0]);
        tree.handle(Event::Paste("read".into()));
        let searched = tree.page(80, 13);
        assert!(
            searched[0].text.ends_with("  / read"),
            "{}",
            searched[0].text
        );
        assert_eq!(searched[12].text, SEARCH_HINTS[0]);
        assert_eq!(tree.page(80, 1).len(), 1);
        let short = tree.page(80, 2);
        assert_eq!(short.len(), 2);
        assert!(short[1].text.starts_with("Esc clear") || short[1].text.starts_with('↑'));
        let narrow = tree.page(18, 5);
        assert_eq!(narrow.len(), 5);
        assert!(narrow.iter().all(|line| line.width() <= 18));
        assert!(narrow[4].text.width() <= 18);
        assert!(tree.page(0, 5).is_empty());
        assert!(tree.page(80, 0).is_empty());
    }
    #[test]
    fn panel_scrolls_and_mouse_clicks_select_visible_rows() {
        let mut tree = graph();
        assert_eq!(tree.handle(key(KeyCode::Up)), Some(Outcome::Redraw));
        assert_eq!(tree.handle(key(KeyCode::Up)), Some(Outcome::Redraw));
        assert_eq!(tree.handle(key(KeyCode::Up)), Some(Outcome::Redraw));
        assert_eq!(tree.handle(key(KeyCode::Up)), Some(Outcome::Close));
        assert_eq!(tree.handle(key(KeyCode::Down)), Some(Outcome::Redraw));
        assert_eq!(tree.handle(key(KeyCode::PageDown)), Some(Outcome::Redraw));
        assert_eq!(tree.handle(key(KeyCode::Down)), Some(Outcome::Redraw));
        assert_eq!(tree.handle(key(KeyCode::End)), Some(Outcome::Redraw));
        assert_eq!(tree.handle(key(KeyCode::PageUp)), Some(Outcome::Redraw));
        assert_eq!(tree.handle(key(KeyCode::Home)), Some(Outcome::Redraw));
        assert_eq!(tree.handle(key(KeyCode::Down)), Some(Outcome::Redraw));
        tree.page(80, 13);
        tree.set_origin(10, 2);
        assert_eq!(tree.selected, 1);
        assert_eq!(
            tree.handle(mouse(MouseEventKind::Down(MouseButton::Left), 5, 12)),
            Some(Outcome::Select(12, "start".into()))
        );
        assert_eq!(tree.selected, 0);
        assert_eq!(
            tree.handle(mouse(MouseEventKind::ScrollDown, 5, 12)),
            Some(Outcome::Redraw)
        );
        assert_eq!(tree.selected, 1);
        assert_eq!(
            tree.handle(mouse(MouseEventKind::ScrollUp, 5, 12)),
            Some(Outcome::Redraw)
        );
        assert_eq!(tree.selected, 0);
        assert_eq!(
            tree.handle(mouse(MouseEventKind::Down(MouseButton::Left), 1, 12)),
            None
        );
        assert_eq!(
            tree.handle(mouse(MouseEventKind::Down(MouseButton::Left), 5, 9)),
            None
        );
        assert_eq!(
            tree.handle(mouse(MouseEventKind::Down(MouseButton::Left), 5, 12)),
            Some(Outcome::Select(12, "start".into()))
        );
        tree.page(80, 2);
        tree.set_origin(30, 0);
        assert_eq!(
            tree.handle(mouse(MouseEventKind::Down(MouseButton::Left), 0, 30)),
            Some(Outcome::Select(12, "start".into()))
        );
    }
    #[test]
    fn thinking_node_is_readonly_and_rendered() {
        let nodes = [
            ("start", None, "user"),
            ("thought", Some("start"), "thinking"),
            ("next", Some("start"), "assistant"),
        ];
        let mut tree = Tree::new(
            12,
            nodes
                .into_iter()
                .map(|(id, parent, kind)| Node {
                    id: id.into(),
                    parent: parent.map(str::to_owned),
                    label: if id == "thought" {
                        "consider".into()
                    } else {
                        id.into()
                    },
                    kind: kind.into(),
                })
                .collect(),
            Some("start"),
        );
        let lines = tree.page(80, 10);
        assert!(text(&lines).contains("thinking: consider"));
        tree.set_origin(0, 0);
        assert_eq!(tree.handle(key(KeyCode::Down)), Some(Outcome::Redraw));
        assert_eq!(tree.selected, 1);
        assert_eq!(tree.handle(key(KeyCode::Enter)), Some(Outcome::Redraw));
        assert_eq!(
            tree.handle(mouse(MouseEventKind::Down(MouseButton::Left), 5, 3)),
            Some(Outcome::Redraw)
        );
        assert_eq!(tree.selected, 1);
        assert_eq!(
            tree.handle(mouse(MouseEventKind::Down(MouseButton::Left), 5, 4)),
            Some(Outcome::Select(12, "next".into()))
        );
        assert_eq!(tree.handle(key(KeyCode::Up)), Some(Outcome::Redraw));
        assert_eq!(tree.selected, 1);
        assert_eq!(tree.handle(key(KeyCode::Enter)), Some(Outcome::Redraw));
    }
    #[test]
    fn thinking_leaves_do_not_accumulate_indentation() {
        let nodes = [
            ("start", None, "user"),
            ("t1", Some("start"), "thinking"),
            ("read", Some("start"), "tool"),
            ("t2", Some("read"), "thinking"),
            ("next", Some("read"), "assistant"),
            ("t3", Some("next"), "thinking"),
            ("reply", Some("next"), "assistant"),
        ];
        let tree = Tree::new(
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
        );
        let prefixes: Vec<_> = tree
            .rows
            .iter()
            .map(|row| (tree.entries[row.index].node.id.clone(), row.prefix.clone()))
            .collect();
        assert_eq!(
            prefixes,
            [
                ("start".into(), String::new()),
                ("t1".into(), "· ".into()),
                ("read".into(), String::new()),
                ("t2".into(), "· ".into()),
                ("next".into(), String::new()),
                ("t3".into(), "· ".into()),
                ("reply".into(), String::new()),
            ]
        );
    }
    #[test]
    fn tree_handles_narrow_screens_and_empty_search() {
        let mut tree = graph();
        for _ in 0..2 {
            for width in 1..48 {
                for height in 1..=8 {
                    let lines = tree.page(width, height);
                    assert_eq!(lines.len(), height);
                    assert!(
                        lines.iter().all(|line| line.width() <= width
                            && !line.text.chars().any(char::is_control))
                    );
                }
            }
            tree.handle(Event::Paste("空\x1b[2J".into()));
            assert_eq!(tree.handle(key(KeyCode::Enter)), None);
        }
    }
}
