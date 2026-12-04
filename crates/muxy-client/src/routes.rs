//! Per-channel streams the connection's reader hands to their owners.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};

use muxy_protocol::ChannelId;

/// An event of a channel's stream.
pub(crate) trait StreamEvent {
    /// The stream ends with it.
    fn ends(&self) -> bool;
    /// The end told when the connection is lost.
    fn lost(reason: &str) -> Self;
}

/// Where the connection's reader delivers each channel's stream.
pub(crate) struct Routes<E> {
    state: Mutex<RouteState<E>>,
}

impl<E> Default for Routes<E> {
    fn default() -> Self {
        Self {
            state: Mutex::new(RouteState {
                sinks: HashMap::new(),
                unclaimed: HashMap::new(),
                closed: HashSet::new(),
                lost: None,
            }),
        }
    }
}

struct RouteState<E> {
    sinks: HashMap<ChannelId, Sender<E>>,
    /// What arrived before its channel was claimed. The server's window bounds it.
    unclaimed: HashMap<ChannelId, Vec<E>>,
    /// Channel numbers are never reused, so late data for these is dropped.
    closed: HashSet<ChannelId>,
    /// The connection ended, and why: a stream claimed afterwards ends at once.
    lost: Option<&'static str>,
}

impl<E: StreamEvent> Routes<E> {
    fn lock(&self) -> MutexGuard<'_, RouteState<E>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn deliver(&self, channel: ChannelId, event: E) {
        let mut state = self.lock();
        if state.closed.contains(&channel) {
            return;
        }
        let ends = event.ends();
        if let Some(sink) = state.sinks.get(&channel) {
            let _ = sink.send(event);
            if ends {
                state.sinks.remove(&channel);
                state.closed.insert(channel);
            }
        } else {
            state.unclaimed.entry(channel).or_default().push(event);
        }
    }

    pub(crate) fn claim(&self, channel: ChannelId) -> Receiver<E> {
        let (sink, events) = mpsc::channel();
        let mut state = self.lock();
        if let Some(reason) = state.lost {
            let _ = sink.send(E::lost(reason));
            state.closed.insert(channel);
            return events;
        }
        let mut ended = false;
        for event in state.unclaimed.remove(&channel).unwrap_or_default() {
            ended |= event.ends();
            let _ = sink.send(event);
        }
        if ended {
            state.closed.insert(channel);
        } else {
            state.sinks.insert(channel, sink);
        }
        events
    }

    pub(crate) fn is_released(&self, channel: ChannelId) -> bool {
        self.lock().closed.contains(&channel)
    }

    pub(crate) fn release(&self, channel: ChannelId) {
        let mut state = self.lock();
        state.sinks.remove(&channel);
        state.unclaimed.remove(&channel);
        state.closed.insert(channel);
    }

    /// The connection is gone: every stream ends.
    pub(crate) fn disconnected(&self) {
        let mut state = self.lock();
        let reason = "The connection to the server was lost.";
        state.lost = Some(reason);
        for (channel, sink) in std::mem::take(&mut state.sinks) {
            let _ = sink.send(E::lost(reason));
            state.closed.insert(channel);
        }
        state.unclaimed.clear();
    }
}
