use std::{
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};

use tracing::warn;

use crate::{feed::Observation, wire::MAX_FUTURE_DRIFT_SECS};

pub struct Latest(Mutex<Inbox>);

#[derive(Default)]
struct Slot {
    pending: Option<Observation>,
    retired_through: Option<u64>,
}

pub(super) struct Inbox {
    slots: Vec<Slot>,
    last_received: Option<Instant>,
    last_new: Option<Instant>,
    coalesced: usize,
}

impl Inbox {
    pub(super) fn pending(&self, index: usize) -> Option<&Observation> {
        self.slots[index].pending.as_ref()
    }
}

impl Latest {
    pub fn new(count: usize) -> Self {
        Self(Mutex::new(Inbox {
            slots: (0..count).map(|_| Slot::default()).collect(),
            last_received: None,
            last_new: None,
            coalesced: 0,
        }))
    }

    pub fn record(&self, observations: impl IntoIterator<Item = (usize, Observation)>) {
        let mut observations = observations.into_iter().peekable();
        if observations.peek().is_none() {
            return;
        }

        let max_timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .map(|now| (now + Duration::from_secs(MAX_FUTURE_DRIFT_SECS)).as_nanos());
        let mut inbox = self.lock();
        let now = Instant::now();
        inbox.last_received = Some(now);
        for (index, observation) in observations {
            let timestamp = observation.timestamp_ns();
            if max_timestamp.is_some_and(|max| u128::from(timestamp) > max) {
                warn!(
                    feed_index = index,
                    timestamp_ns = timestamp,
                    "Ignoring future observation"
                );
                continue;
            }
            let slot = &mut inbox.slots[index];
            let retired = slot.retired_through.is_some_and(|last| timestamp <= last);
            let superseded = slot
                .pending
                .as_ref()
                .is_some_and(|pending| timestamp <= pending.timestamp_ns());
            if retired || superseded {
                continue;
            }
            let replaced = slot.pending.replace(observation).is_some();
            inbox.coalesced += usize::from(replaced);
            inbox.last_new = Some(now);
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Inbox> {
        self.0.lock().expect("publisher inbox poisoned")
    }

    /// Forgets observations that executed or were individually rejected.
    pub(super) fn retire(&self, observations: impl IntoIterator<Item = (usize, u64)>) {
        let mut inbox = self.lock();
        for (index, timestamp) in observations {
            let slot = &mut inbox.slots[index];
            slot.retired_through = slot.retired_through.max(Some(timestamp));
            // Keep a newer observation that arrived while this batch was in flight.
            if slot
                .pending
                .as_ref()
                .is_some_and(|pending| pending.timestamp_ns() <= timestamp)
            {
                slot.pending = None;
            }
        }
    }

    pub(super) fn report(&self) {
        let mut inbox = self.lock();
        let coalesced = std::mem::take(&mut inbox.coalesced);
        let last_received_ms = inbox.last_received.map(|at| at.elapsed().as_millis());
        let last_new_ms = inbox.last_new.map(|at| at.elapsed().as_millis());
        drop(inbox);
        tracing::info!(
            coalesced,
            ?last_received_ms,
            ?last_new_ms,
            "Oracle observations"
        );
    }
}
