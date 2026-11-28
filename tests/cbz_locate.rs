// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nathan Kellenicki

//! A `Cbz` notes where each page sits in the archive when it is opened, so
//! serving a page needn't read the archive's directory again. These tests
//! cover the ways that remembered position could go wrong.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use comicstream::archive::{self, stream, PageData, RawPage};
use tempfile::tempdir;
use tokio::io::AsyncReadExt;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

fn write_cbz(path: &Path, entries: &[(&str, CompressionMethod, &[u8])]) {
    let mut zip = ZipWriter::new(File::create(path).unwrap());
    for (name, method, data) in entries {
        let opts = SimpleFileOptions::default().compression_method(*method);
        zip.start_file(*name, opts).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap();
}

fn raw_page(book: &dyn archive::Book, index: usize) -> RawPage {
    match book.open_page(index).unwrap().data {
        PageData::Raw(raw) => raw,
        PageData::Buffered(_) => panic!("page {} was buffered, expected a raw range", index),
    }
}

async fn read_all(raw: RawPage) -> Vec<u8> {
    let mut out = Vec::new();
    stream::open(raw)
        .await
        .unwrap()
        .read_to_end(&mut out)
        .await
        .unwrap();
    out
}

fn patterned(len: usize, step: usize) -> Vec<u8> {
    (0..len).map(|i| ((i / step) % 251) as u8).collect()
}

#[tokio::test]
async fn every_page_streams_from_its_remembered_position() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("book.cbz");
    let pages: Vec<Vec<u8>> = (1..=6).map(|i| patterned(20_000 * i, 7 * i)).collect();
    // Written out of order, and alternating between the two encodings, so a
    // position attached to the wrong page after sorting would show up.
    write_cbz(
        &path,
        &[
            ("03.jpg", CompressionMethod::Deflated, &pages[2]),
            ("01.jpg", CompressionMethod::Stored, &pages[0]),
            ("06.jpg", CompressionMethod::Stored, &pages[5]),
            ("notes.txt", CompressionMethod::Stored, b"not a page"),
            ("02.jpg", CompressionMethod::Deflated, &pages[1]),
            ("05.jpg", CompressionMethod::Deflated, &pages[4]),
            ("04.jpg", CompressionMethod::Stored, &pages[3]),
        ],
    );

    let book = archive::open(&path).unwrap();
    assert_eq!(book.page_count(), 6);
    for (i, want) in pages.iter().enumerate() {
        // Twice: the second read must not depend on anything the first used up.
        assert_eq!(&read_all(raw_page(book.as_ref(), i)).await, want);
        assert_eq!(&read_all(raw_page(book.as_ref(), i)).await, want);
    }
}

#[tokio::test]
async fn an_archive_rewritten_in_place_is_read_afresh() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("book.cbz");
    let old = patterned(30_000, 3);
    write_cbz(&path, &[("01.jpg", CompressionMethod::Stored, &old)]);

    let book = archive::open(&path).unwrap();
    assert_eq!(read_all(raw_page(book.as_ref(), 0)).await, old);

    // Same path and page name, but everything about where the page sits has
    // changed. Offsets remembered from the first open now point into the
    // middle of unrelated data.
    let padding = patterned(50_000, 11);
    let new = patterned(80_000, 5);
    write_cbz(
        &path,
        &[
            ("00-padding.bin", CompressionMethod::Stored, &padding),
            ("01.jpg", CompressionMethod::Deflated, &new),
        ],
    );

    assert_eq!(read_all(raw_page(book.as_ref(), 0)).await, new);
}

#[test]
fn a_deleted_archive_is_an_error_not_a_stale_answer() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("book.cbz");
    write_cbz(&path, &[("01.jpg", CompressionMethod::Stored, b"page")]);

    let book = archive::open(&path).unwrap();
    fs::remove_file(&path).unwrap();

    assert!(book.open_page(0).is_err());
}
