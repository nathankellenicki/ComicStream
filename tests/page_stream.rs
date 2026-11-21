// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nathan Kellenicki

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use comicstream::archive::{self, stream, Encoding, PageData, RawPage};
use tempfile::tempdir;
use tokio::io::AsyncReadExt;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// Deterministic bytes that don't compress, standing in for JPEG data.
fn noise(len: usize, mut seed: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
        .collect()
}

/// Bytes that compress well, so the inflated output spans many more chunks
/// than the input does.
fn repetitive(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i / 97) % 251) as u8).collect()
}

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

#[tokio::test]
async fn streamed_pages_match_the_buffered_read() {
    let stored = noise(300_000, 1);
    let deflated = repetitive(1_500_000);
    let deflated_noise = noise(200_000, 2);
    let dir = tempdir().unwrap();
    let path = dir.path().join("book.cbz");
    write_cbz(
        &path,
        &[
            ("01.jpg", CompressionMethod::Stored, &stored),
            ("02.png", CompressionMethod::Deflated, &deflated),
            ("03.jpg", CompressionMethod::Deflated, &deflated_noise),
            ("04.gif", CompressionMethod::Stored, &[]),
            ("notes.txt", CompressionMethod::Stored, b"not a page"),
        ],
    );

    let book = archive::open(&path).unwrap();
    assert_eq!(book.page_count(), 4);

    let expected: [(&[u8], Encoding, &str); 4] = [
        (&stored, Encoding::Stored, "image/jpeg"),
        (&deflated, Encoding::Deflate, "image/png"),
        (&deflated_noise, Encoding::Deflate, "image/jpeg"),
        (&[], Encoding::Stored, "image/gif"),
    ];
    for (i, (bytes, encoding, mime)) in expected.into_iter().enumerate() {
        let page = book.open_page(i).unwrap();
        assert_eq!(page.mime, mime, "page {}", i);
        let raw = match page.data {
            PageData::Raw(raw) => raw,
            PageData::Buffered(_) => panic!("page {} was buffered", i),
        };
        assert_eq!(raw.encoding, encoding, "page {}", i);
        assert_eq!(raw.len, bytes.len() as u64, "page {}", i);

        let streamed = read_all(raw).await;
        assert!(streamed == bytes, "page {} streamed bytes differ", i);
        assert!(
            book.read_page(i).unwrap().0 == bytes,
            "page {} buffered bytes differ",
            i
        );
    }
}

#[tokio::test]
async fn stream_stops_at_the_declared_length() {
    // An entry that decodes to more than it declares must not be able to push
    // out more bytes than the Content-Length (and MAX_PAGE_BYTES check) allowed.
    let data = repetitive(1_000_000);
    let dir = tempdir().unwrap();
    let path = dir.path().join("book.cbz");
    write_cbz(&path, &[("01.png", CompressionMethod::Deflated, &data)]);
    let book = archive::open(&path).unwrap();

    let mut raw = raw_page(&*book, 0);
    raw.len = 70_000;
    let streamed = read_all(raw).await;
    assert!(streamed == data[..70_000], "expected the first 70000 bytes");
}

#[tokio::test]
async fn overstated_length_ends_short_instead_of_hanging() {
    let data = repetitive(200_000);
    let dir = tempdir().unwrap();
    let path = dir.path().join("book.cbz");
    write_cbz(&path, &[("01.png", CompressionMethod::Deflated, &data)]);
    let book = archive::open(&path).unwrap();

    let mut raw = raw_page(&*book, 0);
    raw.len += 500;
    let streamed = read_all(raw).await;
    assert!(streamed == data, "expected exactly the real bytes");
}

#[tokio::test]
async fn truncated_deflate_data_ends_short() {
    let data = noise(400_000, 3);
    let dir = tempdir().unwrap();
    let path = dir.path().join("book.cbz");
    write_cbz(&path, &[("01.jpg", CompressionMethod::Deflated, &data)]);
    let book = archive::open(&path).unwrap();

    let mut raw = raw_page(&*book, 0);
    raw.compressed_len /= 2;
    let streamed = read_all(raw).await;
    assert!(!streamed.is_empty() && streamed.len() < data.len());
    assert!(
        streamed == data[..streamed.len()],
        "prefix should be intact"
    );
}

#[tokio::test]
async fn corrupt_deflate_data_never_exceeds_the_declared_length() {
    let data = repetitive(600_000);
    let dir = tempdir().unwrap();
    let path = dir.path().join("book.cbz");
    write_cbz(&path, &[("01.png", CompressionMethod::Deflated, &data)]);
    let book = archive::open(&path).unwrap();
    let raw = raw_page(&*book, 0);

    // Scribble over the middle of the compressed data, leaving the zip
    // structures around it valid.
    let mut bytes = fs::read(&path).unwrap();
    let mid = (raw.offset + raw.compressed_len / 2) as usize;
    for b in &mut bytes[mid..mid + 64] {
        *b ^= 0xA5;
    }
    fs::write(&path, &bytes).unwrap();

    let streamed = read_all(raw.clone()).await;
    assert!(streamed.len() as u64 <= raw.len);
}
