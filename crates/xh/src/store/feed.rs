//! Every named agent has an independent, replaceable live view. Slower viewers
//! receive the latest snapshot without holding up inference or another terminal.
use crate::{
    detail::{Detail, Details, Kind},
    protocol::{
        AgentPhase, AgentProgress, AgentToolProgress, Anchor, Snapshot, Status, ToolStatus,
        ToolStep, Turn,
    },
};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

#[derive(Debug)]
pub(crate) struct View {
    pub snapshot: Snapshot,
    pub details: Details,
    pub progress: Option<AgentProgress>,
    pub task: Option<String>,
    pub started_at_ms: Option<u64>,
}
#[derive(Clone)]
pub(crate) struct Feed {
    view: watch::Sender<Option<View>>,
    notify: watch::Sender<bool>,
    restored_task: Arc<Option<String>>,
}

pub(crate) fn now_ms() -> Option<u64> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(elapsed.as_millis()).ok()
}

/// First line of a user delegation task, bounded to 160 characters. Never
/// includes tool arguments, results or model thinking.
pub(crate) fn summarize_task(task: &str) -> Option<String> {
    let line = task.lines().next()?.trim();
    let clean: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(160)
        .collect();
    let clean = clean.trim_end();
    (!clean.is_empty()).then(|| clean.to_owned())
}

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
            progress: None,
            task: None,
            started_at_ms: None,
        }
    }
}
impl Feed {
    pub fn new(notify: watch::Sender<bool>, restored_task: Option<String>) -> Self {
        Self {
            view: watch::channel(None).0,
            notify,
            restored_task: Arc::new(restored_task),
        }
    }
    pub fn subscribe(&self) -> watch::Receiver<Option<View>> {
        self.view.subscribe()
    }
    pub fn task(&self) -> Option<String> {
        let state = self.view.borrow();
        match state.as_ref() {
            Some(view) if view.progress.is_some() => view.task.clone(),
            _ => (*self.restored_task).clone(),
        }
    }
    pub fn started_at_ms(&self) -> Option<u64> {
        let state = self.view.borrow();
        state.as_ref().and_then(|view| view.started_at_ms)
    }
    pub fn progress(&self) -> Option<AgentProgress> {
        let state = self.view.borrow();
        state.as_ref().and_then(|view| view.progress.clone())
    }
    pub fn start(&self, key: &str, previous: &[(String, String)], task: &str) -> Run {
        let id = crate::new_id();
        let now = now_ms();
        let mut view = View::history(key, previous);
        view.progress = Some(AgentProgress {
            phase: AgentPhase::CallingModel,
            last_activity_ms: now,
            ..AgentProgress::default()
        });
        view.task = summarize_task(task);
        view.started_at_ms = now;
        view.snapshot
            .turns
            .push(turn(id.clone(), task, "", Status::Running));
        self.view.send_replace(Some(view));
        self.notify.send_modify(|_| {});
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
    fn update(
        &self,
        update: impl FnOnce(&mut Turn, Anchor, &mut Details, &mut Option<AgentProgress>),
    ) -> bool {
        self.feed.view.send_if_modified(|state| {
            let Some(view) = state else { return false };
            let View {
                snapshot,
                details,
                progress,
                ..
            } = view;
            let seq = snapshot.seq;
            let Some(current) = snapshot.turns.last_mut() else {
                return false;
            };
            if current.id != self.id || current.status != Status::Running {
                return false;
            }
            let at = Anchor {
                seq,
                offset: current.output.len(),
            };
            update(current, at, details, progress);
            snapshot.seq += 1;
            true
        })
    }
    fn visible_update(
        &self,
        update: impl FnOnce(&mut Turn, Anchor, &mut Details, &mut Option<AgentProgress>),
    ) -> bool {
        let changed = self.update(update);
        if changed {
            self.feed.notify.send_modify(|_| {});
        }
        changed
    }
    pub fn usage(&self, tokens: Option<u64>) {
        let now = now_ms();
        self.visible_update(|turn, _, _, progress| {
            turn.context_tokens = tokens;
            if let Some(progress) = progress {
                progress.model_requests += 1;
                if tokens.is_some() {
                    progress.context_tokens = tokens;
                }
                progress.last_activity_ms = now;
            }
        });
    }
    pub fn text(&self, s: &str) {
        let now = now_ms();
        self.update(|turn, _, details, progress| {
            details.close_activity(&turn.id, false, now);
            turn.output.push_str(s);
            if let Some(progress) = progress {
                progress.output_bytes = turn.output.len();
                progress.last_activity_ms = now;
            }
        });
    }
    pub fn detail(&self, kind: Kind, text: &str, preview: Option<crate::detail::Preview>) {
        let now = now_ms();
        self.update(|turn, at, details, progress| {
            let phase = match kind {
                Kind::Call(_) => 1,
                Kind::Result(_) => 2,
                Kind::Thinking => 3,
            };
            let at = Anchor {
                offset: at.offset,
                seq: turn.tools.len() as u64 * 4 + phase,
            };
            details.record(
                Detail {
                    turn: turn.id.clone(),
                    at,
                    kind,
                    preview,
                    text: text.into(),
                    started_ms: None,
                    elapsed_ms: None,
                },
                now,
            );
            if let Some(progress) = progress {
                progress.last_activity_ms = now;
            }
        });
    }
    pub fn tool(&self, step: &ToolStep) {
        let now = now_ms();
        self.visible_update(|turn, at, details, progress| {
            if step.status == ToolStatus::Running {
                details.close_activity(&turn.id, false, now);
                let mut local = step.clone();
                local.at = Anchor {
                    offset: at.offset,
                    seq: (turn.tools.len() as u64 + 1) * 4,
                };
                local.agent = None;
                turn.tools.push(local);
                if let Some(progress) = progress {
                    progress.tools_started += 1;
                    progress.phase = AgentPhase::RunningTool;
                    let tool = AgentToolProgress {
                        name: step.name.clone(),
                        status: step.status,
                    };
                    progress.current_tool = Some(tool.clone());
                    progress.last_tool = Some(tool);
                    progress.last_activity_ms = now;
                }
            } else if let Some(s) = turn.tools.iter_mut().find(|s| s.index == step.index) {
                s.status = step.status;
                if let Some(progress) = progress {
                    match step.status {
                        ToolStatus::Done => progress.tools_finished += 1,
                        ToolStatus::Failed => progress.tools_failed += 1,
                        _ => (),
                    }
                    if progress
                        .current_tool
                        .as_ref()
                        .is_some_and(|tool| tool.name == step.name)
                    {
                        progress.current_tool = None;
                    }
                    progress.last_tool = Some(AgentToolProgress {
                        name: step.name.clone(),
                        status: step.status,
                    });
                    if step.status != ToolStatus::Running {
                        progress.phase = AgentPhase::CallingModel;
                    }
                    progress.last_activity_ms = now;
                }
            }
        });
    }
    pub fn finish(&self, status: Status) {
        let now = now_ms();
        self.visible_update(|turn, _, details, progress| {
            details.close_activity(&turn.id, true, now);
            turn.status = status;
            turn.close_tools();
            if let Some(progress) = progress {
                progress.phase = if status == Status::Completed {
                    AgentPhase::Completed
                } else {
                    AgentPhase::Interrupted
                };
                if let Some(mut current) = progress.current_tool.take() {
                    current.status = ToolStatus::Stopped;
                    progress.last_tool = Some(current);
                }
                progress.last_activity_ms = now;
            }
        });
    }
    pub fn update_progress(&self, update: impl FnOnce(&mut AgentProgress)) -> bool {
        self.visible_update(|_, _, _, p| {
            if let Some(p) = p {
                update(p);
                p.last_activity_ms = now_ms();
            }
        })
    }
}
impl Drop for Run {
    fn drop(&mut self) {
        self.finish(Status::Interrupted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(index: usize, name: &str, status: ToolStatus) -> ToolStep {
        ToolStep {
            agent: None,
            at: Anchor::default(),
            index,
            name: name.into(),
            status,
        }
    }

    fn feed() -> (Feed, watch::Receiver<bool>) {
        let (tx, rx) = watch::channel(false);
        (Feed::new(tx, None), rx)
    }

    #[test]
    fn progress_tracks_phase_tools_output_and_only_notifies_on_coarse_events() {
        let (feed, mut notify) = feed();
        let run = feed.start("key", &[], "first line\nsecond-line-secret");
        assert!(notify.has_changed().unwrap());
        notify.borrow_and_update();
        assert_eq!(feed.task().as_deref(), Some("first line"));
        assert!(feed.started_at_ms().is_some());
        let p = feed.progress().unwrap();
        assert_eq!(p.phase, AgentPhase::CallingModel);
        assert_eq!(
            (p.tools_started, p.tools_finished, p.tools_failed),
            (0, 0, 0)
        );
        assert_eq!(
            (p.current_tool, p.last_tool, p.model_requests),
            (None, None, 0)
        );

        run.text("答a");
        assert!(!notify.has_changed().unwrap());
        run.detail(Kind::Thinking, "secret-thinking", None);
        assert!(!notify.has_changed().unwrap());
        let p = feed.progress().unwrap();
        assert_eq!(p.output_bytes, "答a".len());
        assert!(!format!("{p:?}").contains("secret-thinking"));

        run.tool(&step(0, "read", ToolStatus::Running));
        assert!(notify.has_changed().unwrap());
        notify.borrow_and_update();
        let p = feed.progress().unwrap();
        assert_eq!(p.phase, AgentPhase::RunningTool);
        assert_eq!(p.tools_started, 1);
        assert_eq!(p.current_tool.as_ref().unwrap().name, "read");
        assert_eq!(p.current_tool.as_ref().unwrap().status, ToolStatus::Running);

        run.usage(Some(1234));
        assert!(notify.has_changed().unwrap());
        notify.borrow_and_update();
        run.usage(None);
        assert!(notify.has_changed().unwrap());
        notify.borrow_and_update();
        let p = feed.progress().unwrap();
        assert_eq!(p.model_requests, 2);
        assert_eq!(p.context_tokens, Some(1234));

        run.tool(&step(0, "read", ToolStatus::Done));
        assert!(notify.has_changed().unwrap());
        notify.borrow_and_update();
        let p = feed.progress().unwrap();
        assert_eq!(p.phase, AgentPhase::CallingModel);
        assert!(p.current_tool.is_none());
        assert_eq!(p.last_tool.as_ref().unwrap().status, ToolStatus::Done);
        assert_eq!(p.tools_finished, 1);

        run.tool(&step(1, "read", ToolStatus::Running));
        run.tool(&step(1, "read", ToolStatus::Failed));
        let p = feed.progress().unwrap();
        assert_eq!(
            (p.tools_started, p.tools_finished, p.tools_failed),
            (2, 1, 1)
        );
        assert_eq!(p.last_tool.as_ref().unwrap().status, ToolStatus::Failed);
        assert!(run.update_progress(|p| p.context_tokens = Some(99)));
        assert!(notify.has_changed().unwrap());
        notify.borrow_and_update();
        assert_eq!(feed.progress().unwrap().context_tokens, Some(99));
        run.finish(Status::Completed);
        assert_eq!(feed.progress().unwrap().phase, AgentPhase::Completed);
        assert!(notify.has_changed().unwrap());
    }

    #[test]
    fn progress_resets_and_stale_runs_never_touch_the_next_task() {
        let (feed, mut notify) = feed();
        let first = feed.start("key", &[], "old task");
        notify.borrow_and_update();
        first.tool(&step(0, "oldtool", ToolStatus::Running));
        notify.borrow_and_update();
        let second = feed.start("key", &[], "new task");
        notify.borrow_and_update();
        let p = feed.progress().unwrap();
        assert_eq!(feed.task().as_deref(), Some("new task"));
        assert_eq!(p.phase, AgentPhase::CallingModel);
        assert_eq!(
            (p.tools_started, p.tools_finished, p.tools_failed),
            (0, 0, 0)
        );
        assert_eq!((p.output_bytes, p.model_requests), (0, 0));
        assert!(p.current_tool.is_none() && p.last_tool.is_none());

        assert!(!first.update_progress(|p| p.model_requests = 99));
        first.finish(Status::Interrupted);
        first.text("stale output");
        first.tool(&step(0, "stale", ToolStatus::Done));
        assert!(!notify.has_changed().unwrap());
        let p = feed.progress().unwrap();
        assert_eq!(feed.task().as_deref(), Some("new task"));
        assert_eq!(
            (p.tools_started, p.output_bytes, p.model_requests),
            (0, 0, 0)
        );
        assert_eq!(p.phase, AgentPhase::CallingModel);

        second.tool(&step(0, "read", ToolStatus::Running));
        notify.borrow_and_update();
        second.finish(Status::Interrupted);
        let p = feed.progress().unwrap();
        assert_eq!(p.phase, AgentPhase::Interrupted);
        assert!(p.current_tool.is_none());
        assert_eq!(p.last_tool.as_ref().unwrap().status, ToolStatus::Stopped);
        assert_eq!(
            (p.tools_started, p.tools_finished, p.tools_failed),
            (1, 0, 0)
        );
    }

    #[test]
    fn restored_task_and_task_summary_are_bounded_and_single_line() {
        let (tx, _) = watch::channel(false);
        let feed = Feed::new(tx, summarize_task("restored task\nignored second"));
        assert_eq!(feed.task().as_deref(), Some("restored task"));
        assert!(feed.progress().is_none() && feed.started_at_ms().is_none());
        let long = format!("{}\nsecond-secret", "x".repeat(200));
        let summary = summarize_task(&long).unwrap();
        assert_eq!(summary.chars().count(), 160);
        assert!(!summary.contains("second-secret"));
        assert!(summarize_task("   \nsecond").is_none());
    }
}
