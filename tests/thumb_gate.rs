// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nathan Kellenicki

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use comicstream::thumb::Gate;
use tempfile::tempdir;

/// A stand-in for decoding and resizing a page: takes a while, then leaves the
/// output file behind.
fn slow_write(out: PathBuf, runs: Arc<AtomicUsize>) -> impl FnOnce() -> anyhow::Result<()> {
    move || {
        runs.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(60));
        std::fs::write(&out, b"thumbnail")?;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_more_jobs_run_at_once_than_there_are_permits() {
    let dir = tempdir().unwrap();
    let gate = Gate::new(2);
    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));

    let mut tasks = Vec::new();
    for i in 0..8 {
        let out = dir.path().join(format!("{}.jpg", i));
        let (gate, running, peak) = (gate.clone(), running.clone(), peak.clone());
        tasks.push(tokio::spawn(async move {
            let made = out.clone();
            gate.generate(out, move || {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(40));
                std::fs::write(&made, b"thumbnail")?;
                running.fetch_sub(1, Ordering::SeqCst);
                Ok(())
            })
            .await
        }));
    }
    for t in tasks {
        t.await.unwrap().unwrap();
    }

    assert_eq!(peak.load(Ordering::SeqCst), 2);
    for i in 0..8 {
        assert!(dir.path().join(format!("{}.jpg", i)).exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_for_one_thumbnail_share_a_single_run() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("cover.jpg");
    let gate = Gate::new(4);
    let runs = Arc::new(AtomicUsize::new(0));

    let mut tasks = Vec::new();
    for _ in 0..6 {
        let (gate, out, runs) = (gate.clone(), out.clone(), runs.clone());
        tasks.push(tokio::spawn(async move {
            gate.generate(out.clone(), slow_write(out, runs)).await
        }));
    }
    for t in tasks {
        t.await.unwrap().unwrap();
    }

    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(out.exists());
}

#[tokio::test]
async fn an_existing_thumbnail_is_left_alone() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("cover.jpg");
    std::fs::write(&out, b"already here").unwrap();
    let runs = Arc::new(AtomicUsize::new(0));

    Gate::new(1)
        .generate(out.clone(), slow_write(out.clone(), runs.clone()))
        .await
        .unwrap();

    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&out).unwrap(), b"already here");
}

#[tokio::test]
async fn a_failed_job_reports_its_error_and_can_be_retried() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("cover.jpg");
    let gate = Gate::new(1);

    let err = gate
        .generate(out.clone(), || Err(anyhow!("corrupt page")))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("corrupt page"));
    assert!(!out.exists());

    // Neither the permit nor the per-thumbnail lock was left held.
    let runs = Arc::new(AtomicUsize::new(0));
    gate.generate(out.clone(), slow_write(out.clone(), runs.clone()))
        .await
        .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(out.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_finishes_after_its_caller_gives_up() {
    let dir = tempdir().unwrap();
    let out = dir.path().join("cover.jpg");
    let gate = Gate::new(1);
    let runs = Arc::new(AtomicUsize::new(0));

    // A client that hangs up while its thumbnail is being made.
    let caller = {
        let (gate, out, runs) = (gate.clone(), out.clone(), runs.clone());
        tokio::spawn(async move { gate.generate(out.clone(), slow_write(out, runs)).await })
    };
    while runs.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());

    // The next request for it waits for that run instead of starting another.
    gate.generate(out.clone(), slow_write(out.clone(), runs.clone()))
        .await
        .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    let deadline = Instant::now() + Duration::from_secs(2);
    while !out.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(out.exists());
}
