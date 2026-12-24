//! On-demand history paging and tool-detail batch loading with stale-reply isolation.
use super::{NO_CALLS, NO_THINKING, State};
use crate::protocol::Snapshot;

#[derive(Debug)]
pub(crate) struct Load {
    pub(crate) request: crate::protocol::Request,
    id: u64,
    generation: u64,
}

impl State {
    pub(super) fn snapshot_reset(&mut self, main: &Snapshot) {
        self.load_generation = self.load_generation.wrapping_add(1);
        self.inflight_load = None;
        self.main_requested.clear();
        self.child_requested.clear();
        self.want_older = false;
        self.has_older = !main.turns.is_empty();
        self.child_want_older = false;
        self.child_has_older = false;
        self.transcript.update(true, Vec::new());
        self.transcript.drop_focus_requests();
        self.child_view.update(true, Vec::new());
        self.child_view.drop_focus_requests();
    }

    pub(super) fn invalidate_loads(&mut self) {
        self.load_generation = self.load_generation.wrapping_add(1);
        self.inflight_load = None;
        self.main_requested.clear();
        self.child_requested.clear();
        self.want_older = false;
        self.child_want_older = false;
        self.transcript.drop_focus_requests();
        self.child_view.drop_focus_requests();
    }

    fn begin_load(&mut self, request: crate::protocol::Request) -> Option<Load> {
        if self.inflight_load.is_some() {
            return None;
        }
        self.load_id = self.load_id.wrapping_add(1);
        let id = self.load_id;
        self.inflight_load = Some(id);
        Some(Load {
            request,
            id,
            generation: self.load_generation,
        })
    }

    pub(super) fn take_load(&mut self, main: &Snapshot) -> Option<Load> {
        if self.inflight_load.is_some() {
            return None;
        }
        let child_active = self.focus.is_some();
        let agent = if child_active {
            self.child.as_ref().map(|child| child.id.clone())
        } else {
            None
        };
        let active_turns: &[crate::protocol::Turn] = if child_active {
            self.child
                .as_ref()
                .map_or(&[], |child| child.turns.as_slice())
        } else {
            main.turns.as_slice()
        };
        let focus = if child_active {
            self.child_view
                .take_focus_request(|turn| active_turns.iter().any(|t| t.id == turn))
        } else {
            self.transcript
                .take_focus_request(|turn| active_turns.iter().any(|t| t.id == turn))
        };
        if let Some((turn, kind)) = focus {
            return self.begin_load(crate::protocol::Request::Details {
                session: main.id.clone(),
                agent,
                turns: vec![turn],
                focus: Some(kind),
            });
        }
        if !child_active && self.want_older {
            self.want_older = false;
            if self.has_older
                && let Some(oldest) = main.turns.first()
            {
                return self.begin_load(crate::protocol::Request::History {
                    session: main.id.clone(),
                    agent: None,
                    before: Some(oldest.id.clone()),
                });
            }
        }
        if child_active && self.child_want_older {
            self.child_want_older = false;
            if self.child_has_older
                && let Some(child) = self.child.as_ref()
                && let Some(oldest) = child.turns.first()
            {
                return self.begin_load(crate::protocol::Request::History {
                    session: main.id.clone(),
                    agent: Some(child.id.clone()),
                    before: Some(oldest.id.clone()),
                });
            }
        }
        if child_active && self.child.is_none() {
            return None;
        }
        let missing: Vec<String> = {
            let view = if child_active {
                &self.child_view
            } else {
                &self.transcript
            };
            let requested = if child_active {
                &self.child_requested
            } else {
                &self.main_requested
            };
            active_turns
                .iter()
                .filter(|turn| {
                    turn.status.is_finished()
                        && !requested.contains(&turn.id)
                        && view.turn_needs_details(turn)
                })
                .take(crate::protocol::MAX_TURNS)
                .map(|turn| turn.id.clone())
                .collect()
        };
        if missing.is_empty() {
            return None;
        }
        if child_active {
            self.child_requested.extend(missing.iter().cloned());
        } else {
            self.main_requested.extend(missing.iter().cloned());
        }
        self.begin_load(crate::protocol::Request::Details {
            session: main.id.clone(),
            agent,
            turns: missing,
            focus: None,
        })
    }

    pub(super) fn finish_load(
        &mut self,
        load: &Load,
        main: &mut Snapshot,
        reply: crate::protocol::Reply,
    ) {
        if self.inflight_load != Some(load.id) {
            return;
        }
        self.inflight_load = None;
        if load.generation != self.load_generation {
            return;
        }
        match (&load.request, reply) {
            (
                crate::protocol::Request::History { session, agent, .. },
                crate::protocol::Reply::History {
                    session: answered,
                    turns,
                },
            ) if session == &main.id && answered == main.id => {
                if let Some(agent) = agent {
                    let Some(child) = self.child.as_mut() else {
                        return;
                    };
                    if self.focus.is_none() || &child.id != agent {
                        return;
                    }
                    let mut seen: std::collections::HashSet<String> =
                        child.turns.iter().map(|turn| turn.id.clone()).collect();
                    let mut older = Vec::new();
                    for turn in turns {
                        if seen.insert(turn.id.clone()) {
                            older.push(turn);
                        }
                    }
                    let any = !older.is_empty();
                    if any {
                        older.append(&mut child.turns);
                        child.turns = older;
                        self.child_view.mark_history();
                    }
                    self.child_has_older = any;
                    self.child_want_older = false;
                } else {
                    let mut seen: std::collections::HashSet<String> =
                        main.turns.iter().map(|turn| turn.id.clone()).collect();
                    let mut older = Vec::new();
                    for turn in turns {
                        if seen.insert(turn.id.clone()) {
                            older.push(turn);
                        }
                    }
                    let any = !older.is_empty();
                    if any {
                        older.append(&mut main.turns);
                        main.turns = older;
                        self.transcript.mark_history();
                    }
                    self.has_older = any;
                    self.want_older = false;
                }
            }
            (
                crate::protocol::Request::Details {
                    session,
                    agent,
                    turns,
                    focus,
                },
                crate::protocol::Reply::Details {
                    session: answered,
                    reset: false,
                    rows,
                },
            ) if session == &main.id && answered == main.id => {
                let requested: std::collections::HashSet<&str> =
                    turns.iter().map(String::as_str).collect();
                if let Some(agent) = agent {
                    let Some(child) = self.child.as_ref() else {
                        return;
                    };
                    if self.focus.is_none() || &child.id != agent {
                        return;
                    }
                    let allowed: std::collections::HashSet<&str> =
                        child.turns.iter().map(|turn| turn.id.as_str()).collect();
                    let rows = rows
                        .into_iter()
                        .filter(|row| {
                            requested.contains(row.turn.as_str())
                                && allowed.contains(row.turn.as_str())
                        })
                        .collect::<Vec<_>>();
                    if focus.is_some() {
                        self.child_view.update_replace(rows);
                    } else {
                        self.child_view.merge_history(&child.turns, rows);
                    }
                    if (self.menu.hint == NO_THINKING && self.child_view.available(true))
                        || (self.menu.hint == NO_CALLS && self.child_view.available(false))
                    {
                        self.menu.hint.clear();
                    }
                } else {
                    let allowed: std::collections::HashSet<&str> =
                        main.turns.iter().map(|turn| turn.id.as_str()).collect();
                    let rows = rows
                        .into_iter()
                        .filter(|row| {
                            requested.contains(row.turn.as_str())
                                && allowed.contains(row.turn.as_str())
                        })
                        .collect::<Vec<_>>();
                    if focus.is_some() {
                        self.transcript.update_replace(rows);
                    } else {
                        self.transcript.merge_history(&main.turns, rows);
                    }
                    if (self.menu.hint == NO_THINKING && self.transcript.available(true))
                        || (self.menu.hint == NO_CALLS && self.transcript.available(false))
                    {
                        self.menu.hint.clear();
                    }
                }
            }
            _ => (),
        }
    }

    pub(super) fn load_failed(&mut self, load: &Load) {
        if self.inflight_load != Some(load.id) {
            return;
        }
        self.inflight_load = None;
        if let crate::protocol::Request::History { agent, .. } = &load.request {
            if agent.is_some() {
                self.child_want_older = false;
            } else {
                self.want_older = false;
            }
        }
    }
}
