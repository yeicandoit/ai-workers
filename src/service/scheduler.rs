//! Each outstanding future owns one supervisor turn OR one worker call. A ticket
//! keeps its slot across a review, but not while waiting for a human or Jira.
use super::{
    integrations::Jira,
    store::{find, State, Store},
    Config,
};
use ai_workers::{
    agents::{Agents, Next, Run, TicketResult, WorkerStep},
    Issue,
};
use anyhow::{ensure, Context, Result};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::{
    task::JoinSet,
    time::{interval, sleep, MissedTickBehavior},
};

const SLOTS: usize = 3;
const POLL: Duration = Duration::from_millis(250);
struct Ticket {
    issue: Issue,
    agents: Agents,
}
enum Event {
    Stop(String, State, &'static str, bool),
    Decision(Ticket, Run, Next),
    Report(Ticket, Result<WorkerStep>),
}
async fn decide(t: Ticket, mut run: Run) -> Event {
    let next = t.agents.decide(&t.issue, &mut run).await;
    Event::Decision(t, run, next)
}

fn admit(
    store: &Store,
    cfg: &Arc<Config>,
    calls: &mut JoinSet<Event>,
    ready: HashSet<String>,
    timeout: Duration,
) -> Result<()> {
    // ready is advisory and its order is not FIFO. Only select registered local
    // jobs, in admission order. The external atomic claim is the final gate.
    let keys = store.read(|jobs| {
        Ok(jobs
            .iter()
            .filter(|j| {
                j.state == State::Queued
                    && j.bead_pending.is_empty()
                    && j.bead.as_ref().is_some_and(|id| ready.contains(id))
            })
            .take(SLOTS - calls.len())
            .map(|j| j.issue.key.clone())
            .collect::<Vec<_>>())
    })?;
    for key in keys {
        store.edit(|jobs| {
            let j = find(jobs, &key)?;
            j.claim_confirmed = false;
            j.transition(State::Running, "Claiming task.", false);
            Ok(())
        })?;
        let job = store.job(&key)?;
        let id = job.bead.context("missing Beads binding")?;
        let cfg = Arc::clone(cfg);
        calls.spawn(async move {
            if cfg.beads().claim(&id).await.is_err() {
                return Event::Stop(
                    key,
                    State::Review,
                    "Claim not confirmed. Check Beads ownership; no worker started.",
                    false,
                );
            }
            match cfg.agents(&job.issue, &id, timeout) {
                Ok(agents) => {
                    decide(
                        Ticket {
                            issue: job.issue,
                            agents,
                        },
                        job.run,
                    )
                    .await
                }
                Err(_) => Event::Stop(
                    key,
                    State::Failed,
                    "Cannot initialize the authorized workspace or tools.",
                    true,
                ),
            }
        });
    }
    Ok(())
}

fn finish(store: &Store, calls: &mut JoinSet<Event>, event: Event) -> Result<()> {
    match event {
        Event::Stop(key, state, detail, sync) => store.edit(|jobs| {
            find(jobs, &key)?.transition(state, detail, sync);
            Ok(())
        }),
        Event::Decision(t, run, next) => {
            store.edit(|jobs| {
                let j = find(jobs, &t.issue.key)?;
                j.claim_confirmed = true;
                j.run = run; // In particular: commit Working BEFORE any editable subprocess starts.
                match &next {
                    Next::Work(_) => j.detail = "Worker dispatched.".into(),
                    Next::Ask(q) => j.transition(State::NeedsInput, q.prompt, true),
                    Next::End(TicketResult::Completed(s)) => j.transition(State::Resolved, s, true),
                    Next::End(TicketResult::Failed(s)) => j.transition(State::Failed, s, true),
                    Next::End(TicketResult::NeedsInput(s)) => j.transition(State::Review, s, true),
                }
                Ok(())
            })?;
            if let Next::Work(assignment) = next {
                calls.spawn(async move {
                    let result = t.agents.work(assignment).await;
                    Event::Report(t, result)
                });
            }
            Ok(())
        }
        Event::Report(t, result) => {
            let usable = result.is_ok();
            store.edit(|jobs| {
                let j = find(jobs, &t.issue.key)?;
                match result {
                    Ok(step) => {
                        j.run.record(step);
                        j.detail = "Worker report received; awaiting supervisor decision.".into();
                    }
                    Err(_) => {
                        j.transition(State::Failed, &j.run.worker_failed().into_comment(), true)
                    }
                }
                Ok(())
            })?;
            if usable {
                let run = store.job(&t.issue.key)?.run;
                calls.spawn(decide(t, run));
            }
            Ok(())
        }
    }
}

async fn dispatch(store: &Store, cfg: &Arc<Config>, timeout: Duration) -> Result<()> {
    let mut calls = JoinSet::new();
    let mut queries = JoinSet::new();
    let mut tick = interval(POLL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            Some(done) = calls.join_next(), if !calls.is_empty() => {
                finish(store, &mut calls, done.context("execution task stopped unexpectedly")?)?;
                if calls.len() < SLOTS { tick.reset_immediately(); }
            },
            Some(result) = queries.join_next(), if !queries.is_empty() => {
                match result.context("ready query stopped unexpectedly")? {
                    Ok(ids) => admit(store, cfg, &mut calls, ids, timeout)?,
                    Err(_) => {
                        eprintln!("ai-workers: Beads ready unavailable; queued work retained");
                        tick.reset_after(Duration::from_secs(5));
                    }
                }
            },
            _ = tick.tick() => {
                if calls.len() < SLOTS
                    && queries.is_empty()
                    && store.read(|jobs| {
                        Ok(jobs.iter().any(|j| {
                            j.state == State::Queued && j.bead_pending.is_empty()
                        }))
                    })?
                {
                    let bd = cfg.beads(); queries.spawn(async move { bd.ready().await });
                }
            }
        }
    }
}

// Two independent consumers. A transition and its pending notification are in
// the same local commit; a lost acknowledgment only rechecks the target state.
enum Target<'a> {
    Beads,
    Jira(&'a Jira),
}
async fn notify(store: &Store, cfg: &Config, target: Target<'_>) -> Result<()> {
    loop {
        let pending = store.read(|jobs| {
            Ok(jobs
                .iter()
                .filter_map(|j| {
                    let event = match target {
                        Target::Beads => j.bead_pending.front(),
                        Target::Jira(_) => j.jira_pending.front(),
                    }?;
                    Some((j.issue.key.clone(), j.bead.clone(), *event))
                })
                .collect::<Vec<_>>())
        })?;
        let mut progress = false;
        let mut failed = false;
        for (key, bead, state) in pending {
            let ok = match target {
                Target::Beads => {
                    cfg.beads()
                        .state(
                            bead.as_deref().context("missing Beads binding")?,
                            state.as_str(),
                        )
                        .await
                }
                Target::Jira(jira) => jira.sync(&key, state.as_str()).await,
            };
            if ok.is_err() {
                failed = true;
                continue;
            }
            store.edit(|jobs| {
                let j = find(jobs, &key)?;
                let queue = match target {
                    Target::Beads => &mut j.bead_pending,
                    Target::Jira(_) => &mut j.jira_pending,
                };
                ensure!(
                    queue.pop_front() == Some(state),
                    "unexpected notification order"
                );
                Ok(())
            })?;
            progress = true;
        }
        if failed {
            sleep(Duration::from_secs(5)).await;
        } else if !progress {
            sleep(POLL).await;
        }
    }
}

pub(super) async fn serve(
    store: Store,
    cfg: Arc<Config>,
    jira: Option<Jira>,
    timeout: Duration,
) -> Result<()> {
    tokio::try_join!(
        dispatch(&store, &cfg, timeout),
        notify(&store, &cfg, Target::Beads),
        async {
            match jira.as_ref() {
                Some(j) => notify(&store, &cfg, Target::Jira(j)).await,
                None => std::future::pending().await,
            }
        }
    )?;
    Ok(())
}

#[cfg(test)]
#[path = "outbox_tests.rs"]
mod outbox_tests;
