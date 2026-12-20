//! Volatile terminal context. This data has no SQLite or conversation projection.
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) enum Kind {
    Thinking,
    Call(usize),
    Result(usize),
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Detail {
    #[serde(default)]
    pub at: crate::protocol::Anchor,
    pub turn: String,
    pub kind: Kind,
    pub text: String,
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
        self.bytes += detail.text.len();
        if let Some(last) = self.rows.back_mut()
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
            self.bytes -= first.text.len();
            discarded = true;
        }
        discarded
    }
}
