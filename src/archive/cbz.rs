// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nathan Kellenicki

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{anyhow, Context, Result};
use zip::read::ZipFile;
use zip::{CompressionMethod, ZipArchive};

use crate::natsort;

use super::{image_mime, Book, Encoding, Page, PageData, PageEntry, RawPage, MAX_PAGE_BYTES};

pub struct Cbz {
    path: PathBuf,
    pages: Vec<CbzPage>,
    /// The archive file as it was when `pages` was read from it.
    stamp: Option<Stamp>,
}

struct CbzPage {
    entry: PageEntry,
    /// Where the page's bytes sit in the archive, when they can be streamed
    /// from there. Resolved once at open so serving a page doesn't have to
    /// read the archive's directory again.
    location: Option<Location>,
}

#[derive(Clone, Copy)]
struct Location {
    offset: u64,
    compressed_len: u64,
    len: u64,
    crc32: u32,
    encoding: Encoding,
}

/// Enough of a file's metadata to notice it being replaced or rewritten.
#[derive(PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
}

impl Stamp {
    fn of(meta: &std::fs::Metadata) -> Option<Self> {
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok()?,
        })
    }
}

/// Describe an entry as a byte range of the archive file, if it is stored in a
/// way that can be streamed straight from there.
fn locate(zf: &ZipFile<'_>) -> Option<Location> {
    let encoding = match zf.compression() {
        CompressionMethod::Stored => Encoding::Stored,
        CompressionMethod::Deflated => Encoding::Deflate,
        _ => return None,
    };
    if zf.encrypted() {
        return None;
    }
    Some(Location {
        offset: zf.data_start(),
        compressed_len: zf.compressed_size(),
        // A stored entry is exactly the bytes on disk, so trust their count
        // over the separately declared uncompressed size.
        len: match encoding {
            Encoding::Stored => zf.compressed_size(),
            Encoding::Deflate => zf.size(),
        },
        crc32: zf.crc32(),
        encoding,
    })
}

impl Cbz {
    pub fn open(path: &Path) -> Result<Self> {
        let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let stamp = f.metadata().ok().as_ref().and_then(Stamp::of);
        let mut zip = ZipArchive::new(BufReader::new(f))?;

        let mut pages: Vec<CbzPage> = Vec::new();
        for i in 0..zip.len() {
            let entry = zip.by_index(i)?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().to_string();
            if let Some(mime) = image_mime(&name) {
                if entry.size() > MAX_PAGE_BYTES {
                    return Err(anyhow!(
                        "CBZ entry {} declares {} bytes (> MAX_PAGE_BYTES {})",
                        name,
                        entry.size(),
                        MAX_PAGE_BYTES
                    ));
                }
                let location = locate(&entry);
                pages.push(CbzPage {
                    entry: PageEntry { name, mime },
                    location,
                });
            }
        }

        pages.sort_by(|a, b| natsort::cmp(&a.entry.name, &b.entry.name));

        Ok(Self {
            path: path.to_path_buf(),
            pages,
            stamp,
        })
    }

    fn page(&self, index: usize) -> Result<&CbzPage> {
        self.pages
            .get(index)
            .ok_or_else(|| anyhow!("page index {} out of range", index))
    }

    /// Whether the archive file is still the one `pages` was read from. Costs a
    /// single `stat`, against re-reading the whole directory.
    fn unchanged(&self) -> bool {
        self.stamp.is_some()
            && std::fs::metadata(&self.path)
                .ok()
                .as_ref()
                .and_then(Stamp::of)
                == self.stamp
    }

    /// Look the entry up in the archive as it is on disk right now.
    fn locate_now(&self, entry: &PageEntry) -> Result<Option<Location>> {
        let f = File::open(&self.path)?;
        let mut zip = ZipArchive::new(BufReader::new(f))?;
        let i = zip
            .index_for_name(&entry.name)
            .ok_or_else(|| anyhow!("CBZ entry {} not found", entry.name))?;
        // `by_index_raw` resolves where the entry's data starts without setting
        // up a decompressor, which is all a streamed response needs.
        let zf = zip.by_index_raw(i)?;
        Ok(locate(&zf))
    }
}

impl Book for Cbz {
    fn page_count(&self) -> usize {
        self.pages.len()
    }

    fn read_page(&self, index: usize) -> Result<(Vec<u8>, &'static str)> {
        let entry = &self.page(index)?.entry;
        let f = File::open(&self.path)?;
        let mut zip = ZipArchive::new(BufReader::new(f))?;
        let zf = zip.by_name(&entry.name)?;
        // Cap decompressed bytes regardless of what the entry's local header
        // claimed at open time. `take(MAX_PAGE_BYTES + 1)` lets us detect the
        // overflow case below.
        let mut buf = Vec::new();
        zf.take(MAX_PAGE_BYTES + 1).read_to_end(&mut buf)?;
        if buf.len() as u64 > MAX_PAGE_BYTES {
            return Err(anyhow!(
                "CBZ entry {} expanded past MAX_PAGE_BYTES",
                entry.name
            ));
        }
        Ok((buf, entry.mime))
    }

    fn open_page(&self, index: usize) -> Result<Page> {
        let page = self.page(index)?;
        let entry = &page.entry;

        // The offsets noted at open are only good for the file they were read
        // from. If it has been rewritten since (same path, so the cache still
        // hands out this `Cbz`), fall back to what the archive says now.
        let location = if self.unchanged() {
            page.location
        } else {
            self.locate_now(entry)?
        };

        match location {
            Some(at) => {
                if at.len > MAX_PAGE_BYTES {
                    return Err(anyhow!(
                        "CBZ entry {} declares {} bytes (> MAX_PAGE_BYTES {})",
                        entry.name,
                        at.len,
                        MAX_PAGE_BYTES
                    ));
                }
                Ok(Page {
                    mime: entry.mime,
                    data: PageData::Raw(RawPage {
                        path: self.path.clone(),
                        offset: at.offset,
                        compressed_len: at.compressed_len,
                        len: at.len,
                        crc32: at.crc32,
                        encoding: at.encoding,
                    }),
                })
            }
            // Anything else (an encrypted entry, another compression method)
            // goes through the zip crate, which reports what it can't handle.
            None => {
                let (bytes, mime) = self.read_page(index)?;
                Ok(Page {
                    mime,
                    data: PageData::Buffered(bytes),
                })
            }
        }
    }
}
