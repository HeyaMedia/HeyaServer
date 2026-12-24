//! Blocks of network files that FFmpeg asks for again. Every conversion process
//! opens its source anew: the header, the index (an MP4 `moov` box or Matroska
//! cues, often tens of megabytes at the end) and then its position. Without
//! this, each segment of one playback reads all of that from the share again.
//!
//! A block is keyed by the stamp of the file, and the caller checked that stamp
//! against the share, so a changed file cannot be served from here.
use std::{
    collections::HashMap,
    io,
    sync::{Arc, LazyLock, Mutex},
};

use axum::body::Bytes;
use futures_util::{StreamExt, stream, stream::BoxStream};

use super::{File, Handle, Reader};

pub(super) const BLOCK: u64 = 1 << 20;
/// Where headers and indexes are: the start and the end of a file.
const HEAD: u64 = 32 << 20;
const TAIL: u64 = 64 << 20;

/// What the first read of a jump takes.
const FIRST: u64 = 128 << 10;

type Key = (Arc<str>, u64);

/// The least recently used block goes first.
struct Blocks {
    limit: usize,
    used: usize,
    tick: u64,
    entries: HashMap<Key, (u64, Bytes)>,
}

impl Blocks {
    fn new(limit: usize) -> Mutex<Self> {
        Mutex::new(Self {
            limit,
            used: 0,
            tick: 0,
            entries: HashMap::new(),
        })
    }

    fn get(&mut self, key: &Key) -> Option<Bytes> {
        self.tick += 1;
        let (used, bytes) = self.entries.get_mut(key)?;
        *used = self.tick;
        Some(bytes.clone())
    }

    fn insert(&mut self, key: Key, bytes: Bytes) {
        self.tick += 1;
        self.used += bytes.len();
        if let Some((_, old)) = self.entries.insert(key, (self.tick, bytes)) {
            self.used -= old.len();
        }
        while self.used > self.limit {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (used, _))| used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some((_, old)) = self.entries.remove(&oldest) {
                self.used -= old.len();
            }
        }
    }
}

/// Headers and indexes, which every process of a playback reads.
static INDEX: LazyLock<Mutex<Blocks>> = LazyLock::new(|| Blocks::new(192 << 20));
/// The rest. It holds a position long enough to be read a second time, without
/// pushing the indexes out during a long sequential read.
static RECENT: LazyLock<Mutex<Blocks>> = LazyLock::new(|| Blocks::new(64 << 20));

pub(super) async fn block(
    handle: Arc<dyn Handle>,
    stamp: Arc<str>,
    index: u64,
    size: u64,
) -> io::Result<Bytes> {
    let at = index * BLOCK;
    let len = BLOCK.min(size - at);
    let tier = if at < HEAD || at + len + TAIL > size {
        &INDEX
    } else {
        &RECENT
    };
    let key = (stamp, index);
    if let Some(bytes) = tier.lock().unwrap().get(&key) {
        return Ok(bytes);
    }
    let bytes = handle.read_at(at, len as usize).await?;
    if bytes.len() as u64 != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    tier.lock().unwrap().insert(key, bytes.clone());
    Ok(bytes)
}

/// A block that is in memory already.
fn known(stamp: &Arc<str>, index: u64) -> Option<Bytes> {
    RECENT.lock().unwrap().get(&(stamp.clone(), index))
}

/// The first pieces of a read, each twice as long as the one before, up to where
/// whole blocks begin. FFmpeg often jumps to a few bytes, such as one line of a
/// subtitle, and takes nothing more.
fn pieces(start: u64, end: u64, size: u64) -> Vec<(u64, u64)> {
    let mut pieces = Vec::new();
    let (mut at, mut len) = (start, FIRST);
    // Headers and indexes are kept, so they are read in whole blocks.
    while at < end && len < BLOCK && at >= HEAD && at + TAIL < size {
        let n = len.min(end - at).min(BLOCK - at % BLOCK);
        pieces.push((at, n));
        at += n;
        len *= 2;
    }
    pieces
}

impl File {
    /// [`File::stream`] that keeps the blocks it reads from a share.
    pub(super) async fn cached_stream(
        self,
        start: u64,
        len: u64,
    ) -> io::Result<BoxStream<'static, io::Result<Bytes>>> {
        let Reader::Ranged(reader) = &self.reader else {
            return self.stream(start, len).await;
        };
        let handle = reader.handle.clone();
        let size = self.size;
        let end = start.saturating_add(len).min(size);
        if start >= end {
            return Ok(stream::empty().boxed());
        }
        let stamp: Arc<str> = self.stamp.into();
        let pieces = pieces(start, end, size);
        let from = pieces.last().map_or(start, |(at, n)| at + n);
        let small = stream::iter(pieces).then({
            let (handle, stamp) = (handle.clone(), stamp.clone());
            move |(at, n)| {
                let (handle, known) = (handle.clone(), known(&stamp, at / BLOCK));
                async move {
                    if let Some(block) = known {
                        let at = (at % BLOCK) as usize;
                        return Ok(block.slice(at..at + n as usize));
                    }
                    let bytes = handle.read_at(at, n as usize).await?;
                    if bytes.len() as u64 != n {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    Ok(bytes)
                }
            }
        });
        let read = move |index| {
            let read = block(handle.clone(), stamp.clone(), index, size);
            async move {
                let bytes = read.await?;
                let at = index * BLOCK;
                let first = from.saturating_sub(at) as usize;
                let last = (end - at).min(bytes.len() as u64) as usize;
                Ok(bytes.slice(first..last))
            }
        };
        // The first block comes alone too. Reading ahead starts when it is taken.
        let blocks = from / BLOCK..end.div_ceil(BLOCK);
        let blocks = if from < end { blocks } else { 0..0 };
        let alone = blocks.clone().take(1);
        Ok(small
            .chain(stream::iter(alone).then(read.clone()))
            .chain(stream::iter(blocks.skip(1)).map(read).buffered(4))
            .boxed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_jump_reads_little_first() {
        let size = 1 << 30;
        let at = HEAD + BLOCK + 5;
        let k = 1 << 10;
        assert_eq!(
            pieces(at, size, size),
            [
                (at, 128 * k),
                (at + 128 * k, 256 * k),
                (at + 384 * k, 512 * k)
            ]
        );
        // Not past the block, nor past what was asked for.
        assert_eq!(pieces(at + BLOCK - 15, size, size)[0].1, 10);
        assert_eq!(pieces(at, at + 7, size), [(at, 7)]);
        // Headers and indexes come in whole blocks.
        assert!(pieces(0, size, size).is_empty());
        assert!(pieces(size - TAIL, size, size).is_empty());
    }
}
