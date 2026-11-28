// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nathan Kellenicki

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use notify_debouncer_full::notify::{RecursiveMode, Watcher};
use notify_debouncer_full::{new_debouncer, DebounceEventResult};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Longest a rescan is held back by a library that never goes quiet, so
/// constant activity in one corner can't keep new books elsewhere from showing
/// up.
const MAX_HOLD: Duration = Duration::from_secs(60);

/// How [`wait_for_quiet`] came to return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// Nothing arrived for a full quiet period.
    Quiet,
    /// Items were still arriving when the time limit ran out.
    TimedOut,
    /// The sending side went away.
    Closed,
}

/// Block until `rx` has been silent for `quiet`, or `max_wait` has passed.
/// Everything received in the meantime is handed to `on_item`.
///
/// This is what turns a file being copied in, which produces change events for
/// as long as the copy runs, into one rescan at the end rather than one per
/// batch of events.
pub fn wait_for_quiet<T>(
    rx: &Receiver<T>,
    quiet: Duration,
    max_wait: Duration,
    mut on_item: impl FnMut(T),
) -> Settled {
    let deadline = Instant::now() + max_wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Settled::TimedOut;
        }
        match rx.recv_timeout(quiet.min(left)) {
            Ok(item) => on_item(item),
            // The wait was cut short by the deadline, not by a full quiet period.
            Err(RecvTimeoutError::Timeout) if left < quiet => return Settled::TimedOut,
            Err(RecvTimeoutError::Timeout) => return Settled::Quiet,
            Err(RecvTimeoutError::Disconnected) => return Settled::Closed,
        }
    }
}

/// Log a batch's errors; report whether it carried any change events.
fn has_events(res: DebounceEventResult) -> bool {
    match res {
        Ok(events) => !events.is_empty(),
        Err(errs) => {
            for e in errs {
                warn!("watcher error: {}", e);
            }
            false
        }
    }
}

pub fn spawn(library: PathBuf, debounce: Duration, tx: mpsc::Sender<()>) -> Result<()> {
    let (sync_tx, sync_rx) = std::sync::mpsc::channel::<DebounceEventResult>();

    // The debouncer only batches events; it hands over a batch every tick for
    // as long as a file keeps changing, so it can't tell us when a copy has
    // finished. `wait_for_quiet` below does that, over the full `debounce`
    // window. Batching over a quarter of the window keeps the gaps between
    // batches during a copy well inside it, and the total delay after the last
    // change close to `debounce`.
    let mut debouncer = new_debouncer(debounce / 4, None, move |res| {
        let _ = sync_tx.send(res);
    })
    .context("creating filesystem debouncer")?;

    debouncer
        .watcher()
        .watch(&library, RecursiveMode::Recursive)
        .with_context(|| format!("watching {}", library.display()))?;

    info!(
        library = %library.display(),
        debounce_ms = debounce.as_millis() as u64,
        "watcher started"
    );

    let max_hold = MAX_HOLD.max(debounce * 4);

    std::thread::spawn(move || {
        let _keep_alive = debouncer;
        while let Ok(res) = sync_rx.recv() {
            if !has_events(res) {
                continue;
            }

            let settled = wait_for_quiet(&sync_rx, debounce, max_hold, |res| {
                has_events(res);
            });
            if settled == Settled::Closed {
                break;
            }

            debug!(?settled, "watcher: triggering rescan");
            match tx.try_send(()) {
                Ok(_) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    debug!("watcher: rescan already pending");
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    warn!("watcher: scan channel closed, exiting");
                    break;
                }
            }
        }
    });

    Ok(())
}
