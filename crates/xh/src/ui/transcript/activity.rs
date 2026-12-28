//! A run of tools and thinking ends at user input or assistant prose. Folding
//! a run hides its rows without changing the reader's per-item choices.
use super::{Block, Line, Row, Tone, ToolDetails, Transcript, truncate_line, wrap_plain};
use crate::detail::{Detail, Preview};
use crate::protocol::{Anchor, ToolStatus, ToolStep, safe_text};
use std::borrow::Cow;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Group(usize),
    Tool(usize),
    Thought(Anchor),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Clock {
    start: u64,
    end: Option<u64>,
}
impl Clock {
    pub(super) fn of(detail: &Detail, live: bool) -> Option<Self> {
        let start = detail.started_ms?;
        let end = if live {
            None
        } else {
            Some(start.saturating_add(detail.elapsed_ms?))
        };
        Some(Self { start, end })
    }
    pub(super) fn running(self) -> bool {
        self.end.is_none()
    }
    pub(super) fn combine(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.zip(other.end).map(|(a, b)| a.max(b)),
        }
    }
    pub(super) fn display(self) -> String {
        let end = self.end.unwrap_or_else(crate::ui::agents::now_ms);
        match end.saturating_sub(self.start) {
            0 => "0ms".into(),
            n @ 1..=999 => format!("{n}ms"),
            n @ 1000..=59_999 => format!("{}.{}s", n / 1000, (n / 100) % 10),
            _ => crate::ui::agents::elapsed_label(self.start, end),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Footer {
    pub(super) clock: Option<Clock>,
    pub(super) failed: bool,
}
impl Footer {
    pub(super) fn label(self) -> Option<(Tone, String)> {
        match (self.failed, self.clock.map(Clock::display)) {
            (true, Some(duration)) => Some((Tone::ToolError, format!("failed {duration}"))),
            (true, None) => Some((Tone::ToolError, "failed".into())),
            (false, Some(duration)) => Some((Tone::Muted, duration)),
            (false, None) => None,
        }
    }
    pub(super) fn running(self) -> bool {
        self.clock.is_some_and(Clock::running)
    }
}

pub(super) enum Item<'a> {
    Tool {
        step: &'a ToolStep,
        details: ToolDetails<'a>,
        clock: Option<Clock>,
    },
    Thought {
        at: Anchor,
        text: Cow<'a, str>,
        clock: Option<Clock>,
    },
}
impl Item<'_> {
    fn clock(&self) -> Option<Clock> {
        match self {
            Self::Tool { clock, .. } | Self::Thought { clock, .. } => *clock,
        }
    }
}

fn summary(items: &[Item<'_>], width: usize) -> (Tone, String) {
    let mut counts = Vec::<(&str, usize)>::new();
    let (mut total, mut failed, mut running, mut stopped) = (0, 0, 0, 0);
    for item in items {
        let Item::Tool { step, details, .. } = item else {
            continue;
        };
        match step.status {
            ToolStatus::Running => running += 1,
            ToolStatus::Failed => failed += 1,
            ToolStatus::Stopped => stopped += 1,
            ToolStatus::Done => (),
        }
        total += 1;
        let preview = details.result.and_then(|d| d.preview.as_ref());
        let units = match preview {
            Some(Preview::Batch { files }) => files.len(),
            _ => 1,
        };
        let category = match preview {
            Some(Preview::Directory) => "directory",
            Some(Preview::Image { .. }) => "image",
            _ => ToolDetails::category(&step.name),
        };
        if let Some((_, n)) = counts.iter_mut().find(|(s, _)| *s == category) {
            *n += units;
        } else {
            counts.push((category, units));
        }
    }
    let mut labels = Vec::new();
    for (category, n) in counts {
        let (verb, one, many) = match category {
            "directory" => ("List", "directory", "directories"),
            "image" => ("Read", "image", "images"),
            "read" => ("Read", "file", "files"),
            "stat" => ("Stat", "path", "paths"),
            "edit" => ("Edit", "file", "files"),
            "write" => ("Write", "file", "files"),
            "search" => ("Search", "query", "queries"),
            "shell" => ("Run", "command", "commands"),
            "skill" => ("Load", "skill", "skills"),
            "agent" => ("Agent", "action", "actions"),
            "mcp" => ("MCP", "call", "calls"),
            other => (other, "call", "calls"),
        };
        let noun = if n == 1 { one } else { many };
        labels.push(format!("{verb} {n} {noun}"));
    }
    let mut state = String::new();
    for (count, status) in [
        (failed, "failed"),
        (stopped, "stopped"),
        (running, "running"),
    ] {
        if count > 0 {
            state.push_str(&format!(" · {count} {status}"));
        }
    }
    let mut text = labels.join(" · ");
    if text.width() + state.width() > width {
        text = format!("{total} tools");
        if text.width() + state.width() > width && !state.is_empty() {
            text.clear();
            state = state.trim_start_matches(" · ").to_owned();
        }
    }
    text.push_str(&state);
    let tone = if failed > 0 {
        Tone::Error
    } else if running > 0 || stopped > 0 {
        Tone::Warning
    } else {
        Tone::Bold
    };
    (tone, truncate_line(&text, width))
}

fn prefixes(grouped: bool, last: bool, width: usize) -> (&'static str, &'static str) {
    match (grouped, last, width) {
        (false, _, _) | (_, _, 0) => ("", ""),
        (_, false, 1) => ("├", "│"),
        (_, true, 1) => ("└", " "),
        (_, false, 2..=3) => ("├ ", "│ "),
        (_, true, 2..=3) => ("└ ", "  "),
        (_, false, _) => ("├─ ", "│  "),
        (_, true, _) => ("└─ ", "   "),
    }
}

impl Block {
    fn activity_row(
        &mut self,
        line: &Line,
        target: Target,
        fill: Option<Tone>,
        footer: Option<Footer>,
    ) {
        if let Some(footer) = footer {
            self.footers.insert(self.rows.len(), footer);
        }
        let runs = self.add_runs(line);
        self.push(&line.text, Row::Activity { target, runs, fill });
        self.remember_pictures(line);
    }

    pub(super) fn flush_activity(
        &mut self,
        items: &mut Vec<Item<'_>>,
        width: usize,
        view: &Transcript,
    ) {
        if items.is_empty() {
            return;
        }
        self.spacer();
        let mut steps = items.iter().filter_map(|item| match item {
            Item::Tool { step, .. } => Some(*step),
            _ => None,
        });
        let first = steps.next();
        let grouped = steps.next().is_some();
        if let Some(step) = first.filter(|_| grouped) {
            let folded = view
                .folded
                .get(&self.id)
                .is_some_and(|set| set.contains(&step.index));
            let clock = items.iter().filter_map(Item::clock).reduce(Clock::combine);
            let marker = if folded { "▸ " } else { "▾ " };
            let mut title = Line::new(Tone::Tool, truncate_line(marker, width));
            let space = width.saturating_sub(title.width());
            let footer = clock.map(|clock| Footer {
                clock: Some(clock),
                failed: false,
            });
            let reserved = footer
                .and_then(Footer::label)
                .map_or(0, |(_, text)| text.width() + 2);
            let (tone, label) = summary(items, space.saturating_sub(reserved));
            title.push(tone, &label);
            self.activity_row(&title, Target::Group(step.index), None, footer);
            if folded {
                items.clear();
                return;
            }
        }
        let count = items.len();
        for (i, item) in items.drain(..).enumerate() {
            if !grouped && i > 0 {
                self.spacer();
            }
            let (branch, cont) = prefixes(grouped, i + 1 == count, width);
            let available = width.saturating_sub(branch.width());
            let mut title = Line::new(Tone::Rule, branch);
            match item {
                Item::Thought { at, text, clock } => {
                    let open = view.thinking
                        ^ view
                            .overrides
                            .get(&self.id)
                            .is_some_and(|s| s.contains(&at));
                    let target = Target::Thought(at);
                    if !open && view.hide_label {
                        continue;
                    }
                    if !open {
                        title.push(Tone::Thinking, &truncate_line("Thinking…", available));
                        self.activity_row(
                            &title,
                            target,
                            None,
                            clock.map(|clock| Footer {
                                clock: Some(clock),
                                failed: false,
                            }),
                        );
                    } else if available > 0 {
                        for (index, row) in wrap_plain(&safe_text(text.trim()), available)
                            .into_iter()
                            .enumerate()
                        {
                            let mut line =
                                Line::new(Tone::Rule, if index == 0 { branch } else { cont });
                            line.push(Tone::Thinking, &row);
                            self.activity_row(
                                &line,
                                target,
                                None,
                                (if index == 0 { clock } else { None }).map(|clock| Footer {
                                    clock: Some(clock),
                                    failed: false,
                                }),
                            );
                        }
                    }
                }
                Item::Tool {
                    step,
                    details,
                    clock,
                } => {
                    let name = step.name.as_str();
                    let open = view.expanded
                        ^ view
                            .tool_overrides
                            .get(&self.id)
                            .is_some_and(|s| s.contains(&step.index));
                    let target = Target::Tool(step.index);
                    let tone = match step.status {
                        ToolStatus::Done => Tone::Tool,
                        ToolStatus::Running => Tone::ToolPending,
                        ToolStatus::Failed | ToolStatus::Stopped => Tone::ToolError,
                    };
                    let footer = Footer {
                        clock,
                        failed: step.status == ToolStatus::Failed,
                    };
                    let footer = (footer.failed || clock.is_some()).then_some(footer);
                    let reserved = footer
                        .and_then(Footer::label)
                        .map_or(0, |(_, text)| text.width() + 2);
                    let heading_status = if step.status == ToolStatus::Failed {
                        ToolStatus::Done
                    } else {
                        step.status
                    };
                    let (heading, split) =
                        details.heading(name, heading_status, available.saturating_sub(reserved));
                    title.push(tone, &heading[..split]);
                    title.push(
                        if matches!(heading_status, ToolStatus::Done) {
                            Tone::ToolDetail
                        } else {
                            tone
                        },
                        &heading[split..],
                    );
                    let remaining = width.saturating_sub(title.width() + 2 + reserved);
                    if remaining >= 3 {
                        details.append_summary(&mut title, name, step.status, remaining);
                    }
                    self.activity_row(&title, target, None, footer);
                    if available == 0 {
                        continue;
                    }
                    let fill = match step.status {
                        ToolStatus::Done => Tone::ToolResult,
                        _ => tone,
                    };
                    let mut push = |part: Line| {
                        let mut line = Line::new(Tone::Rule, cont);
                        line.append(&part);
                        self.activity_row(&line, target, Some(fill), None);
                    };
                    if open {
                        details.expanded(
                            name,
                            step.status,
                            available,
                            view.picture_layout,
                            &mut push,
                        );
                    }
                }
            }
        }
        self.spacer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolStep;

    #[test]
    fn file_tool_categories_keep_distinct_folded_labels() {
        let steps = ["stat", "edit", "write"].map(|name| ToolStep {
            agent: None,
            at: Anchor::default(),
            index: 0,
            name: name.into(),
            status: ToolStatus::Done,
        });
        let items: Vec<_> = steps
            .iter()
            .map(|step| Item::Tool {
                step,
                details: ToolDetails::default(),
                clock: None,
            })
            .collect();
        assert_eq!(
            summary(&items, 200).1,
            "Stat 1 path · Edit 1 file · Write 1 file"
        );
    }
}
