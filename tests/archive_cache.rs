// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nathan Kellenicki

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use comicstream::archive::{self, Cache};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

fn write_cbz(path: &Path, pages: &[(&str, &[u8])]) {
    let mut zip = ZipWriter::new(File::create(path).unwrap());
    for (name, data) in pages {
        zip.start_file(*name, SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap();
}

fn same_book(a: &Arc<dyn archive::Book>, b: &Arc<dyn archive::Book>) -> bool {
    std::ptr::eq(Arc::as_ptr(a) as *const (), Arc::as_ptr(b) as *const ())
}

#[test]
fn repeat_lookups_reuse_the_opened_archive() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("book.cbz");
    write_cbz(&path, &[("1.jpg", b"one")]);

    let cache = Cache::new(4);
    let first = cache.get_or_open("hash", &path).unwrap();
    let second = cache.get_or_open("hash", &path).unwrap();
    assert!(same_book(&first, &second));
}

#[test]
fn a_moved_book_is_reopened_at_its_new_path() {
    let dir = tempdir().unwrap();
    let before = dir.path().join("a").join("book.cbz");
    let after = dir.path().join("b").join("book.cbz");
    fs::create_dir_all(before.parent().unwrap()).unwrap();
    fs::create_dir_all(after.parent().unwrap()).unwrap();
    write_cbz(&before, &[("1.jpg", b"one"), ("2.jpg", b"two")]);

    // Same bytes, so the same content hash, before and after the move. The
    // cache used to hand back the archive opened at the old path, and every
    // page read then failed until the server was restarted.
    let cache = Cache::new(4);
    let opened = cache.get_or_open("hash", &before).unwrap();
    assert_eq!(opened.read_page(1).unwrap().0, b"two");

    fs::rename(&before, &after).unwrap();

    let reopened = cache.get_or_open("hash", &after).unwrap();
    assert!(!same_book(&opened, &reopened));
    assert_eq!(reopened.read_page(1).unwrap().0, b"two");

    // And the new location is what stays cached.
    let again = cache.get_or_open("hash", &after).unwrap();
    assert!(same_book(&reopened, &again));
}
