// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nathan Kellenicki

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use comicstream::{db, hash, scan};
use sqlx::SqlitePool;
use tempfile::{tempdir, TempDir};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

fn cbz_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, data) in entries {
        zip.start_file(*name, SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

struct Library {
    _dir: TempDir,
    root: std::path::PathBuf,
    data: std::path::PathBuf,
    pool: SqlitePool,
}

impl Library {
    async fn new() -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("library");
        let data = dir.path().join("data");
        fs::create_dir_all(root.join("Series")).unwrap();
        fs::create_dir_all(&data).unwrap();
        let pool = db::open(&data.join("comicstream.db")).await.unwrap();
        Self {
            // The scanner expects the canonical root, as main.rs hands it.
            root: root.canonicalize().unwrap(),
            data,
            pool,
            _dir: dir,
        }
    }

    fn write(&self, relative: &str, bytes: &[u8]) {
        File::create(self.root.join(relative))
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    async fn scan(&self) {
        scan::scan(&self.pool, &self.root, None, &self.data, false, 300)
            .await
            .unwrap();
    }

    /// `(name, page_count, hash)` of every listed book, by name.
    async fn books(&self) -> Vec<(String, i64, String)> {
        sqlx::query_as("SELECT name, page_count, hash FROM book ORDER BY name")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }
}

fn file_hash(path: &Path) -> String {
    hash::file_hash(path).unwrap()
}

#[tokio::test]
async fn books_are_listed_with_their_page_count_and_content_hash() {
    let lib = Library::new().await;
    lib.write(
        "Series/Issue 1.cbz",
        &cbz_bytes(&[("1.jpg", b"a"), ("2.jpg", b"b"), ("info.txt", b"c")]),
    );

    lib.scan().await;

    let want_hash = file_hash(&lib.root.join("Series/Issue 1.cbz"));
    assert_eq!(lib.books().await, [("Issue 1".to_string(), 2, want_hash)]);
}

#[tokio::test]
async fn a_half_copied_book_is_skipped_then_picked_up_once_complete() {
    let lib = Library::new().await;
    let whole = cbz_bytes(&[("1.jpg", &[7u8; 4096]), ("2.jpg", &[9u8; 4096])]);
    lib.write("Series/Issue 1.cbz", &cbz_bytes(&[("1.jpg", b"a")]));
    // What a scan sees when it runs while the file is still arriving: the
    // start of an archive, without the directory that sits at its end.
    lib.write("Series/Issue 2.cbz", &whole[..whole.len() / 2]);

    // The broken file doesn't fail the scan or hide the good one.
    lib.scan().await;
    let names: Vec<String> = lib.books().await.into_iter().map(|b| b.0).collect();
    assert_eq!(names, ["Issue 1"]);

    lib.write("Series/Issue 2.cbz", &whole);
    lib.scan().await;
    let books = lib.books().await;
    assert_eq!(books.len(), 2);
    assert_eq!(books[1].0, "Issue 2");
    assert_eq!(books[1].1, 2);
    assert_eq!(books[1].2, file_hash(&lib.root.join("Series/Issue 2.cbz")));
}

#[tokio::test]
async fn an_archive_without_images_is_not_listed() {
    let lib = Library::new().await;
    lib.write("Series/Extras.zip", &cbz_bytes(&[("readme.txt", b"hello")]));

    lib.scan().await;

    assert!(lib.books().await.is_empty());
}

#[tokio::test]
async fn a_changed_book_gets_its_new_hash_and_page_count() {
    let lib = Library::new().await;
    lib.write("Series/Issue 1.cbz", &cbz_bytes(&[("1.jpg", b"a")]));
    lib.scan().await;
    let before = lib.books().await;

    // A different size, so the change is seen even within the same second.
    lib.write(
        "Series/Issue 1.cbz",
        &cbz_bytes(&[("1.jpg", b"a"), ("2.jpg", b"bb"), ("3.jpg", b"ccc")]),
    );
    lib.scan().await;
    let after = lib.books().await;

    assert_eq!(after.len(), 1);
    assert_eq!(after[0].1, 3);
    assert_ne!(after[0].2, before[0].2);
    assert_eq!(after[0].2, file_hash(&lib.root.join("Series/Issue 1.cbz")));
}
