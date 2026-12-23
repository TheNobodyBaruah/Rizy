use harness_ai::Message;
use harness_route::Pin;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// How many queued messages are delivered at a time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QueueMode {
    /// One, then the model answers.
    #[default]
    OneAtATime,
    /// Everything that is waiting.
    All,
}

/// When a queued message will be delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// During the current run, unless that ends early.
    ThisRun,
    /// The agent is idle, so not before the next run.
    NextRun,
}

/// Talks to an agent from outside, also while it runs.
#[derive(Clone, Debug, Default)]
pub struct Handle(Arc<Mutex<State>>);

#[derive(Debug, Default)]
struct State {
    running: bool,
    steering: VecDeque<Message>,
    follow_ups: VecDeque<Message>,
    session_pin: Option<Pin>,
}

impl Handle {
    /// Queues a message for the model's next turn: after the current tool batch, never inside it.
    pub fn steer(&self, message: impl Into<Message>) -> Delivery {
        let mut state = self.lock();
        state.steering.push_back(message.into());
        state.delivery()
    }

    /// Queues a message for when the agent would otherwise go idle.
    pub fn follow_up(&self, message: impl Into<Message>) -> Delivery {
        let mut state = self.lock();
        state.follow_ups.push_back(message.into());
        state.delivery()
    }

    /// Sets the model for every later turn of this session; `None` clears it. A turn that has
    /// started keeps its model.
    pub fn set_session_pin(&self, pin: Option<Pin>) {
        self.lock().session_pin = pin;
    }

    pub(crate) fn session_pin(&self) -> Option<Pin> {
        self.lock().session_pin.clone()
    }

    pub(crate) fn set_running(&self, running: bool) {
        self.lock().running = running;
    }

    pub(crate) fn has_steering(&self) -> bool {
        !self.lock().steering.is_empty()
    }

    pub(crate) fn take_steering(&self, mode: QueueMode) -> Vec<Message> {
        take(&mut self.lock().steering, mode)
    }

    pub(crate) fn take_follow_ups(&self, mode: QueueMode) -> Vec<Message> {
        take(&mut self.lock().follow_ups, mode)
    }

    /// Goes idle if nothing is queued. Checking and going idle are one step, so a message
    /// arriving at this moment is either delivered or reported as waiting for the next run.
    pub(crate) fn try_idle(&self) -> bool {
        let mut state = self.lock();
        let idle = state.steering.is_empty() && state.follow_ups.is_empty();
        state.running &= !idle;
        idle
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    fn delivery(&self) -> Delivery {
        if self.running {
            Delivery::ThisRun
        } else {
            Delivery::NextRun
        }
    }
}

fn take(queue: &mut VecDeque<Message>, mode: QueueMode) -> Vec<Message> {
    let count = match mode {
        QueueMode::OneAtATime => queue.len().min(1),
        QueueMode::All => queue.len(),
    };
    queue.drain(..count).collect()
}
