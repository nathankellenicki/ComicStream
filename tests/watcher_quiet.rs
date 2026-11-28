// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nathan Kellenicki

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use comicstream::watcher::{wait_for_quiet, Settled};

const QUIET: Duration = Duration::from_millis(150);
const LONG: Duration = Duration::from_secs(30);

/// Send `count` items `gap` apart from another thread, the way change events
/// keep arriving while a file is being copied in.
fn drip(tx: mpsc::Sender<u32>, count: u32, gap: Duration) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for i in 0..count {
            if tx.send(i).is_err() {
                return;
            }
            thread::sleep(gap);
        }
    })
}

#[test]
fn silence_settles_after_one_quiet_period() {
    let (_tx, rx) = mpsc::channel::<u32>();
    let started = Instant::now();

    let settled = wait_for_quiet(&rx, QUIET, LONG, |_| panic!("nothing was sent"));

    assert_eq!(settled, Settled::Quiet);
    assert!(started.elapsed() >= QUIET);
    assert!(started.elapsed() < LONG);
}

#[test]
fn a_burst_is_waited_out_and_settles_once() {
    let (tx, rx) = mpsc::channel::<u32>();
    let gap = Duration::from_millis(30);
    let sender = drip(tx.clone(), 8, gap);
    let started = Instant::now();

    let mut seen = Vec::new();
    let settled = wait_for_quiet(&rx, QUIET, LONG, |i| seen.push(i));
    let took = started.elapsed();
    sender.join().unwrap();

    // Every item arrived inside the quiet window of the one before it, so none
    // of them ended the wait: it lasted for the whole burst plus one quiet
    // period after its last item.
    assert_eq!(settled, Settled::Quiet);
    assert_eq!(seen, (0..8).collect::<Vec<_>>());
    assert!(took >= gap * 7 + QUIET, "returned after only {:?}", took);
}

#[test]
fn endless_activity_is_cut_off_at_the_time_limit() {
    let (tx, rx) = mpsc::channel::<u32>();
    let sender = drip(tx.clone(), 200, Duration::from_millis(20));
    let limit = Duration::from_millis(400);
    let started = Instant::now();

    let mut seen = 0;
    let settled = wait_for_quiet(&rx, QUIET, limit, |_| seen += 1);
    let took = started.elapsed();
    drop(rx);
    sender.join().unwrap();

    assert_eq!(settled, Settled::TimedOut);
    assert!(seen > 0);
    assert!(took >= limit, "returned after only {:?}", took);
    assert!(took < limit * 4, "took {:?}", took);
}

#[test]
fn a_dropped_sender_is_reported() {
    let (tx, rx) = mpsc::channel::<u32>();
    tx.send(1).unwrap();
    drop(tx);

    let mut seen = Vec::new();
    let settled = wait_for_quiet(&rx, QUIET, LONG, |i| seen.push(i));

    assert_eq!(settled, Settled::Closed);
    assert_eq!(seen, vec![1]);
}
