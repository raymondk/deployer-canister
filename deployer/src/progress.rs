//! What each deployment has done so far, kept for whoever started it to read.
//!
//! `deploy` answers with an id before any of the work is done. The work then
//! runs over many messages, and everything `icp-project` reports on the way —
//! the events `icp deploy` draws its progress display from — is appended to
//! that deployment's record here, where `status` reads it.
//!
//! The records live on the heap: they are for following a deployment while it
//! runs and shortly after, and do not survive an upgrade of the deployer.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;

use candid::{CandidType, Principal};
use icp_events::{EventKind as Reported, OutputStream, StepOutcome, TaskId, TaskOutcome};
use icp_project::operations::task::Task;

pub type DeployId = u64;

/// Deployments remembered at once. Past this, starting one forgets the oldest
/// that has finished.
const KEPT_DEPLOYMENTS: usize = 16;

/// Events remembered for one deployment. Past this the oldest are forgotten.
const KEPT_EVENTS: usize = 10_000;

/// Events one `status` answer holds at most, to stay well within the size of
/// a reply. A reader asks again from `next` for the rest.
const EVENTS_PER_ANSWER: usize = 500;

#[derive(CandidType, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
    Info,
}

#[derive(CandidType, Clone, Debug, PartialEq, Eq)]
pub enum Completion {
    Succeeded,
    Failed(String),
    Skipped(String),
}

#[derive(CandidType, Clone, Debug, PartialEq, Eq)]
pub enum EventKind {
    TaskStarted { parent: Option<u64>, name: String, canister: Option<String> },
    StepStarted { number: u32, total: u32, label: String },
    Output { stream: Stream, line: String },
    Progress { position: u64 },
    StepCompleted { succeeded: bool },
    TaskCompleted(Completion),
}

#[derive(CandidType, Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// Nanoseconds since the epoch.
    pub time: u64,
    /// The task this is about. Tasks are numbered from 0 in the order they
    /// started, and nest: see `TaskStarted::parent`.
    pub task: u64,
    pub kind: EventKind,
}

/// A line for the canister's log.
impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{} ", self.task)?;
        match &self.kind {
            EventKind::TaskStarted { name, canister: Some(canister), .. } => {
                write!(f, "started: {name} {canister}")
            }
            EventKind::TaskStarted { name, .. } => write!(f, "started: {name}"),
            EventKind::StepStarted { number, total, label } => {
                write!(f, "step {number}/{total}: {label}")
            }
            EventKind::Output { stream: Stream::Stderr, line } => write!(f, "[stderr] {line}"),
            EventKind::Output { line, .. } => write!(f, "{line}"),
            EventKind::Progress { position } => write!(f, "at {position}"),
            EventKind::StepCompleted { succeeded: true } => write!(f, "step succeeded"),
            EventKind::StepCompleted { succeeded: false } => write!(f, "step failed"),
            EventKind::TaskCompleted(Completion::Succeeded) => write!(f, "succeeded"),
            EventKind::TaskCompleted(Completion::Failed(message)) => write!(f, "failed: {message}"),
            EventKind::TaskCompleted(Completion::Skipped(reason)) => write!(f, "skipped: {reason}"),
        }
    }
}

/// Turns the events of one deploy into the ones kept here.
///
/// `icp-events` identifies tasks with ids it does not let anyone read as
/// numbers, so tasks are numbered again, in the order they are first seen.
#[derive(Default)]
pub struct Translator {
    numbers: BTreeMap<TaskId, u64>,
}

impl Translator {
    fn number(&mut self, task: TaskId) -> u64 {
        let next = self.numbers.len() as u64;
        *self.numbers.entry(task).or_insert(next)
    }

    /// `None` for what a deploy in a canister never reports.
    pub fn translate(&mut self, time: u64, event: icp_events::Event<Task>) -> Option<Event> {
        let task = self.number(event.task_id);
        let kind = match event.kind {
            Reported::TaskStarted { parent, task } => EventKind::TaskStarted {
                parent: parent.map(|parent| self.number(parent)),
                canister: task.presentation().canister().map(str::to_owned),
                name: name(task),
            },
            Reported::StepStarted { number, total, label } => {
                EventKind::StepStarted { number: number as u32, total: total as u32, label }
            }
            // Only script steps run commands, and a bundle has none.
            Reported::CommandStarted { .. } => return None,
            Reported::Output { stream, line } => EventKind::Output {
                stream: match stream {
                    OutputStream::Stdout => Stream::Stdout,
                    OutputStream::Stderr => Stream::Stderr,
                    OutputStream::Info => Stream::Info,
                },
                line,
            },
            Reported::Progress { position } => EventKind::Progress { position },
            Reported::StepCompleted { outcome } => {
                EventKind::StepCompleted { succeeded: matches!(outcome, StepOutcome::Succeeded) }
            }
            Reported::TaskCompleted { outcome } => EventKind::TaskCompleted(match outcome {
                TaskOutcome::Succeeded { .. } => Completion::Succeeded,
                TaskOutcome::Failed { message, causes } => {
                    let mut failure = message;
                    for cause in causes {
                        failure.push_str(": ");
                        failure.push_str(&cause);
                    }
                    Completion::Failed(failure)
                }
                TaskOutcome::Skipped { reason } => Completion::Skipped(reason),
            }),
        };
        Some(Event { time, task, kind })
    }
}

/// What kind of work a task is; for a phase, its title.
fn name(task: Task) -> String {
    match task {
        Task::Phase(phase) => phase.title,
        Task::Build(_) => "build".to_owned(),
        Task::Sync(_) => "sync".to_owned(),
        Task::Create(_) => "create".to_owned(),
        Task::Install(_) => "install".to_owned(),
        Task::UpdateSettings(_) => "update settings".to_owned(),
        Task::UpdateEnvironmentVariables(_) => "update environment variables".to_owned(),
        Task::CandidCheck(_) => "candid check".to_owned(),
        Task::SnapshotTransfer(_) => "snapshot transfer".to_owned(),
    }
}

#[derive(CandidType, Clone, Debug, PartialEq, Eq)]
pub enum State {
    Running,
    /// The id of each of the project's canisters, by name.
    Succeeded(Vec<(String, Principal)>),
    Failed(String),
}

#[derive(CandidType, Debug)]
pub struct Status {
    pub state: State,
    /// The events from the index asked for onwards, oldest first.
    pub events: Vec<Event>,
    /// The index to ask from next time to get only what is new.
    pub next: u64,
}

struct Deployment {
    state: State,
    /// The index of the oldest event still kept.
    first: u64,
    events: VecDeque<Event>,
}

#[derive(Default)]
pub struct Deployments {
    next_id: DeployId,
    kept: BTreeMap<DeployId, Deployment>,
}

impl Deployments {
    /// Starts the record of a new deployment.
    pub fn begin(&mut self) -> DeployId {
        while self.kept.len() >= KEPT_DEPLOYMENTS {
            let finished = self.kept.iter().find(|(_, d)| d.state != State::Running);
            let Some((&oldest, _)) = finished else { break };
            self.kept.remove(&oldest);
        }
        let id = self.next_id;
        self.next_id += 1;
        self.kept.insert(
            id,
            Deployment { state: State::Running, first: 0, events: VecDeque::new() },
        );
        id
    }

    pub fn record(&mut self, id: DeployId, event: Event) {
        let Some(deployment) = self.kept.get_mut(&id) else { return };
        if deployment.events.len() >= KEPT_EVENTS {
            deployment.events.pop_front();
            deployment.first += 1;
        }
        deployment.events.push_back(event);
    }

    pub fn is_running(&self, id: DeployId) -> bool {
        self.kept.get(&id).is_some_and(|d| d.state == State::Running)
    }

    pub fn finish(&mut self, id: DeployId, state: State) {
        if let Some(deployment) = self.kept.get_mut(&id) {
            deployment.state = state;
        }
    }

    /// The state of a deployment and its events from index `from` onwards, or
    /// `None` for a deployment that never was or has been forgotten.
    pub fn status(&self, id: DeployId, from: u64) -> Option<Status> {
        let deployment = self.kept.get(&id)?;
        let from = from.max(deployment.first);
        let skip = usize::try_from(from - deployment.first).unwrap_or(usize::MAX);
        let events: Vec<Event> =
            deployment.events.iter().skip(skip).take(EVENTS_PER_ANSWER).cloned().collect();
        let next = if events.is_empty() {
            // Asked from past the end: there is nothing to skip over.
            deployment.first + deployment.events.len() as u64
        } else {
            from + events.len() as u64
        };
        Some(Status { state: deployment.state.clone(), events, next })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(n: u64) -> Event {
        Event {
            time: n,
            task: 0,
            kind: EventKind::Output { stream: Stream::Stdout, line: n.to_string() },
        }
    }

    fn times(status: &Status) -> Vec<u64> {
        status.events.iter().map(|e| e.time).collect()
    }

    #[test]
    fn a_reader_gets_only_what_is_new() {
        let mut deployments = Deployments::default();
        let id = deployments.begin();
        deployments.record(id, line(0));
        deployments.record(id, line(1));

        let first = deployments.status(id, 0).unwrap();
        assert_eq!(times(&first), [0, 1]);
        assert_eq!(first.state, State::Running);

        let nothing_new = deployments.status(id, first.next).unwrap();
        assert!(nothing_new.events.is_empty());
        assert_eq!(nothing_new.next, first.next);

        deployments.record(id, line(2));
        deployments.finish(id, State::Failed("no".to_owned()));
        let rest = deployments.status(id, first.next).unwrap();
        assert_eq!(times(&rest), [2]);
        assert_eq!(rest.state, State::Failed("no".to_owned()));
    }

    #[test]
    fn a_long_record_is_read_in_several_answers_and_loses_its_oldest_events() {
        let mut deployments = Deployments::default();
        let id = deployments.begin();
        let recorded = KEPT_EVENTS as u64 + 10;
        for n in 0..recorded {
            deployments.record(id, line(n));
        }

        let mut next = 0;
        let mut read = Vec::new();
        loop {
            let status = deployments.status(id, next).unwrap();
            if status.events.is_empty() {
                break;
            }
            assert!(status.events.len() <= EVENTS_PER_ANSWER);
            read.extend(times(&status));
            next = status.next;
        }
        assert_eq!(read, (10..recorded).collect::<Vec<_>>());
        assert_eq!(next, recorded);
    }

    #[test]
    fn old_finished_deployments_are_forgotten_and_running_ones_are_not() {
        let mut deployments = Deployments::default();
        let running = deployments.begin();
        let finished = deployments.begin();
        deployments.finish(finished, State::Succeeded(Vec::new()));
        for _ in 0..KEPT_DEPLOYMENTS {
            let id = deployments.begin();
            deployments.finish(id, State::Succeeded(Vec::new()));
        }

        assert!(deployments.is_running(running));
        assert!(deployments.status(finished, 0).is_none());
        assert!(deployments.status(u64::MAX, 0).is_none());
    }
}
