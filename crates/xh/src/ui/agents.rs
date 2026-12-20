//! Agent list opened by Ctrl+X, Down on an empty composer, and `/agents`.
//! Pure UI over live `AgentInfo` rows: `selected()` is the agent to show
//! (`None` is main) and `page()` is the open list. Up/Down preview, Up on
//! the first row closes, Enter keeps, Ctrl+X/Ctrl+C/Esc return to origin,
//! Esc clears a search first, and `close()` keeps the selection.
use super::{Line, Tone, sanitize_inline, truncate_line};
use crate::protocol::AgentInfo;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use unicode_width::UnicodeWidthStr;
fn alive(t: &Option<String>, all: &[AgentInfo]) -> bool {
    t.is_none() || all.iter().any(|a| t.as_ref() == Some(&a.name))
}
#[derive(Clone, Debug, Default)]
pub(super) struct Agents {
    open: bool,
    current: Option<String>,
    origin: Option<Option<String>>,
    query: String,
}
impl Agents {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }
    pub(super) fn selected(&self) -> Option<String> {
        self.current.clone()
    }
    pub(super) fn open(&mut self, all: &[AgentInfo], current: Option<&str>) {
        self.open = true;
        self.query.clear();
        self.current = current.map(str::to_owned);
        self.origin = Some(self.current.clone());
        self.refresh(all);
    }
    pub(super) fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.origin = None;
    }
    /// Keeps the highlight on its agent while rows change; a vanished
    /// highlight falls back to the first row, or main when search hides all.
    pub(super) fn refresh(&mut self, all: &[AgentInfo]) {
        self.origin = self.origin.take().filter(|origin| alive(origin, all));
        let rows = self.rows(all);
        if !alive(&self.current, all) || (!rows.is_empty() && self.position(&rows).is_none()) {
            self.current = rows.first().copied().flatten().map(|a| a.name.clone());
        }
    }
    pub(super) fn key(&mut self, key: KeyEvent, all: &[AgentInfo]) -> bool {
        if !self.open || key.kind == KeyEventKind::Release {
            return false;
        }
        self.refresh(all);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Up | KeyCode::Down if !ctrl && !alt => {
                self.step(key.code == KeyCode::Down, all)
            }
            KeyCode::Enter if !ctrl && !alt => self.close(),
            KeyCode::Esc if self.query.is_empty() => self.back(all),
            KeyCode::Esc => self.edit(all, String::clear),
            KeyCode::Char('x' | 'X' | 'c' | 'C') if ctrl && !alt => self.back(all),
            KeyCode::Char('u' | 'U') if ctrl && !alt => self.edit(all, String::clear),
            KeyCode::Backspace | KeyCode::Delete if !ctrl && !alt => self.edit(all, String::pop),
            KeyCode::Char(c) if !ctrl && !alt && !c.is_control() && self.query.len() < 256 => {
                self.edit(all, |q| q.push(c))
            }
            _ => {}
        }
        true
    }
    fn edit<T>(&mut self, all: &[AgentInfo], change: impl FnOnce(&mut String) -> T) {
        change(&mut self.query);
        self.refresh(all);
    }
    fn step(&mut self, down: bool, all: &[AgentInfo]) {
        let rows = self.rows(all);
        let Some(at) = self.position(&rows) else {
            return;
        };
        if !down && at == 0 {
            return self.close();
        }
        let to = if down { at + 1 } else { at - 1 }.min(rows.len() - 1);
        self.current = rows[to].map(|a| a.name.clone());
    }
    fn back(&mut self, all: &[AgentInfo]) {
        let origin = self.origin.take().filter(|origin| alive(origin, all));
        self.close();
        self.current = origin.unwrap_or(self.current.take());
    }
    fn rows<'a>(&self, all: &'a [AgentInfo]) -> Vec<Option<&'a AgentInfo>> {
        let q = self.query.to_lowercase();
        let hit = |s: &str| q.is_empty() || s.to_lowercase().contains(&q);
        std::iter::once(None)
            .chain(all.iter().map(Some))
            .filter(|r| r.map_or_else(|| hit("main"), |a| hit(&a.name) || hit(&a.profile)))
            .collect()
    }
    fn position(&self, rows: &[Option<&AgentInfo>]) -> Option<usize> {
        let name = self.current.as_deref();
        rows.iter()
            .position(|r| r.map_or(name.is_none(), |a| name == Some(a.name.as_str())))
    }
    pub(super) fn page(&mut self, all: &[AgentInfo], width: usize, height: usize) -> Vec<Line> {
        if !self.open || width == 0 || height == 0 {
            return Vec::new();
        }
        self.refresh(all);
        let rows = self.rows(all);
        let (head, hint) = (height >= 3, height >= 2);
        let body = height - usize::from(head) - usize::from(hint);
        let mut lines = Vec::with_capacity(height);
        if head {
            let q = self.query.as_str();
            let q = if q.is_empty() { "Search…" } else { q };
            let title = format!(" Agents {}  / {q}", rows.len());
            let title = truncate_line(&title, width);
            lines.push(Line::new(Tone::Bold, title));
        }
        let sel = self.position(&rows);
        let max = rows.len().saturating_sub(body);
        let start = sel.map_or(0, |at| at.saturating_sub(body / 2).min(max));
        if rows.is_empty() {
            let msg = truncate_line("  No matching agents", width);
            lines.push(Line::new(Tone::Muted, msg));
        }
        for (at, r) in rows.iter().enumerate().skip(start).take(body) {
            let text = row_line(*r, Some(at) == sel, at + 1 == rows.len(), width);
            lines.push(text);
        }
        if hint {
            let tail = ["back", "clear"][usize::from(!self.query.is_empty())];
            let text = format!(" ↑↓ preview  Enter  Esc {tail}");
            lines.push(Line::new(Tone::Muted, truncate_line(&text, width)));
        }
        lines.resize_with(height, Line::default);
        lines
    }
}
fn row_line(row: Option<&AgentInfo>, selected: bool, last: bool, width: usize) -> Line {
    let marker = match (width >= 6, selected) {
        (true, true) => " › ",
        (true, false) => "   ",
        (false, true) => "›",
        (false, false) => " ",
    };
    let left = width - marker.width();
    let rest = match row {
        None => "main".to_owned(),
        Some(a) => {
            let branch = if last { "└─ " } else { "├─ " };
            let status = match (a.queued, a.running) {
                (q, _) if q != 0 => format!("running · {q} queued"),
                (_, true) => "running".into(),
                _ => "idle".into(),
            };
            let name = sanitize_inline(&a.name);
            let profile = sanitize_inline(&a.profile);
            format!("{branch}{name}  {status} · {profile}")
        }
    };
    let tone = [Tone::Text, Tone::SelectedText][usize::from(selected)];
    let text = format!("{marker}{}", truncate_line(&rest, left));
    let mut line = Line::new(tone, text);
    if selected {
        line.fill(Tone::Selected, width);
    }
    line
}
#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    fn agent(name: &str, running: bool, queued: usize) -> AgentInfo {
        AgentInfo {
            name: name.into(),
            profile: name.into(),
            running,
            queued,
            ..Default::default()
        }
    }
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn text(list: &mut Agents, all: &[AgentInfo]) -> String {
        let lines = list.page(all, 80, 10);
        lines.iter().map(|line| line.text.as_str()).collect()
    }
    #[test]
    fn navigates_searches_and_falls_back() {
        let mut all = vec![agent("reviewer", true, 1), agent("tester", false, 0)];
        let mut list = Agents::default();
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        list.open(&all, Some("reviewer"));
        for (k, want) in [
            (key(KeyCode::Down), Some("tester")),
            (key(KeyCode::Down), Some("tester")),
            (key(KeyCode::Up), Some("reviewer")),
            (key(KeyCode::Up), None),
        ] {
            list.key(k, &all);
            assert_eq!(list.selected().as_deref(), want);
        }
        list.key(key(KeyCode::Up), &all);
        assert!(!list.is_open());
        list.open(&all, None);
        list.key(key(KeyCode::Down), &all);
        list.key(key(KeyCode::Enter), &all);
        assert!(!list.is_open() && list.selected().as_deref() == Some("reviewer"));
        for close in [key(KeyCode::Esc), ctrl('x'), ctrl('c')] {
            list.open(&all, Some("reviewer"));
            list.key(key(KeyCode::Down), &all);
            list.key(close, &all);
            assert!(!list.is_open() && list.selected().as_deref() == Some("reviewer"));
        }
        list.open(&all, Some("reviewer"));
        for c in "TEST".chars() {
            list.key(key(KeyCode::Char(c)), &all);
        }
        assert_eq!(list.selected().as_deref(), Some("tester"));
        let page = text(&mut list, &all);
        assert!(page.contains("Agents 1") && page.contains("tester") && page.contains("Esc clear"));
        assert!(!page.contains("reviewer"));
        for c in "zzz".chars() {
            list.key(key(KeyCode::Char(c)), &all);
        }
        assert!(text(&mut list, &all).contains("No matching agents"));
        list.key(key(KeyCode::Esc), &all);
        assert!(list.is_open());
        list.key(key(KeyCode::Esc), &all);
        assert!(!list.is_open());
        list.open(&all, Some("reviewer"));
        list.key(key(KeyCode::Char('r')), &all);
        all.retain(|a| a.name != "reviewer");
        list.refresh(&all);
        assert_eq!(list.selected().as_deref(), Some("tester"));
        list.key(ctrl('x'), &all);
        assert!(!list.is_open() && list.selected().as_deref() == Some("tester"));
        all.clear();
        list.open(&all, Some("tester"));
        list.refresh(&all);
        assert_eq!(list.selected(), None);
    }
    #[test]
    fn pages_fit_narrow_windows_and_sanitize_text() {
        let all = vec![
            agent("reviewer\x1b[31m", true, 2),
            agent("tester", false, 0),
        ];
        let mut list = Agents::default();
        list.open(&all, Some("reviewer\x1b[31m"));
        for width in 1..=40 {
            for height in 1..=8 {
                let lines = list.page(&all, width, height);
                assert_eq!(lines.len(), height);
                assert!(
                    lines
                        .iter()
                        .all(|l| l.width() <= width && !l.text.chars().any(char::is_control))
                );
                assert!(lines.iter().any(|l| l.text.contains('›')));
            }
        }
        let page = text(&mut list, &all);
        for label in [
            "Agents 3",
            "main",
            "├─ reviewer[31m",
            "└─ tester",
            "running · 2 queued",
            "Search",
        ] {
            assert!(page.contains(label), "{label}: {page}");
        }
        assert!(!page.contains('\x1b'));
    }
}
