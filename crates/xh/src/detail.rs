//! Volatile terminal context. This data has no SQLite or conversation projection.
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) enum Kind {
    Thinking,
    Call(usize),
    Result(usize),
}
/// One line in a bounded edit preview. Debug redacts file text so accidental
/// logging cannot expose it; serialization is only used on the live detail wire.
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
    Image {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raster: Option<crate::raster::Raster>,
        mime: String,
        bytes: usize,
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
}

impl Detail {
    fn bytes(&self) -> usize {
        self.text.len()
            + match &self.preview {
                Some(Preview::Image { mime, raster, .. }) => {
                    mime.len() + raster.as_ref().map_or(0, crate::raster::Raster::bytes)
                }
                Some(Preview::Skill { description }) => description.len(),
                Some(Preview::Write { path, diff, .. }) => {
                    path.len() + diff.as_ref().map_or(0, EditDiff::bytes)
                }
                _ => 0,
            }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Details {
    pub rows: VecDeque<Detail>,
    bytes: usize,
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

    pub fn push(&mut self, detail: Detail) -> bool {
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
        } else {
            self.rows.push_back(detail);
        }
        while self.bytes > 512 * 1024 || self.rows.len() > 1024 {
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
}
