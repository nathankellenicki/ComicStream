// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nathan Kellenicki

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use image::imageops::FilterType;
use image::ImageFormat;
use parking_lot::Mutex;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

use crate::archive::MAX_PAGE_BYTES;

const COVER_WIDTH: u32 = 400;
pub const MAX_PAGE_THUMB_WIDTH: u32 = 1600;

/// The only page-thumbnail widths that are ever generated.
///
/// Requested widths are snapped onto this ladder instead of being honoured
/// exactly. Every distinct width is a permanent file in the cache plus a full
/// decode-and-resize, so honouring arbitrary values lets a single client fill
/// the disk and burn CPU just by iterating `width=`. Six rungs cover phone,
/// tablet and desktop-retina sizes while bounding the cache at six variants per
/// page instead of MAX_PAGE_THUMB_WIDTH of them.
pub const PAGE_THUMB_WIDTHS: &[u32] = &[150, 300, 600, 900, 1200, MAX_PAGE_THUMB_WIDTH];

/// Snap a requested width onto [`PAGE_THUMB_WIDTHS`].
///
/// Rounds *up* to the next rung so a client never gets something blurrier than
/// it asked for, and caps at [`MAX_PAGE_THUMB_WIDTH`]. A request for 0 lands on
/// the smallest rung, which also keeps degenerate zero-width resizes out of the
/// encoder.
pub fn snap_width(requested: u32) -> u32 {
    PAGE_THUMB_WIDTHS
        .iter()
        .copied()
        .find(|w| *w >= requested)
        .unwrap_or(MAX_PAGE_THUMB_WIDTH)
}
/// Cap on decoded pixel area. This is a *secondary* guard: `image` 0.25 already
/// applies `Limits::default()` (512 MiB `max_alloc`) inside `load_from_memory`
/// and reserves against it before allocating, so a decompression bomb is capped
/// there first. This bound is tighter and expressed in pixels rather than bytes;
/// the *input* is separately gated by MAX_PAGE_BYTES.
const MAX_PIXELS: u64 = 64 * 1024 * 1024;

/// Rations thumbnail generation.
///
/// Making a thumbnail decodes a whole page, which takes a core for a moment and
/// tens of megabytes (far more for a huge scan). Requests arrive in bursts: a
/// client opening a folder of new books asks for every cover at once. Left
/// alone, each would decode at the same time; the gate lets only as many run as
/// it has permits, and makes requests for the *same* thumbnail wait for the one
/// already being made instead of repeating the work.
pub struct Gate {
    permits: Semaphore,
    /// One lock per thumbnail currently being generated or waited for.
    in_flight: Mutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>,
}

impl Gate {
    pub fn new(max_concurrent: usize) -> Arc<Self> {
        Arc::new(Self {
            permits: Semaphore::new(max_concurrent.max(1)),
            in_flight: Mutex::new(HashMap::new()),
        })
    }

    /// Run `job`, which must create `out`, unless `out` already exists by the
    /// time it is this caller's turn.
    ///
    /// The work runs in its own task, so a caller that goes away (a client
    /// hanging up mid-request) neither cancels a half-made thumbnail nor frees
    /// its permit while the decode is still running.
    pub async fn generate<F>(self: &Arc<Self>, out: PathBuf, job: F) -> Result<()>
    where
        F: FnOnce() -> Result<()> + Send + 'static,
    {
        let gate = Arc::clone(self);
        tokio::spawn(async move {
            let lock = gate.lock_for(&out);
            let result = {
                let _same_thumbnail = lock.lock().await;
                if out.exists() {
                    Ok(())
                } else {
                    let _permit = gate.permits.acquire().await;
                    match tokio::task::spawn_blocking(job).await {
                        Ok(result) => result,
                        Err(e) => Err(anyhow!("thumbnail task failed: {}", e)),
                    }
                }
            };
            gate.release(&out, lock);
            result
        })
        .await
        .map_err(|e| anyhow!("thumbnail task failed: {}", e))?
    }

    fn lock_for(&self, out: &Path) -> Arc<AsyncMutex<()>> {
        self.in_flight
            .lock()
            .entry(out.to_path_buf())
            .or_default()
            .clone()
    }

    /// Forget `out`'s lock once nobody else holds it. Handles are only cloned
    /// under the map's mutex, so the count can't change while it is checked.
    fn release(&self, out: &Path, lock: Arc<AsyncMutex<()>>) {
        let mut in_flight = self.in_flight.lock();
        if Arc::strong_count(&lock) == 2 {
            in_flight.remove(out);
        }
    }
}

pub fn cache_path(data_dir: &Path, hash: &str) -> PathBuf {
    data_dir.join("thumbs").join(format!("{}.jpg", hash))
}

pub fn page_thumb_path(data_dir: &Path, hash: &str, page_index: usize, width: u32) -> PathBuf {
    data_dir
        .join("page_thumbs")
        .join(hash)
        .join(format!("{}_{}.jpg", page_index, width))
}

pub fn ensure_thumbnail(data_dir: &Path, hash: &str, source_bytes: &[u8]) -> Result<PathBuf> {
    let out = cache_path(data_dir, hash);
    if out.exists() {
        return Ok(out);
    }
    write_resized(&out, source_bytes, COVER_WIDTH)?;
    Ok(out)
}

pub fn ensure_page_thumbnail(
    data_dir: &Path,
    hash: &str,
    page_index: usize,
    width: u32,
    source_bytes: &[u8],
) -> Result<PathBuf> {
    let out = page_thumb_path(data_dir, hash, page_index, width);
    if out.exists() {
        return Ok(out);
    }
    write_resized(&out, source_bytes, width)?;
    Ok(out)
}

fn write_resized(out: &Path, source_bytes: &[u8], width: u32) -> Result<()> {
    if source_bytes.len() as u64 > MAX_PAGE_BYTES {
        return Err(anyhow!(
            "thumbnail source {} bytes exceeds MAX_PAGE_BYTES",
            source_bytes.len()
        ));
    }

    let parent = out
        .parent()
        .ok_or_else(|| anyhow!("thumbnail output path {} has no parent", out.display()))?;
    std::fs::create_dir_all(parent)?;

    let img = image::load_from_memory(source_bytes)?;
    if u64::from(img.width()) * u64::from(img.height()) > MAX_PIXELS {
        return Err(anyhow!(
            "decoded image {}x{} exceeds MAX_PIXELS",
            img.width(),
            img.height()
        ));
    }
    let resized = if img.width() > width {
        let h = img.height() as f32 * (width as f32 / img.width() as f32);
        img.resize(width, h as u32, FilterType::Triangle)
    } else {
        img
    };

    let mut buf = Cursor::new(Vec::new());
    resized.write_to(&mut buf, ImageFormat::Jpeg)?;

    // Write to a unique sibling temp file then atomically rename. Without this,
    // concurrent generators for the same destination race: writer B's
    // truncate-on-create can land between writer A's write completion and A's
    // response read, exposing a 0-byte file to the client.
    let tmp = tmp_path_for(out);
    let cleanup = TmpGuard(&tmp);
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&buf.into_inner())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, out)?;
    std::mem::forget(cleanup);
    Ok(())
}

fn tmp_path_for(out: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name: OsString = out.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}.{}", std::process::id(), n));
    out.with_file_name(name)
}

/// Removes a temp file if `write_resized` fails partway through. Forgotten on
/// the success path so the rename target isn't deleted.
struct TmpGuard<'a>(&'a Path);

impl Drop for TmpGuard<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}
