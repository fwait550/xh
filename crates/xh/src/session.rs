//! One mailbox orders every change to a session. No network writer runs here.
use crate::{
    detail::{Detail, Details},
    protocol::{
        Change, Choice, Event, MAX_TURNS, Model, Route, Snapshot, Status, Turn, Workspace,
        validate_prompt,
    },
    provider::{Output, Provider, Stream},
    store::{Store, roster::Roster},
};
use anyhow::{Context, Result, ensure};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

const MAX_QUEUED: usize = 32;
const LIVE_BUFFER: usize = 64;

pub(crate) struct Subscription {
    pub reset: watch::Receiver<()>,
    pub choice: Option<Choice>,
    pub snapshot: Option<Snapshot>,
    pub replay: Vec<Event>,
    pub seq: u64,
    pub events: broadcast::Receiver<Event>,
    pub details: Vec<Detail>,
    pub updates: broadcast::Receiver<Detail>,
}

type Answer<T> = oneshot::Sender<Result<T>>;
enum Command {
    Navigate(u64, String, Answer<Option<String>>),
    Select(Choice, Answer<()>),
    Submit(String, String, Answer<Turn>),
    Steer(String, String, Answer<()>),
    Withdraw(String, String, Answer<()>),
    Cancel(String, Answer<Turn>),
    Watch(Option<u64>, bool, Answer<Subscription>),
    Shutdown(oneshot::Sender<()>),
}

#[derive(Clone)]
pub(crate) struct Session {
    pub roster: Roster,
    pub model: Option<String>,
    pub models: Vec<Model>,
    pub effort: Option<String>,
    pub workspace: Option<Workspace>,
    pub directory: Option<std::path::PathBuf>,
    tx: mpsc::Sender<Command>,
    busy: Arc<AtomicBool>,
}

impl Session {
    pub async fn start(store: Store, id: String, provider: Provider) -> Result<Self> {
        let (route, workspace, directory) = store.binding(&id).await?;
        let model = route.as_ref().map(|r| r.model.clone());
        let state = store.load(&id).await?;
        let (models, effort) = if route.is_some() && provider.route() == route.as_ref() {
            (
                provider.models().to_vec(),
                provider.effort().map(str::to_owned),
            )
        } else {
            (vec![], None)
        };
        let (tx, rx) = mpsc::channel(32);
        let busy = Arc::new(AtomicBool::new(has_work(&state)));
        let roster = Roster::load(&store, &id).await?;
        let mut actor = Actor {
            reset: watch::channel(()).0,
            roster: roster.clone(),
            workspace: workspace.clone(),
            route,
            provider,
            store,
            state,
            busy: busy.clone(),
            events: broadcast::channel(LIVE_BUFFER).0,
            updates: broadcast::channel(LIVE_BUFFER).0,
            details: Details::default(),
        };
        // The registry grants a single owner. Any running turn predates this
        // owner, whether the daemon crashed or the previous actor failed.
        if let Some(turn) = actor.state.running() {
            actor
                .interrupt(turn.id.clone(), "Service restarted during this turn")
                .await?;
        }
        tokio::spawn(async move {
            if let Err(error) = actor.run(rx).await {
                eprintln!("session {id} stopped: {error}");
            }
        });
        Ok(Self {
            roster,
            tx,
            busy,
            model,
            effort,
            models,
            workspace,
            directory,
        })
    }

    async fn call<T>(&self, make: impl FnOnce(Answer<T>) -> Command) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(make(tx))
            .await
            .map_err(|_| anyhow::anyhow!("session offline"))?;
        rx.await
            .context("session stopped before acknowledging the request")?
    }

    pub async fn navigate(&self, seq: u64, target: String) -> Result<Option<String>> {
        self.call(|reply| Command::Navigate(seq, target, reply))
            .await
    }
    pub async fn select(&self, choice: Choice) -> Result<()> {
        self.call(|reply| Command::Select(choice, reply)).await
    }

    pub async fn steer(&self, id: String, prompt: String) -> Result<()> {
        self.call(|reply| Command::Steer(id, prompt, reply)).await
    }
    pub async fn submit(&self, id: String, prompt: String) -> Result<Turn> {
        self.call(|reply| Command::Submit(id, prompt, reply)).await
    }

    pub async fn withdraw(&self, id: String, operation: String) -> Result<()> {
        self.call(|reply| Command::Withdraw(id, operation, reply))
            .await
    }

    pub async fn cancel(&self, id: String) -> Result<Turn> {
        self.call(|reply| Command::Cancel(id, reply)).await
    }

    pub async fn subscribe(&self, after: Option<u64>, interactive: bool) -> Result<Subscription> {
        self.call(|reply| Command::Watch(after, interactive, reply))
            .await
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub fn is_busy(&self) -> bool {
        // A worker exiting on a database error does not clear durable work.
        self.busy.load(Ordering::Acquire)
    }

    pub async fn shutdown(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Command::Shutdown(tx)).await.is_ok() {
            let _ = rx.await;
        }
        self.busy.store(false, Ordering::Release);
    }
}

struct Actor {
    reset: watch::Sender<()>,
    roster: Roster,
    workspace: Option<Workspace>,
    provider: Provider,
    route: Option<Route>,
    store: Store,
    state: Snapshot,
    busy: Arc<AtomicBool>,
    events: broadcast::Sender<Event>,
    details: Details,
    updates: broadcast::Sender<Detail>,
}

fn has_work(state: &Snapshot) -> bool {
    state.turns.iter().any(|turn| !turn.status.is_finished())
}

impl Actor {
    async fn publish(&mut self, change: Change) -> Result<()> {
        let event = Event {
            seq: self.state.seq.checked_add(1).context("sequence overflow")?,
            change,
        };
        self.store.append(&self.state.id, &event).await?;
        self.state.apply(&event)?;
        self.busy.store(has_work(&self.state), Ordering::Release);
        // The picker follows lifecycle changes without refreshing for each token.
        if !matches!(
            event.change,
            Change::Delta { .. } | Change::Tool { .. } | Change::Usage { .. }
        ) {
            self.store.list_changes.send_replace(());
        }
        // No receivers is normal when the last terminal has left.
        let _ = self.events.send(event);
        Ok(())
    }

    async fn navigate(&mut self, seq: u64, target: String) -> Result<Option<String>> {
        ensure!(
            !has_work(&self.state),
            "wait for running and queued tasks before switching branches"
        );
        let (state, draft) = self
            .store
            .navigate(self.state.id.clone(), seq, target)
            .await?;
        self.state = state;
        self.reset.send_replace(());
        self.store.list_changes.send_replace(());
        Ok(draft)
    }
    async fn select(&mut self, choice: Choice) -> Result<()> {
        self.provider.check(self.route.as_ref())?;
        self.provider.validate_choice(&choice)?;
        if self.state.choice.as_ref() != Some(&choice) {
            self.publish(Change::Selected { choice }).await?;
        }
        Ok(())
    }

    async fn submit(&mut self, id: String, prompt: String) -> Result<Turn> {
        validate_prompt(&prompt)?;
        if let Some(existing) = self.store.turn(&self.state.id, &id).await? {
            ensure!(
                existing.prompt == prompt,
                "request ID already used with another prompt"
            );
            return Ok(existing);
        }
        ensure!(
            self.provider.route() == self.route.as_ref(),
            "session belongs to another provider, restore its settings or use 'xh new'"
        );
        if let Some(workspace) = &self.workspace {
            workspace.verify()?;
        }
        let turns = &self.state.turns;
        ensure!(
            turns.iter().filter(|t| t.status == Status::Queued).count() < MAX_QUEUED,
            "session queue full"
        );
        // Even repeated submit/cancel pairs must never evict an active turn
        // from the window restored from disk or sent to a new client.
        ensure!(
            turns.len() < MAX_TURNS || turns[0].status.is_finished(),
            "session window full, wait for the active turn"
        );
        self.publish(Change::Queued { id, prompt }).await?;
        self.state
            .turns
            .last()
            .cloned()
            .context("queued turn missing")
    }

    async fn steer(
        &mut self,
        active: Option<&mut Stream>,
        id: String,
        prompt: String,
    ) -> Result<()> {
        if self.store.guided(&self.state.id, &id, &prompt).await? {
            return Ok(());
        }
        if let Some(turn) = self.state.turns.iter().find(|t| t.id == id) {
            ensure!(
                turn.prompt == prompt,
                "request ID already used with another prompt"
            );
            return Ok(());
        }
        let direct = |s: &str| matches!(s.split_whitespace().next(), Some("/agent" | "/skill"));
        let stream = active.filter(|_| {
            self.route.is_some()
                && !direct(&prompt)
                && self
                    .state
                    .running()
                    .is_some_and(|t| !t.prompt.trim_start().starts_with("/agent "))
        });
        if let (Some(current), Some(st)) = (self.state.running(), stream.as_ref()) {
            ensure!(
                current.guidance.len() + st.pending.len() < 64
                    && current
                        .guidance
                        .iter()
                        .map(|g| g.prompt.len())
                        .sum::<usize>()
                        + self
                            .state
                            .turns
                            .iter()
                            .filter(|t| st.pending.contains(&t.id))
                            .map(|t| t.prompt.len())
                            .sum::<usize>()
                        + prompt.len()
                        <= 64 * 1024,
                "Current turn has too many updates. Use Alt+Enter to queue a new turn"
            );
        }
        let accepted = self.submit(id.clone(), prompt).await?;
        if accepted.status == Status::Queued
            && let Some(stream) = stream
        {
            stream.offer(id);
        }
        Ok(())
    }
    // Until the model takes an update, it is an ordinary durable queue entry.
    // A crash before the handoff leaves it runnable. The transaction that
    // moves it into the running turn also prevents a second submission.
    async fn take_input(
        &mut self,
        stream: &mut Stream,
    ) -> Result<(Vec<crate::protocol::Guidance>, String)> {
        let mut messages = vec![];
        for id in stream.drain() {
            let Some(queued) = self
                .state
                .turns
                .iter()
                .find(|t| t.id == id && t.status == Status::Queued)
            else {
                continue;
            };
            let current = self.state.running().context("turn ended")?;
            let input = crate::protocol::Guidance {
                id,
                prompt: queued.prompt.clone(),
                at: crate::protocol::Anchor {
                    offset: current.output.len(),
                    seq: self.state.seq,
                },
            };
            self.publish(Change::Guided {
                id: current.id.clone(),
                input: input.clone(),
            })
            .await?;
            messages.push(input);
        }
        Ok((
            messages,
            self.state.running().context("turn ended")?.output.clone(),
        ))
    }
    async fn withdraw(&mut self, id: String, operation: String) -> Result<()> {
        if self
            .state
            .turns
            .iter()
            .any(|t| t.id == id && t.status == Status::Queued)
        {
            return self.publish(Change::Withdrawn { id, operation }).await;
        }
        // A retry after a lost acknowledgement must refer to the same operation.
        ensure!(
            self.store
                .withdrawn(&self.state.id, &id, &operation)
                .await?,
            "Message is no longer queued"
        );
        Ok(())
    }

    async fn cancel(&mut self, id: String) -> Result<Turn> {
        let mut turn = self
            .store
            .turn(&self.state.id, &id)
            .await?
            .context("unknown turn")?;
        if !turn.status.is_finished() {
            self.publish(Change::Finished {
                id,
                status: Status::Cancelled,
                error: None,
            })
            .await?;
            turn.status = Status::Cancelled;
            turn.close_tools();
        }
        Ok(turn)
    }

    async fn watch(&self, after: Option<u64>, interactive: bool) -> Result<Subscription> {
        // The mailbox cannot commit a new event between reading the cursor
        // and registering this receiver.
        let replay = match after {
            Some(cursor) => self.store.replay(&self.state.id, cursor).await?,
            None => None,
        };
        Ok(Subscription {
            reset: self.reset.subscribe(),
            choice: self.state.choice.clone(),
            snapshot: replay.is_none().then(|| self.state.clone()),
            replay: replay.unwrap_or_default(),
            seq: self.state.seq,
            events: self.events.subscribe(),
            details: if interactive {
                self.details.visible(&self.state.turns)
            } else {
                vec![]
            },
            updates: self.updates.subscribe(),
        })
    }

    async fn interrupt(&mut self, id: String, reason: &str) -> Result<()> {
        self.publish(Change::Finished {
            id,
            status: Status::Interrupted,
            error: Some(reason.to_owned()),
        })
        .await
    }

    async fn run(mut self, mut rx: mpsc::Receiver<Command>) -> Result<()> {
        let mut active: Option<Stream> = None;
        let mut stop = None;
        loop {
            if active.is_none()
                && let Some(index) = self
                    .state
                    .turns
                    .iter()
                    .position(|t| t.status == Status::Queued)
            {
                self.publish(Change::Started {
                    id: self.state.turns[index].id.clone(),
                })
                .await?;
                // Only send a request after its start is durable. A replacement
                // actor interrupts running work instead of reissuing the POST.
                let (previous, pending) = self.state.turns.split_at(index);
                active = Some(self.provider.start(
                    self.route.as_ref(),
                    self.workspace.clone(),
                    self.roster.clone(),
                    previous,
                    &pending[0],
                    &self.details,
                ));
            }
            tokio::select! {
                (id, output) = Stream::next(&mut active) => {
                    let mut ack = None;
                    let current=self.state.running().context("output for inactive turn")?;
                    let at=crate::protocol::Anchor{offset:current.output.len(),seq:self.state.seq};
                    let change = match output {
                        Output::TakeInput(reply)=>{
                            let result=self.take_input(active.as_mut().context("missing stream")?).await.map_err(|e|e.to_string());
                            let _=reply.send(result);continue;
                        }
                        Output::Detail(kind,text,preview)=>{
                            let detail=Detail{turn:id,kind,text,at,preview};
                            self.details.push(detail.clone());
                            let _=self.updates.send(detail);
                            continue;
                        }
                        Output::Usage(context_tokens)=>{
                            if current.context_tokens==context_tokens{continue;}
                            Change::Usage{id:id.clone(),context_tokens}
                        }
                        Output::Text(text) => Change::Delta { id: id.clone(), text },
                        Output::Tool{mut step,committed}=>{
                            step.at=current.tools.iter().find(|s|s.index==step.index).map_or(at, |s|s.at);
                            ack=Some(committed);
                            Change::Tool{id:id.clone(),step}
                        }
                        Output::Finished(result) => {
                            active = None;
                            let error = result.err();
                            let status = if error.is_some() { Status::Interrupted } else { Status::Completed };
                            Change::Finished { id: id.clone(), status, error }
                        }
                    };
                    if let Err(error) = self.publish(change).await {
                        // Never expose an uncommitted chunk or repeat the job.
                        // If even the interruption cannot be saved, stop this
                        // actor. Its next owner will recover from the database.
                        eprintln!("session {}: cannot save output: {error}",self.state.id);
                        self.interrupt(id, "Could not save the response").await?;
                        Stream::stop(&mut active).await;
                    } else if let Some(ack) = ack {
                        let _ = ack.send(());
                    }
                }
                command = rx.recv() => match command {
                    Some(Command::Navigate(seq,target,reply))=>{let _=reply.send(self.navigate(seq,target).await);}
                    Some(Command::Select(choice,reply))=>{let _=reply.send(self.select(choice).await);}
                    Some(Command::Steer(id,prompt,reply))=>{let _=reply.send(self.steer(active.as_mut(),id,prompt).await);}
                    Some(Command::Submit(id, prompt, reply)) => { let _ = reply.send(self.submit(id, prompt).await); }
                    Some(Command::Withdraw(id,operation,reply))=> {
                        let result=self.withdraw(id.clone(),operation).await;
                        if result.is_ok() && let Some(stream)=active.as_mut(){stream.forget(&id);}
                        let _=reply.send(result);
                    }
                    Some(Command::Cancel(id, reply)) => {
                        let result = self.cancel(id.clone()).await;
                        if result.is_ok() && let Some(stream)=active.as_mut(){stream.forget(&id);}
                        if self.state.running().is_none() { Stream::stop(&mut active).await; }
                        let _ = reply.send(result);
                    }
                    Some(Command::Watch(after,interactive,reply)) => { let _ = reply.send(self.watch(after,interactive).await); }
                    Some(Command::Shutdown(reply)) => { stop = Some(reply); break; }
                    None => break,
                }
            }
        }
        Stream::stop(&mut active).await;
        drop(rx);
        if let Some(reply) = stop {
            let _ = reply.send(());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Change, Status};
    use std::time::Duration;

    async fn setup(id: &str) -> (tempfile::TempDir, Store, Session) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("sessions.sqlite3"))
            .await
            .unwrap();
        store.create(id, "test", None, None, None).await.unwrap();
        let session = Session::start(store.clone(), id.to_owned(), Provider::default())
            .await
            .unwrap();
        (dir, store, session)
    }

    #[tokio::test]
    async fn streams_prompt_echo_persisted_before_broadcast() {
        let (_dir, store, session) = setup("s1").await;
        let mut sub = session.subscribe(None, false).await.unwrap();
        assert!(sub.snapshot.is_some());
        assert!(sub.replay.is_empty());
        assert_eq!(sub.seq, 0);

        let turn = session
            .submit("a".into(), "你好，世界".into())
            .await
            .unwrap();
        assert_eq!(turn.prompt, "你好，世界");
        assert_eq!(turn.status, Status::Queued);

        let mut output = String::new();
        let mut last_seq = 0;
        let deadline = Duration::from_secs(5);
        let finished = tokio::time::timeout(deadline, async {
            loop {
                let event = sub.events.recv().await.unwrap();
                assert_eq!(event.seq, last_seq + 1);
                last_seq = event.seq;
                match event.change {
                    Change::Selected { .. } | Change::Guided { .. } | Change::Withdrawn { .. } => {
                        unreachable!()
                    }
                    Change::Queued { .. } => {}
                    Change::Usage { .. } => panic!("simulator has no usage"),
                    Change::Tool { .. } => panic!("the simulator should never use tools"),
                    Change::Started { id } => assert_eq!(id, "a"),
                    Change::Delta { id, text } => {
                        assert_eq!(id, "a");
                        output.push_str(&text);
                    }
                    Change::Finished { id, status, error } => {
                        assert!(error.is_none());
                        assert_eq!(id, "a");
                        assert_eq!(status, Status::Completed);
                        break;
                    }
                }
            }
        })
        .await;
        assert!(finished.is_ok(), "stream did not finish in time");
        assert_eq!(output, "你好，世界");

        let saved = store.turn("s1", "a").await.unwrap().unwrap();
        assert_eq!(saved.status, Status::Completed);
        assert_eq!(saved.output, "你好，世界");
        session.shutdown().await;
    }

    #[tokio::test]
    async fn submit_is_idempotent_and_queue_is_bounded() {
        let (_dir, _store, session) = setup("s2").await;
        let first = session.submit("t0".into(), "one".into()).await.unwrap();
        let again = session.submit("t0".into(), "one".into()).await.unwrap();
        assert_eq!(first.id, again.id);
        assert_eq!(again.prompt, "one");
        assert!(
            session
                .submit("t0".into(), "different".into())
                .await
                .is_err()
        );

        for i in 1..=MAX_QUEUED {
            session
                .submit(format!("t{i}"), format!("p{i}"))
                .await
                .unwrap();
        }
        assert!(session.submit("overflow".into(), "x".into()).await.is_err());
        let cancelled = session.cancel("t1".into()).await.unwrap();
        assert_eq!(cancelled.status, Status::Cancelled);
        let other = session.cancel("t2".into()).await.unwrap();
        assert_eq!(other.status, Status::Cancelled);
        session.submit("after".into(), "y".into()).await.unwrap();
        session.shutdown().await;
    }

    #[tokio::test]
    async fn cancel_only_affects_named_turn() {
        let (_dir, store, session) = setup("s3").await;
        session.submit("a".into(), "first".into()).await.unwrap();
        let cancelled = session.cancel("a".into()).await.unwrap();
        assert_eq!(cancelled.status, Status::Cancelled);
        assert!(session.cancel("missing".into()).await.is_err());

        let next = session.submit("b".into(), "second".into()).await.unwrap();
        assert_eq!(next.id, "b");
        // A repeated cancel for the old turn must not touch the new one.
        let stale = session.cancel("a".into()).await.unwrap();
        assert_eq!(stale.status, Status::Cancelled);
        let current = store.turn("s3", "b").await.unwrap().unwrap();
        assert!(!current.status.is_finished());
        session.shutdown().await;
    }

    #[tokio::test]
    async fn subscribe_replays_or_falls_back_to_snapshot() {
        let (_dir, _store, session) = setup("s4").await;
        let full = session.subscribe(None, false).await.unwrap();
        assert_eq!(full.snapshot.unwrap().id, "s4");
        assert!(full.replay.is_empty());

        let replayed = session.subscribe(Some(0), false).await.unwrap();
        assert!(replayed.snapshot.is_none());
        assert!(replayed.replay.is_empty());
        assert_eq!(replayed.seq, 0);

        let stale = session.subscribe(Some(99), false).await.unwrap();
        assert!(stale.snapshot.is_some());
        assert!(stale.replay.is_empty());
        session.shutdown().await;
    }

    #[tokio::test]
    async fn stalled_reader_does_not_block_publication_and_recovers_from_disk() {
        let (_dir, store, session) = setup("slow").await;
        let mut stalled = session.subscribe(None, false).await.unwrap();
        let mut live = session.subscribe(None, false).await.unwrap();
        let mut view = live.snapshot.take().unwrap();
        for n in 0..=LIVE_BUFFER {
            let id = format!("t{n}");
            session.submit(id.clone(), "round".into()).await.unwrap();
            session.cancel(id.clone()).await.unwrap();
            loop {
                let event = tokio::time::timeout(Duration::from_secs(2), live.events.recv())
                    .await
                    .unwrap()
                    .unwrap();
                view.apply(&event).unwrap();
                if matches!(event.change, Change::Finished { .. }) {
                    break;
                }
            }
        }
        assert!(matches!(
            stalled.events.recv().await,
            Err(broadcast::error::RecvError::Lagged(_))
        ));
        assert_eq!(
            view,
            session
                .subscribe(None, false)
                .await
                .unwrap()
                .snapshot
                .unwrap()
        );
        assert_eq!(view, store.load("slow").await.unwrap());
        assert_eq!(view.turns.len(), MAX_TURNS);
        let first = session.submit("t0".into(), "round".into()).await.unwrap();
        assert_eq!(first.status, Status::Cancelled);
        assert_eq!(
            view.seq,
            session.subscribe(Some(view.seq), false).await.unwrap().seq
        );
        session.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_finishes_pending_writes_and_rejects_new_work() {
        let (_dir, store, session) = setup("s5").await;
        session.submit("a".into(), "keep me".into()).await.unwrap();
        assert!(session.is_busy());
        session.shutdown().await;
        assert!(!session.is_busy());
        let saved = store.turn("s5", "a").await.unwrap().unwrap();
        assert_eq!(saved.prompt, "keep me");
        assert!(session.submit("b".into(), "late".into()).await.is_err());
    }
}
