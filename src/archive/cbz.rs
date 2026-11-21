// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nathan Kellenicki

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use zip::{CompressionMethod, ZipArchive};

use crate::natsort;

use super::{image_mime, Book, Encoding, Page, PageData, PageEntry, RawPage, MAX_PAGE_BYTES};

pub struct Cbz {
    path: PathBuf,
    pages: Vec<PageEntry>,
}

impl Cbz {
    pub fn open(path: &Path) -> Result<Self> {
        let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mut zip = ZipArchive::new(BufReader::new(f))?;

        let mut pages: Vec<PageEntry> = Vec::new();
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
                pages.push(PageEntry { name, mime });
            }
        }

        pages.sort_by(|a, b| natsort::cmp(&a.name, &b.name));

        Ok(Self {
            path: path.to_path_buf(),
            pages,
        })
    }
}

impl Book for Cbz {
    fn page_count(&self) -> usize {
        self.pages.len()
    }

    fn read_page(&self, index: usize) -> Result<(Vec<u8>, &'static str)> {
        let entry = self
            .pages
            .get(index)
            .ok_or_else(|| anyhow!("page index {} out of range", index))?;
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
        let entry = self
            .pages
            .get(index)
            .ok_or_else(|| anyhow!("page index {} out of range", index))?;
        let f = File::open(&self.path)?;
        let mut zip = ZipArchive::new(BufReader::new(f))?;
        let i = zip
            .index_for_name(&entry.name)
            .ok_or_else(|| anyhow!("CBZ entry {} not found", entry.name))?;

        // `by_index_raw` resolves where the entry's data starts without setting
        // up a decompressor, which is all a streamed response needs.
        let raw = {
            let zf = zip.by_index_raw(i)?;
            let encoding = match zf.compression() {
                CompressionMethod::Stored => Some(Encoding::Stored),
                CompressionMethod::Deflated => Some(Encoding::Deflate),
                _ => None,
            };
            encoding
                .filter(|_| !zf.encrypted())
                .map(|encoding| RawPage {
                    path: self.path.clone(),
                    offset: zf.data_start(),
                    compressed_len: zf.compressed_size(),
                    // A stored entry is exactly the bytes on disk, so trust their
                    // count over the separately declared uncompressed size.
                    len: match encoding {
                        Encoding::Stored => zf.compressed_size(),
                        Encoding::Deflate => zf.size(),
                    },
                    crc32: zf.crc32(),
                    encoding,
                })
        };

        match raw {
            Some(raw) => {
                if raw.len > MAX_PAGE_BYTES {
                    return Err(anyhow!(
                        "CBZ entry {} declares {} bytes (> MAX_PAGE_BYTES {})",
                        entry.name,
                        raw.len,
                        MAX_PAGE_BYTES
                    ));
                }
                Ok(Page {
                    mime: entry.mime,
                    data: PageData::Raw(raw),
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
