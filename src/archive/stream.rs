// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Nathan Kellenicki

//! Turns a [`RawPage`] into an `AsyncRead` of the page's decoded bytes, reading
//! the archive a chunk at a time so memory per request stays at a few buffers
//! no matter how large the page is.

use std::io::{self, SeekFrom};
use std::pin::Pin;

use flate2::{Decompress, FlushDecompress, Status};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tracing::warn;

use super::{Encoding, RawPage};

/// Size of the read, inflate and pipe buffers.
pub const CHUNK: usize = 64 * 1024;

/// Open a reader over the page's decoded bytes.
///
/// It yields exactly `raw.len` bytes for a well-formed entry. A truncated or
/// corrupt one ends early instead: by then the response is already under way,
/// so the failure reaches the client as a body shorter than its
/// `Content-Length` rather than as an error status.
pub async fn open(raw: RawPage) -> io::Result<Pin<Box<dyn AsyncRead + Send>>> {
    let mut file = tokio::fs::File::open(&raw.path).await?;
    file.seek(SeekFrom::Start(raw.offset)).await?;
    let src = file.take(raw.compressed_len);

    match raw.encoding {
        Encoding::Stored => Ok(Box::pin(src)),
        Encoding::Deflate => {
            // The pipe holds one chunk, so the inflating task only runs as fast
            // as the client reads, and it parks (holding no thread) while the
            // client is slow. Dropping the reader ends it with a broken pipe.
            let (reader, writer) = tokio::io::duplex(CHUNK);
            tokio::spawn(async move {
                match inflate(src, writer, raw.len, raw.crc32).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {}
                    Err(e) => warn!(
                        "streaming page at offset {} of {} failed: {}",
                        raw.offset,
                        raw.path.display(),
                        e
                    ),
                }
            });
            Ok(Box::pin(reader))
        }
    }
}

/// Inflate a raw DEFLATE stream from `src` into `dst`, writing at most `len`
/// bytes so an entry that understates its size can't expand without bound.
async fn inflate<R, W>(mut src: R, mut dst: W, len: u64, crc32: u32) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut inflater = Decompress::new(false);
    let mut hasher = crc32fast::Hasher::new();
    let mut input = vec![0u8; CHUNK];
    let mut output = vec![0u8; CHUNK];
    let (mut start, mut end) = (0, 0);
    let mut remaining = len;

    while remaining > 0 {
        if start == end {
            start = 0;
            end = src.read(&mut input).await?;
        }
        let cap = remaining.min(output.len() as u64) as usize;
        let (in_before, out_before) = (inflater.total_in(), inflater.total_out());
        let status = inflater
            .decompress(
                &input[start..end],
                &mut output[..cap],
                FlushDecompress::None,
            )
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let consumed = (inflater.total_in() - in_before) as usize;
        let produced = (inflater.total_out() - out_before) as usize;
        start += consumed;

        if produced > 0 {
            hasher.update(&output[..produced]);
            dst.write_all(&output[..produced]).await?;
            remaining -= produced as u64;
        }
        if status == Status::StreamEnd {
            break;
        }
        // Input is only ever empty here at end of file, so no progress means
        // the data ran out before the stream did.
        if consumed == 0 && produced == 0 {
            break;
        }
    }

    if remaining > 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("deflate stream ended {} bytes short", remaining),
        ));
    }
    // Too late to withhold the bytes, but a mismatch (corruption, or an entry
    // that decodes to more than it declared) is still worth a log line.
    if hasher.finalize() != crc32 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "crc32 mismatch"));
    }
    Ok(())
}
