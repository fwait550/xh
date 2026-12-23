//! Bounded UI previews, separate from the model context and session event log.
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) enum Kind {
    Thinking,
    Call(usize),
    Result(usize),
}
/// One line in a bounded edit preview. Debug redacts file text so accidental
/// logging cannot expose it.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct EditLine {
    pub kind: EditLineKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_line: Option<usize>,
    pub text: String,
}

impl std::fmt::Debug for EditLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EditLine")
            .field("kind", &self.kind)
            .field("old_line", &self.old_line)
            .field("new_line", &self.new_line)
            .field("text_bytes", &self.text.len())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EditLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct EditHunk {
    /// First old line shown, 1-based; 0 when this hunk has no old lines.
    pub old_start: usize,
    /// First new line shown, 1-based; 0 when this hunk has no new lines.
    pub new_start: usize,
    pub lines: Vec<EditLine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct EditDiff {
    pub added: usize,
    pub removed: usize,
    pub truncated: bool,
    pub hunks: Vec<EditHunk>,
}

impl EditDiff {
    /// Conservative in-memory size charged against [`Details`]' byte budget.
    pub(crate) fn bytes(&self) -> usize {
        let lines = self
            .hunks
            .iter()
            .map(|hunk| {
                32 + hunk
                    .lines
                    .iter()
                    .map(|line| 32 + line.text.len())
                    .sum::<usize>()
            })
            .sum::<usize>();
        lines + 32
    }
}

/// Verified by the executor. File text and directory listings can have identical
/// bytes. Never infer a preview from a path suffix or by opening the file again.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Preview {
    Background,
    Directory,
    Search {
        files: usize,
        lines: usize,
        truncated: bool,
    },
    Image {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raster: Option<crate::raster::Raster>,
        mime: String,
        bytes: usize,
    },
    Batch {
        files: Vec<Preview>,
    },
    Write {
        path: String,
        created: bool,
        lines: usize,
        bytes: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<EditDiff>,
    },
    Skill {
        description: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Detail {
    #[serde(default)]
    pub at: crate::protocol::Anchor,
    pub turn: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<Preview>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

impl Preview {
    /// Keep every path and line total even if 32 large diffs would together
    /// evict their own result from the 512 KiB conversation detail buffer.
    pub(crate) fn batch(mut files: Vec<Self>) -> Self {
        let mut remaining = 192 * 1024usize;
        for file in &mut files {
            if let Self::Write {
                diff: Some(diff), ..
            } = file
            {
                if diff.bytes() > remaining {
                    diff.hunks.clear();
                    diff.truncated = true;
                }
                remaining = remaining.saturating_sub(diff.bytes());
            }
        }
        Self::Batch { files }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Image { mime, raster, .. } => {
                mime.len() + raster.as_ref().map_or(0, crate::raster::Raster::bytes)
            }
            Self::Skill { description } => description.len(),
            Self::Write { path, diff, .. } => path.len() + diff.as_ref().map_or(0, EditDiff::bytes),
            Self::Batch { files } => {
                std::mem::size_of_val(files.as_slice())
                    + files.iter().map(Self::bytes).sum::<usize>()
            }
            _ => 0,
        }
    }

    pub(crate) fn strip_raster(&mut self) -> usize {
        match self {
            Self::Image { raster, .. } => raster.take().map_or(0, |pic| pic.bytes()),
            Self::Batch { files } => files.iter_mut().map(Self::strip_raster).sum(),
            _ => 0,
        }
    }
}

impl Detail {
    fn bytes(&self) -> usize {
        self.text.len() + self.preview.as_ref().map_or(0, Preview::bytes)
    }

    pub(crate) fn strip_raster(&mut self) -> usize {
        self.preview.as_mut().map_or(0, Preview::strip_raster)
    }
}

const MAX_LIVE_BYTES: usize = 512 * 1024;
const MAX_LIVE_ROWS: usize = 1024;
const COMPACT_CALL_BYTES: usize = 2048;
const MAX_TURN_TEXT_BYTES: usize = 64 * 1024;
const MAX_TURN_ROWS: usize = 4096;

#[derive(Debug, Default)]
pub(crate) struct Details {
    pub rows: VecDeque<Detail>,
    bytes: usize,
    thinking_open: bool,
    turn_id: String,
    turn_rows: Vec<Detail>,
}
impl Details {
    pub fn visible(&self, turns: &[crate::protocol::Turn]) -> Vec<Detail> {
        use crate::protocol::Boundary;
        self.rows
            .iter()
            .filter(|row| {
                let Some(turn) = turns.iter().find(|t| t.id == row.turn) else {
                    return false;
                };
                match row.kind {
                    Kind::Thinking => match turn.boundary {
                        None => true,
                        Some(Boundary::Through(at)) => row.at <= at,
                        Some(Boundary::Before(at)) => row.at.offset < at.offset,
                    },
                    Kind::Call(index) | Kind::Result(index) => {
                        turn.tools.iter().any(|step| step.index == index)
                    }
                }
            })
            .cloned()
            .collect()
    }

    // Only producers stamp events. A late viewer receives the same timings
    // as the first one, without adding volatile details to the session log.
    pub fn record(&mut self, mut detail: Detail, now: Option<u64>) -> Detail {
        self.thinking_open |= detail.kind == Kind::Thinking;
        detail.started_ms = match detail.kind {
            Kind::Thinking => self
                .rows
                .back()
                .filter(|prev| {
                    prev.kind == Kind::Thinking
                        && prev.turn == detail.turn
                        && prev.at == detail.at
                        && prev.elapsed_ms.is_none()
                })
                .and_then(|prev| prev.started_ms)
                .or(now),
            Kind::Call(_) => now,
            Kind::Result(index) => self
                .rows
                .iter()
                .rev()
                .find(|row| row.turn == detail.turn && row.kind == Kind::Call(index))
                .or_else(|| {
                    (self.turn_id == detail.turn)
                        .then(|| {
                            self.turn_rows
                                .iter()
                                .rev()
                                .find(|row| row.kind == Kind::Call(index))
                        })
                        .flatten()
                })
                .and_then(|row| row.started_ms),
        };
        if matches!(detail.kind, Kind::Result(_)) {
            detail.elapsed_ms = now
                .zip(detail.started_ms)
                .map(|(end, start)| end.saturating_sub(start));
        }
        self.record_turn_row(&detail);
        self.push(detail.clone());
        detail
    }

    fn record_turn_row(&mut self, detail: &Detail) {
        if self.turn_id != detail.turn {
            self.turn_id.clone_from(&detail.turn);
            self.turn_rows.clear();
        }
        let mut saved = detail.clone();
        saved.strip_raster();
        if saved.text.len() > MAX_TURN_TEXT_BYTES {
            saved
                .text
                .truncate(saved.text.floor_char_boundary(MAX_TURN_TEXT_BYTES));
        }
        if let Some(last) = self.turn_rows.last_mut()
            && saved.kind == Kind::Thinking
            && last.at == saved.at
            && last.turn == saved.turn
            && last.kind == Kind::Thinking
            && last.text.len() + saved.text.len() <= MAX_TURN_TEXT_BYTES
        {
            last.text.push_str(&saved.text);
            last.elapsed_ms = saved.elapsed_ms;
        } else if self.turn_rows.len() < MAX_TURN_ROWS {
            self.turn_rows.push(saved);
        }
    }

    pub fn rows_for_save(&self, turn: &str) -> Vec<Detail> {
        if self.turn_id == turn && !self.turn_rows.is_empty() {
            return self.turn_rows.clone();
        }
        self.rows
            .iter()
            .filter(|row| row.turn == turn)
            .cloned()
            .collect()
    }

    pub fn record_saved_for_agent(&mut self, row: Detail) {
        self.record_turn_row(&row);
    }

    // A timestamp-only delta completes the last thought, or a tool that was
    // stopped without a result. Never broadcast the same text a second time.
    pub fn close_activity(&mut self, turn: &str, finished: bool, now: Option<u64>) -> Vec<Detail> {
        if !finished && !self.thinking_open {
            return Vec::new();
        }
        let Some(now) = now else { return vec![] };
        let mut updates = Vec::new();
        let mut done = std::collections::BTreeSet::new();
        for row in self.rows.iter_mut().rev() {
            if row.turn != turn {
                continue;
            }
            match row.kind {
                Kind::Result(index)
                    if finished
                        && row.elapsed_ms.is_some()
                        && !matches!(row.preview, Some(Preview::Background)) =>
                {
                    done.insert(index);
                    continue;
                }
                Kind::Call(index) if finished && !done.contains(&index) => (),
                Kind::Thinking => self.thinking_open = false,
                _ => continue,
            }
            let Some(start) = row.started_ms else {
                continue;
            };
            if row.elapsed_ms.is_none() {
                row.elapsed_ms = Some(now.saturating_sub(start));
                updates.push(Detail {
                    text: String::new(),
                    preview: None,
                    kind: row.kind.clone(),
                    turn: turn.to_owned(),
                    at: row.at,
                    started_ms: row.started_ms,
                    elapsed_ms: row.elapsed_ms,
                });
            }
            if !finished {
                break;
            }
        }
        if self.turn_id == turn {
            let mut turn_done = std::collections::BTreeSet::new();
            for row in self.turn_rows.iter_mut().rev() {
                match row.kind {
                    Kind::Result(index)
                        if finished
                            && row.elapsed_ms.is_some()
                            && !matches!(row.preview, Some(Preview::Background)) =>
                    {
                        turn_done.insert(index);
                        continue;
                    }
                    Kind::Call(index) if finished && !turn_done.contains(&index) => (),
                    Kind::Thinking => (),
                    _ => continue,
                }
                if let Some(start) = row.started_ms
                    && row.elapsed_ms.is_none()
                {
                    row.elapsed_ms = Some(now.saturating_sub(start));
                }
                if !finished {
                    break;
                }
            }
        }
        updates
    }

    pub fn push(&mut self, detail: Detail) -> bool {
        if detail.text.is_empty()
            && detail.elapsed_ms.is_some()
            && !matches!(detail.kind, Kind::Result(_))
        {
            if let Some(prev) = self.rows.iter_mut().rev().find(|r| {
                r.turn == detail.turn
                    && r.kind == detail.kind
                    && r.at == detail.at
                    && r.started_ms == detail.started_ms
            }) {
                prev.elapsed_ms = detail.elapsed_ms;
            }
            return false;
        }
        let mut discarded = false;
        self.bytes += detail.bytes();
        if let Some(last) = self.rows.back_mut()
            && detail.kind == Kind::Thinking
            && last.at == detail.at
            && last.turn == detail.turn
            && last.kind == detail.kind
            && last.text.len() + detail.text.len() <= 64 * 1024
        {
            last.text.push_str(&detail.text);
            last.elapsed_ms = detail.elapsed_ms;
        } else {
            self.rows.push_back(detail);
        }
        while self.bytes > MAX_LIVE_BYTES {
            let keep_newest = self.rows.len().saturating_sub(1);
            let Some(freed) = self.rows.iter_mut().take(keep_newest).find_map(|row| {
                let freed = row.strip_raster();
                (freed > 0).then_some(freed)
            }) else {
                break;
            };
            self.bytes -= freed;
            discarded = true;
        }
        while self.bytes > MAX_LIVE_BYTES || self.rows.len() > MAX_LIVE_ROWS {
            if self.bytes > MAX_LIVE_BYTES
                && let Some(idx) = self.rows.iter().position(|row| {
                    !matches!(row.kind, Kind::Call(_)) || row.bytes() > COMPACT_CALL_BYTES
                })
            {
                let Some(removed) = self.rows.remove(idx) else {
                    break;
                };
                self.bytes -= removed.bytes();
                discarded = true;
                continue;
            }
            let Some(first) = self.rows.pop_front() else {
                break;
            };
            self.bytes -= first.bytes();
            discarded = true;
        }
        discarded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_preserves_all_totals_under_the_detail_limit() {
        let files = (0..32)
            .map(|idx| Preview::Write {
                path: format!("{idx}.rs"),
                created: false,
                lines: 1,
                bytes: 1,
                diff: Some(diff(&"z".repeat(32000))),
            })
            .collect();
        let batch = Preview::batch(files);
        assert!(batch.bytes() < 200 * 1024);
        let Preview::Batch { files } = batch else {
            unreachable!()
        };
        assert_eq!(files.len(), 32);
        assert!(files.iter().all(|file| matches!(file, Preview::Write {diff:Some(d),..} if d.added==1 && d.hunks.is_empty() == d.truncated)));
    }

    fn diff(text: &str) -> EditDiff {
        EditDiff {
            added: 1,
            removed: 0,
            truncated: false,
            hunks: vec![EditHunk {
                old_start: 0,
                new_start: 1,
                lines: vec![EditLine {
                    kind: EditLineKind::Added,
                    old_line: None,
                    new_line: Some(1),
                    text: text.into(),
                }],
            }],
        }
    }

    #[test]
    fn write_preview_serializes_optional_diff_and_redacts_debug() {
        let preview = Preview::Write {
            path: "a.txt".into(),
            created: false,
            lines: 1,
            bytes: 3,
            diff: Some(diff("secret line")),
        };
        let value = serde_json::to_value(&preview).unwrap();
        let value = &value["write"];
        assert_eq!(value["diff"]["added"], 1);
        assert_eq!(value["diff"]["removed"], 0);
        assert_eq!(value["diff"]["truncated"], false);
        let line = &value["diff"]["hunks"][0]["lines"][0];
        assert_eq!(line["kind"], "added");
        assert_eq!(line["new_line"], 1);
        assert!(line.get("old_line").is_none());
        assert!(!format!("{preview:?}").contains("secret line"));
        let old = serde_json::from_value::<Preview>(serde_json::json!({
            "write": {"path": "a.txt", "created": false, "lines": 0, "bytes": 0}
        }))
        .unwrap();
        assert!(matches!(old, Preview::Write { diff: None, .. }));
    }

    #[test]
    fn write_diff_bytes_count_toward_details_budget() {
        let mut details = Details::default();
        for index in 0..2 {
            let detail = Detail {
                at: crate::protocol::Anchor::default(),
                turn: "t".into(),
                kind: Kind::Result(index),
                started_ms: None,
                elapsed_ms: None,
                preview: Some(Preview::Write {
                    path: "a.txt".into(),
                    created: false,
                    lines: 1,
                    bytes: 1,
                    diff: Some(diff(&"x".repeat(300 * 1024))),
                }),
                text: "Wrote 1 bytes".into(),
            };
            let discarded = details.push(detail);
            if index == 0 {
                assert!(!discarded);
                assert_eq!(details.rows.len(), 1);
            } else {
                assert!(discarded);
                assert_eq!(details.rows.len(), 1);
                assert!(details.bytes <= 512 * 1024);
            }
        }
    }

    #[test]
    fn multiple_large_images_strip_older_rasters_without_dropping_tool_calls() {
        let rgb = base64::prelude::Engine::encode(
            &base64::prelude::BASE64_STANDARD,
            vec![42u8; 256 * 200 * 3],
        );
        let big_raster: crate::raster::Raster = serde_json::from_value(serde_json::json!({
            "width": 1280,
            "height": 800,
            "thumb_width": 256,
            "thumb_height": 200,
            "rgb": rgb,
        }))
        .unwrap();

        let mut details = Details::default();
        for index in 0..6 {
            details.record(
                Detail {
                    at: crate::protocol::Anchor::default(),
                    turn: "t1".into(),
                    kind: Kind::Call(index),
                    preview: None,
                    text: format!(r#"{{"path":"/tmp/shot-{index}.png"}}"#),
                    started_ms: None,
                    elapsed_ms: None,
                },
                Some(index as u64 * 10),
            );
            details.record(
                Detail {
                    at: crate::protocol::Anchor::default(),
                    turn: "t1".into(),
                    kind: Kind::Result(index),
                    preview: Some(Preview::Image {
                        raster: Some(big_raster.clone()),
                        mime: "image/png".into(),
                        bytes: 50_000 + index,
                    }),
                    text: format!("Image {index}"),
                    started_ms: None,
                    elapsed_ms: None,
                },
                Some(index as u64 * 10 + 5),
            );
        }

        assert!(details.bytes <= MAX_LIVE_BYTES);
        for index in 0..6 {
            assert!(
                details.rows.iter().any(|row| row.kind == Kind::Call(index)
                    && row.text.contains(&format!("shot-{index}.png"))),
                "missing Call({index})"
            );
            let result = details
                .rows
                .iter()
                .find(|row| row.kind == Kind::Result(index))
                .unwrap_or_else(|| panic!("missing Result({index})"));
            assert!(matches!(result.preview, Some(Preview::Image { .. })));
        }
        let newest = details
            .rows
            .iter()
            .find(|row| row.kind == Kind::Result(5))
            .unwrap();
        assert!(matches!(
            newest.preview,
            Some(Preview::Image {
                raster: Some(_),
                ..
            })
        ));
    }

    #[test]
    fn large_text_results_preserve_compact_tool_calls_and_full_turn_save() {
        let mut details = Details::default();
        let big_body = "x".repeat(60 * 1024);
        for index in 0..14 {
            details.record(
                Detail {
                    at: crate::protocol::Anchor::default(),
                    turn: "t1".into(),
                    kind: Kind::Call(index),
                    preview: None,
                    text: format!(r#"{{"command":"printf step-{index}"}}"#),
                    started_ms: None,
                    elapsed_ms: None,
                },
                Some(index as u64 * 10),
            );
            details.record(
                Detail {
                    at: crate::protocol::Anchor::default(),
                    turn: "t1".into(),
                    kind: Kind::Result(index),
                    preview: None,
                    text: big_body.clone(),
                    started_ms: None,
                    elapsed_ms: None,
                },
                Some(index as u64 * 10 + 4),
            );
        }

        assert!(details.bytes <= MAX_LIVE_BYTES);
        for index in 0..14 {
            assert!(
                details.rows.iter().any(|row| row.kind == Kind::Call(index)
                    && row.text.contains(&format!("step-{index}"))),
                "compact Call({index}) must survive Result eviction"
            );
        }
        let saved = details.rows_for_save("t1");
        assert_eq!(saved.len(), 28);
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;
    fn row(kind: Kind) -> Detail {
        Detail {
            turn: "t".into(),
            at: Default::default(),
            kind,
            text: "part".into(),
            preview: None,
            started_ms: None,
            elapsed_ms: None,
        }
    }
    #[test]
    fn timing_survives_a_late_viewer_without_replaying_text() {
        let mut host = Details::default();
        let mut view = Details::default();
        for ms in [100, 300] {
            view.push(host.record(row(Kind::Thinking), Some(ms)));
        }
        for notice in host.close_activity("t", false, Some(900)) {
            assert!(notice.text.is_empty());
            view.push(notice);
        }
        assert_eq!(view.rows[0].text, "partpart");
        assert_eq!(view.rows[0].elapsed_ms, Some(800));
        host.record(row(Kind::Call(0)), Some(1000));
        host.record(row(Kind::Call(1)), Some(1200));
        let result = host.record(row(Kind::Result(1)), Some(1350));
        assert_eq!(result.elapsed_ms, Some(150));
        let finished = host.close_activity("t", true, Some(1500));
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].kind, Kind::Call(0));
        assert_eq!(finished[0].elapsed_ms, Some(500));
        assert!(host.close_activity("t", true, Some(1600)).is_empty());
        let late: Vec<Detail> =
            serde_json::from_slice(&serde_json::to_vec(&host.rows).unwrap()).unwrap();
        assert_eq!(late[0].elapsed_ms, Some(800));
        assert_eq!(late[1].elapsed_ms, Some(500));
    }
}
