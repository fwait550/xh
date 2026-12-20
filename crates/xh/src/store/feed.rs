//! Every named agent has an independent, replaceable live view. Slower viewers
//! receive the latest snapshot without holding up inference or another terminal.
use crate::{
    detail::{Detail, Details, Kind},
    protocol::{Anchor, Snapshot, Status, ToolStatus, ToolStep, Turn},
};
use tokio::sync::watch;

#[derive(Debug)]
pub(crate) struct View {
    pub snapshot: Snapshot,
    pub details: Details,
}
#[derive(Clone)]
pub(crate) struct Feed(watch::Sender<Option<View>>);

fn turn(id: String, prompt: &str, output: &str, status: Status) -> Turn {
    Turn {
        guidance: vec![],
        context_tokens: None,
        boundary: None,
        id,
        prompt: prompt.into(),
        output: output.into(),
        status,
        choice: None,
        error: None,
        tools: vec![],
    }
}

impl View {
    pub fn history(id: &str, previous: &[(String, String)]) -> Self {
        let turns = previous
            .iter()
            .enumerate()
            .rev()
            .take(crate::protocol::MAX_TURNS - 1)
            .rev()
            .map(|(i, (q, a))| turn(format!("{id}-{i}"), q, a, Status::Completed))
            .collect();
        Self {
            snapshot: Snapshot {
                id: id.into(),
                title: String::new(),
                seq: 0,
                choice: None,
                turns,
            },
            details: Details::default(),
        }
    }
}
impl Feed {
    pub fn new() -> Self {
        Self(watch::channel(None).0)
    }
    pub fn subscribe(&self) -> watch::Receiver<Option<View>> {
        self.0.subscribe()
    }
    pub fn start(&self, key: &str, previous: &[(String, String)], task: &str) -> Run {
        let id = crate::new_id();
        let mut view = View::history(key, previous);
        view.snapshot
            .turns
            .push(turn(id.clone(), task, "", Status::Running));
        self.0.send_replace(Some(view));
        Run {
            feed: self.clone(),
            id,
        }
    }
}

pub(crate) struct Run {
    feed: Feed,
    id: String,
}
impl Run {
    fn update(&self, update: impl FnOnce(&mut Turn, Anchor, &mut Details)) {
        self.feed.0.send_if_modified(|state| {
            let Some(view) = state else { return false };
            let Some(current) = view.snapshot.turns.last_mut() else {
                return false;
            };
            if current.id != self.id || current.status != Status::Running {
                return false;
            }
            let at = Anchor {
                seq: view.snapshot.seq,
                offset: current.output.len(),
            };
            update(current, at, &mut view.details);
            view.snapshot.seq += 1;
            true
        });
    }
    pub fn usage(&self, tokens: Option<u64>) {
        self.update(|turn, _, _| turn.context_tokens = tokens);
    }
    pub fn text(&self, s: &str) {
        self.update(|turn, _, _| turn.output.push_str(s));
    }
    pub fn detail(&self, kind: Kind, text: &str, preview: Option<crate::detail::Preview>) {
        self.update(|turn, at, details| {
            let phase = match kind {
                Kind::Call(_) => 1,
                Kind::Result(_) => 2,
                Kind::Thinking => 3,
            };
            let at = Anchor {
                offset: at.offset,
                seq: turn.tools.len() as u64 * 4 + phase,
            };
            details.push(Detail {
                turn: turn.id.clone(),
                at,
                kind,
                preview,
                text: text.into(),
            });
        });
    }
    pub fn tool(&self, step: &ToolStep) {
        self.update(|turn, at, _| {
            if step.status == ToolStatus::Running {
                let mut local = step.clone();
                local.at = Anchor {
                    offset: at.offset,
                    seq: (turn.tools.len() as u64 + 1) * 4,
                };
                local.agent = None;
                turn.tools.push(local);
            } else if let Some(s) = turn.tools.iter_mut().find(|s| s.index == step.index) {
                s.status = step.status;
            }
        });
    }
    pub fn finish(&self, status: Status) {
        self.update(|turn, _, _| {
            turn.status = status;
            turn.close_tools();
        });
    }
}
impl Drop for Run {
    fn drop(&mut self) {
        self.finish(Status::Interrupted);
    }
}
