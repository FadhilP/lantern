use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::thread;

use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};
use rusqlite::{Connection, params};

use super::{put_varint, take_varint};
use crate::error::{Error, Result};
use crate::query::IntMap;

/// On vscode, 512 made a one-file edit about 40% slower for 10% less space.
const BLOCK: i64 = 256;
const BLOCK_SHIFT: u32 = 8;
/// Low bits of the ROWID bucket key: 16 bits hold `(a, b)` for Latin-1 or a hash for wide.
const BUCKET_SHIFT: u32 = 16;

/// About 32 bytes each, so the writer's buffer stays near 64 MB.
const FLUSH_CHANGES: usize = 2_000_000;

/// A new shard flushes between two blocks from this size on. Blob ids come in ascending order,
/// so each row is then written once, and the sorts are small. A flush inside a block makes the
/// next one read and replace that block's rows.
const FLUSH_BETWEEN_BLOCKS: usize = FLUSH_CHANGES / 4;

/// Folds like the regex engine's simple case folding, so the index never drops a `(?i)` match.
pub(crate) fn fold(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else {
        fold_wide(c)
    }
}

fn fold_wide(c: char) -> char {
    thread_local! {
        static FOLDED: RefCell<HashMap<char, char>> = RefCell::new(HashMap::new());
    }
    FOLDED.with(|folded| {
        *folded
            .borrow_mut()
            .entry(c)
            .or_insert_with(|| simple_fold(c))
    })
}

fn simple_fold(c: char) -> char {
    let mut class = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
    class.case_fold_simple();
    let smallest = class.iter().next().map_or(c, ClassUnicodeRange::start);
    smallest.to_ascii_lowercase()
}

pub(crate) fn folded(text: &str) -> String {
    if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        text.chars().map(fold).collect()
    }
}

/// Both arguments must be folded.
pub(crate) fn occurrences(haystack: &str, needle: &str) -> u32 {
    let Some(first) = needle.chars().next() else {
        return 0;
    };
    let mut count = 0;
    let mut from = 0;
    while let Some(at) = haystack[from..].find(needle) {
        count += 1;
        from += at + first.len_utf8();
    }
    count
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Trigram(i64);

impl Trigram {
    fn new(chars: [char; 3]) -> Self {
        let [a, b, c] = chars.map(|c| i64::from(u32::from(c)));
        // The sign bit keeps wide keys apart from Latin-1 ones.
        if a < 256 && b < 256 && c < 256 {
            Self(a << 16 | b << 8 | c)
        } else {
            Self(i64::MIN | a << 42 | b << 21 | c)
        }
    }

    #[inline]
    fn is_latin1(self) -> bool {
        self.0 >= 0
    }

    /// ROWID key grouping trigrams that share `(block, a, b)`. Non-negative for Latin-1,
    /// negative for wide so the two entry encodings never collide.
    #[inline]
    fn bucket_key(self, block: i64) -> i64 {
        if self.0 >= 0 {
            (block << BUCKET_SHIFT) | (self.0 >> 8)
        } else {
            let ab = (self.0 & i64::MAX).cast_unsigned() >> 21;
            let hash = (ab.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48) as i64;
            -(1 + ((block << BUCKET_SHIFT) | hash))
        }
    }

    /// Distinguishes trigrams inside one bucket; ascending `Trigram` order matches ascending
    /// `subkey` order within a bucket.
    #[inline]
    fn subkey(self) -> u64 {
        if self.0 >= 0 {
            (self.0 & 0xFF).cast_unsigned()
        } else {
            (self.0 & i64::MAX).cast_unsigned()
        }
    }
}

/// From this many occurrences in a blob, a posting also stores `pair`: the one-character bloom
/// of a frequent trigram is too full to reject much.
const PAIR_FROM: u32 = 4;

fn hash(c: u32, bits: u32) -> u8 {
    (c.wrapping_mul(0x9E37_79B1) >> (32 - bits)) as u8
}

/// What the characters after one occurrence of a trigram tell.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Follow {
    /// One of 8 bits, from the next character.
    next: u8,
    /// One of 8 bits, from the next two characters.
    pair: u8,
    /// Four hash bits of each of the next two characters.
    exact: u8,
    /// The bits of `exact` that come from a character.
    known: u8,
}

fn follow(chars: &[char], at: usize) -> Follow {
    let Some(&first) = chars.get(at + 3) else {
        return Follow::default();
    };
    let first = u32::from(first);
    let next = 1 << hash(first, 3);
    let Some(&second) = chars.get(at + 4) else {
        return Follow {
            next,
            pair: 0,
            exact: hash(first, 4) << 4,
            known: 0xF0,
        };
    };
    let second = u32::from(second);
    Follow {
        next,
        pair: 1 << hash(first.wrapping_mul(31).wrapping_add(second), 3),
        exact: hash(first, 4) << 4 | hash(second, 4),
        known: 0xFF,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Occurrence {
    count: u32,
    next: u8,
    pair: u8,
    /// Of the first occurrence.
    exact: u8,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Trigrams(Vec<(Trigram, Occurrence)>);

impl Trigrams {
    pub(crate) fn of(text: &str) -> Self {
        if text.is_ascii() {
            return Self::of_ascii(text.as_bytes());
        }
        let chars: Vec<char> = text.chars().map(fold).collect();
        let mut map: IntMap<i64, Occurrence> = IntMap::default();
        map.reserve((chars.len() / 2).min(4096));
        for (at, window) in chars.windows(3).enumerate() {
            let trigram = Trigram::new([window[0], window[1], window[2]]);
            let follow = follow(&chars, at);
            map.entry(trigram.0)
                .and_modify(|seen| {
                    seen.count += 1;
                    seen.next |= follow.next;
                    seen.pair |= follow.pair;
                })
                .or_insert(Occurrence {
                    count: 1,
                    next: follow.next,
                    pair: follow.pair,
                    exact: follow.exact,
                });
        }
        Self(
            map.into_iter()
                .map(|(trigram, seen)| (Trigram(trigram), seen))
                .collect(),
        )
    }

    fn of_ascii(raw: &[u8]) -> Self {
        if raw.len() < 3 {
            return Self(Vec::new());
        }
        let folded: Vec<u8> = raw.iter().map(u8::to_ascii_lowercase).collect();
        let mut map: IntMap<i64, Occurrence> = IntMap::default();
        map.reserve((folded.len() / 2).min(4096));
        let len = folded.len();
        let bulk = len.saturating_sub(4);
        for at in 0..bulk {
            let key = (i64::from(folded[at]) << 16)
                | (i64::from(folded[at + 1]) << 8)
                | i64::from(folded[at + 2]);
            let first = u32::from(folded[at + 3]);
            let second = u32::from(folded[at + 4]);
            let next = 1 << hash(first, 3);
            let pair = 1 << hash(first.wrapping_mul(31).wrapping_add(second), 3);
            map.entry(key)
                .and_modify(|seen| {
                    seen.count += 1;
                    seen.next |= next;
                    seen.pair |= pair;
                })
                .or_insert_with(|| Occurrence {
                    count: 1,
                    next,
                    pair,
                    exact: hash(first, 4) << 4 | hash(second, 4),
                });
        }
        for at in bulk..len - 2 {
            let key = (i64::from(folded[at]) << 16)
                | (i64::from(folded[at + 1]) << 8)
                | i64::from(folded[at + 2]);
            let follow = follow_bytes(&folded, at);
            map.entry(key)
                .and_modify(|seen| {
                    seen.count += 1;
                    seen.next |= follow.next;
                    seen.pair |= follow.pair;
                })
                .or_insert(Occurrence {
                    count: 1,
                    next: follow.next,
                    pair: follow.pair,
                    exact: follow.exact,
                });
        }
        Self(
            map.into_iter()
                .map(|(trigram, seen)| (Trigram(trigram), seen))
                .collect(),
        )
    }
}

fn follow_bytes(bytes: &[u8], at: usize) -> Follow {
    let Some(&first) = bytes.get(at + 3) else {
        return Follow::default();
    };
    let first = u32::from(first);
    let next = 1 << hash(first, 3);
    let Some(&second) = bytes.get(at + 4) else {
        return Follow {
            next,
            pair: 0,
            exact: hash(first, 4) << 4,
            known: 0xF0,
        };
    };
    let second = u32::from(second);
    Follow {
        next,
        pair: 1 << hash(first.wrapping_mul(31).wrapping_add(second), 3),
        exact: hash(first, 4) << 4 | hash(second, 4),
        known: 0xFF,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Posting {
    blob: i64,
    count: u32,
    /// `Follow::exact` when `count` is 1, else the bloom of `Follow::next`.
    next: u8,
    /// The bloom of `Follow::pair`; 0 below `PAIR_FROM`.
    pair: u8,
}

impl Posting {
    fn new(blob: i64, seen: Occurrence) -> Self {
        Self {
            blob,
            count: seen.count,
            next: if seen.count == 1 {
                seen.exact
            } else {
                seen.next
            },
            pair: if seen.count < PAIR_FROM { 0 } else { seen.pair },
        }
    }

    /// False when the blob cannot hold the trigram as often as the literal does, or followed
    /// by the literal's characters.
    fn allows(&self, need: &Need) -> bool {
        if self.count < need.times {
            return false;
        }
        if self.count == 1 {
            return self.next & need.follow.known == need.follow.exact;
        }
        self.next & need.follow.next == need.follow.next
            && (self.count < PAIR_FROM || self.pair & need.follow.pair == need.follow.pair)
    }
}

/// Per posting: a varint of the blob id delta and two bits for a count of 1 to 3; from
/// `PAIR_FROM`, a varint of the rest of the count; `next`; from `PAIR_FROM`, `pair`.
fn encode_into(postings: &[Posting], base: i64, bytes: &mut Vec<u8>) {
    bytes.clear();
    bytes.reserve(postings.len() * 3);
    let mut previous = base;
    for posting in postings {
        let delta = u64::try_from(posting.blob - previous)
            .expect("postings are sorted by blob id, from the block's first id");
        previous = posting.blob;
        let small = u64::from(posting.count.min(PAIR_FROM) - 1);
        put_varint(bytes, delta << 2 | small);
        if posting.count >= PAIR_FROM {
            put_varint(bytes, u64::from(posting.count - PAIR_FROM));
        }
        bytes.push(posting.next);
        if posting.count >= PAIR_FROM {
            bytes.push(posting.pair);
        }
    }
}

#[cfg(test)]
fn encode(postings: &[Posting], base: i64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(postings.len() * 3);
    encode_into(postings, base, &mut bytes);
    bytes
}

fn decode_into(bytes: &[u8], base: i64, postings: &mut Vec<Posting>) -> Result<()> {
    let corrupt = || Error::failure("corrupt trigram row; run `lantern index --rebuild`");
    postings.clear();
    let mut at = 0;
    let mut blob = base;
    while at < bytes.len() {
        let head = take_varint(bytes, &mut at).ok_or_else(corrupt)?;
        let delta = i64::try_from(head >> 2).map_err(|_| corrupt())?;
        blob = blob.checked_add(delta).ok_or_else(corrupt)?;
        let repeated = postings.last().is_some_and(|last| last.blob == blob);
        if repeated || blob >= base + BLOCK {
            return Err(corrupt());
        }
        let small = (head & 3) as u32 + 1;
        let count = if small == PAIR_FROM {
            let rest = take_varint(bytes, &mut at).ok_or_else(corrupt)?;
            rest.checked_add(u64::from(PAIR_FROM))
                .and_then(|count| u32::try_from(count).ok())
                .ok_or_else(corrupt)?
        } else {
            small
        };
        let next = *bytes.get(at).ok_or_else(corrupt)?;
        at += 1;
        let pair = if count >= PAIR_FROM {
            at += 1;
            *bytes.get(at - 1).ok_or_else(corrupt)?
        } else {
            0
        };
        postings.push(Posting {
            blob,
            count,
            next,
            pair,
        });
    }
    Ok(())
}

#[cfg(test)]
fn decode(bytes: &[u8], base: i64) -> Result<Vec<Posting>> {
    let mut postings = Vec::new();
    decode_into(bytes, base, &mut postings)?;
    Ok(postings)
}

/// `count == 0` encodes removal of `blob`; an added posting always has `count >= 1`.
#[derive(Debug, Clone, Copy)]
struct Change {
    trigram: Trigram,
    blob: i64,
    count: u32,
    next: u8,
    pair: u8,
}

impl Change {
    #[inline]
    fn add(trigram: Trigram, posting: Posting) -> Self {
        Self {
            trigram,
            blob: posting.blob,
            count: posting.count,
            next: posting.next,
            pair: posting.pair,
        }
    }

    #[inline]
    fn remove(trigram: Trigram, blob: i64) -> Self {
        Self {
            trigram,
            blob,
            count: 0,
            next: 0,
            pair: 0,
        }
    }

    #[inline]
    fn block(&self) -> i64 {
        self.blob >> BLOCK_SHIFT
    }

    #[inline]
    fn bucket_key(&self) -> i64 {
        self.trigram.bucket_key(self.block())
    }
}

/// Call [`Pending::finish`] before commit, or the buffered changes are lost.
#[derive(Debug)]
#[must_use = "changes are lost unless `finish` writes them"]
pub(crate) struct Pending {
    changes: Vec<Change>,
    /// When set, only blocks written in this transaction have rows to read.
    started_empty: bool,
    written: BTreeSet<i64>,
}

impl Pending {
    pub(crate) fn new(conn: &Connection) -> Result<Self> {
        let stored = conn
            .prepare_cached("SELECT 1 FROM trigrams LIMIT 1")?
            .exists([])?;
        Ok(Self {
            changes: Vec::new(),
            started_empty: !stored,
            written: BTreeSet::new(),
        })
    }

    pub(crate) fn add(&mut self, conn: &Connection, blob: i64, trigrams: &Trigrams) -> Result<()> {
        self.flush_between_blocks(conn, blob)?;
        self.changes.extend(
            trigrams
                .0
                .iter()
                .map(|&(trigram, seen)| Change::add(trigram, Posting::new(blob, seen))),
        );
        self.flush_when_full(conn)
    }

    pub(crate) fn remove(
        &mut self,
        conn: &Connection,
        blob: i64,
        trigrams: &Trigrams,
    ) -> Result<()> {
        self.changes.extend(
            trigrams
                .0
                .iter()
                .map(|&(trigram, _)| Change::remove(trigram, blob)),
        );
        self.flush_when_full(conn)
    }

    pub(crate) fn finish(mut self, conn: &Connection) -> Result<()> {
        self.flush(conn)
    }

    /// Not in a shard with rows: there the last flush runs beside the scan that follows the
    /// reads, and an early flush would take work out of that time.
    fn flush_between_blocks(&mut self, conn: &Connection, blob: i64) -> Result<()> {
        let block_ended = self
            .changes
            .last()
            .is_some_and(|last| last.block() != blob / BLOCK);
        let large = self.changes.len() >= FLUSH_BETWEEN_BLOCKS;
        if self.started_empty && block_ended && large {
            self.flush(conn)?;
        }
        Ok(())
    }

    fn flush_when_full(&mut self, conn: &Connection) -> Result<()> {
        if self.changes.len() >= FLUSH_CHANGES {
            self.flush(conn)?;
        }
        Ok(())
    }

    fn flush(&mut self, conn: &Connection) -> Result<()> {
        let mut changes = std::mem::take(&mut self.changes);
        if changes.is_empty() {
            return Ok(());
        }
        sort(&mut changes, self.started_empty);
        let mut read = conn.prepare_cached("SELECT entries FROM trigrams WHERE k = ?1")?;
        let mut write =
            conn.prepare_cached("INSERT OR REPLACE INTO trigrams (k, entries) VALUES (?1, ?2)")?;
        let mut delete = conn.prepare_cached("DELETE FROM trigrams WHERE k = ?1")?;
        let mut postings = Vec::new();
        let mut encoded = Vec::new();
        let mut entries_buf = Vec::new();
        for bucket in changes.chunk_by(|a, b| a.bucket_key() == b.bucket_key()) {
            let k = bucket[0].bucket_key();
            let block = bucket[0].block();
            let base = block * BLOCK;
            let is_latin1 = k >= 0;
            let may_be_stored = !self.started_empty || self.written.contains(&block);
            let mut had_stored = false;
            entries_buf.clear();
            if may_be_stored {
                let mut rows = read.query([k])?;
                let stored_bytes = if let Some(found) = rows.next()? {
                    had_stored = true;
                    found.get_ref(0)?.as_blob().map_err(|_| {
                        Error::failure("corrupt trigram row; run `lantern index --rebuild`")
                    })?
                } else {
                    &[]
                };
                merge_bucket(
                    stored_bytes,
                    bucket,
                    base,
                    is_latin1,
                    &mut postings,
                    &mut encoded,
                    &mut entries_buf,
                )?;
            } else {
                for row in bucket.chunk_by(|a, b| a.trigram == b.trigram) {
                    postings.clear();
                    for change in row {
                        apply(&mut postings, *change);
                    }
                    if !postings.is_empty() {
                        encode_into(&postings, base, &mut encoded);
                        put_entry(
                            &mut entries_buf,
                            is_latin1,
                            row[0].trigram.subkey(),
                            &encoded,
                        );
                    }
                }
            }
            if !entries_buf.is_empty() {
                write.execute(params![k, entries_buf.as_slice()])?;
            } else if had_stored {
                delete.execute([k])?;
            }
        }
        self.written.extend(changes.iter().map(Change::block));
        Ok(())
    }
}

fn put_entry(out: &mut Vec<u8>, is_latin1: bool, subkey: u64, postings: &[u8]) {
    if is_latin1 {
        out.push(subkey as u8);
    } else {
        put_varint(out, subkey);
    }
    put_varint(out, postings.len() as u64);
    out.extend_from_slice(postings);
}

fn next_entry<'a>(
    bytes: &'a [u8],
    at: &mut usize,
    is_latin1: bool,
) -> Result<Option<(u64, &'a [u8], usize)>> {
    if *at >= bytes.len() {
        return Ok(None);
    }
    let corrupt = || Error::failure("corrupt trigram row; run `lantern index --rebuild`");
    let start = *at;
    let subkey = if is_latin1 {
        let byte = *bytes.get(*at).ok_or_else(corrupt)?;
        *at += 1;
        u64::from(byte)
    } else {
        take_varint(bytes, at).ok_or_else(corrupt)?
    };
    let len = take_varint(bytes, at)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(corrupt)?;
    let end = at.checked_add(len).ok_or_else(corrupt)?;
    let postings = bytes.get(*at..end).ok_or_else(corrupt)?;
    *at = end;
    Ok(Some((subkey, postings, start)))
}

fn find_entry(bytes: &[u8], trigram: Trigram) -> Result<Option<&[u8]>> {
    let is_latin1 = trigram.is_latin1();
    let target = trigram.subkey();
    let mut at = 0;
    while let Some((subkey, postings, _)) = next_entry(bytes, &mut at, is_latin1)? {
        if subkey == target {
            return Ok(Some(postings));
        }
        if subkey > target {
            return Ok(None);
        }
    }
    Ok(None)
}

fn merge_bucket(
    stored: &[u8],
    bucket: &[Change],
    base: i64,
    is_latin1: bool,
    postings: &mut Vec<Posting>,
    encoded: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut at = 0;
    let mut current = next_entry(stored, &mut at, is_latin1)?;
    for row in bucket.chunk_by(|a, b| a.trigram == b.trigram) {
        let subkey = row[0].trigram.subkey();
        while let Some((stored_key, _, start)) = current {
            if stored_key >= subkey {
                break;
            }
            out.extend_from_slice(&stored[start..at]);
            current = next_entry(stored, &mut at, is_latin1)?;
        }
        postings.clear();
        if let Some((stored_key, stored_postings, _)) = current
            && stored_key == subkey
        {
            decode_into(stored_postings, base, postings)?;
            current = next_entry(stored, &mut at, is_latin1)?;
        }
        for change in row {
            apply(postings, *change);
        }
        if !postings.is_empty() {
            encode_into(postings, base, encoded);
            put_entry(out, is_latin1, subkey, encoded);
        }
    }
    if let Some((_, _, start)) = current {
        out.extend_from_slice(&stored[start..]);
    }
    Ok(())
}

const SORT_THREADS: usize = 4;
const PARALLEL_SORT_MIN: usize = 100_000;

/// By bucket and trigram. Stable when removals can occur, so a row's changes stay in order.
/// Rayon would deadlock here: its workers block while they send to this thread.
fn sort(changes: &mut [Change], adds_only: bool) {
    if adds_only {
        let key = |change: &Change| (change.bucket_key(), change.trigram, change.blob);
        if changes.len() >= PARALLEL_SORT_MIN {
            let part = changes.len().div_ceil(SORT_THREADS);
            thread::scope(|scope| {
                for chunk in changes.chunks_mut(part) {
                    scope.spawn(move || chunk.sort_unstable_by_key(key));
                }
            });
            // `sort_by_key` (driftsort) merges the already-sorted runs in O(N).
            changes.sort_by_key(key);
        } else {
            changes.sort_unstable_by_key(key);
        }
        return;
    }
    let row = |change: &Change| (change.bucket_key(), change.trigram);
    if changes.len() >= PARALLEL_SORT_MIN {
        let part = changes.len().div_ceil(SORT_THREADS);
        thread::scope(|scope| {
            for chunk in changes.chunks_mut(part) {
                scope.spawn(move || chunk.sort_by_key(row));
            }
        });
    }
    // Merges the sorted parts of a large list.
    changes.sort_by_key(row);
}

fn apply(postings: &mut Vec<Posting>, change: Change) {
    if change.count == 0 {
        if let Ok(at) = postings.binary_search_by_key(&change.blob, |p| p.blob) {
            postings.remove(at);
        }
        return;
    }
    let posting = Posting {
        blob: change.blob,
        count: change.count,
        next: change.next,
        pair: change.pair,
    };
    if postings.last().is_none_or(|last| last.blob < posting.blob) {
        postings.push(posting);
    } else {
        match postings.binary_search_by_key(&posting.blob, |p| p.blob) {
            Ok(at) => postings[at] = posting,
            Err(at) => postings.insert(at, posting),
        }
    }
}

/// The counts are upper bounds of how often `literal` occurs.
pub(crate) fn candidates(conn: &Connection, literal: &str) -> Result<IntMap<i64, u32>> {
    let chars: Vec<char> = literal.chars().map(fold).collect();
    assert!(
        chars.len() >= 3,
        "literal {literal:?} is shorter than a trigram"
    );
    let mut needs = needs(&chars);
    let has_latin = needs.iter().any(|need| need.trigram.is_latin1());
    let has_wide = needs.iter().any(|need| !need.trigram.is_latin1());
    let mut last = i64::MAX;
    if has_latin {
        let max_k: Option<i64> =
            conn.query_row("SELECT max(k) FROM trigrams", [], |row| row.get(0))?;
        let Some(max_k) = max_k.filter(|&k| k >= 0) else {
            return Ok(IntMap::default());
        };
        last = last.min(max_k >> BUCKET_SHIFT);
    }
    if has_wide {
        let min_k: Option<i64> =
            conn.query_row("SELECT min(k) FROM trigrams", [], |row| row.get(0))?;
        let Some(min_k) = min_k.filter(|&k| k < 0) else {
            return Ok(IntMap::default());
        };
        last = last.min((-(min_k + 1)) >> BUCKET_SHIFT);
    }
    let mut read = conn.prepare_cached("SELECT entries FROM trigrams WHERE k = ?1")?;
    let mut found: IntMap<i64, u32> = IntMap::default();
    let mut alive: Vec<(i64, u32)> = Vec::new();
    let mut next_alive: Vec<(i64, u32)> = Vec::new();
    let mut ordered = needs.len() <= 1;
    let mut lengths: Vec<usize> = vec![usize::MAX; needs.len()];
    'blocks: for block in 0..=last {
        let base = block * BLOCK;
        let mut first = true;
        for (idx, need) in needs.iter().enumerate() {
            let mut rows = read.query([need.trigram.bucket_key(block)])?;
            let Some(row) = rows.next()? else {
                if !ordered && idx > 0 {
                    // A trigram missing in this block is rare; check it first next block.
                    needs.swap(0, idx);
                    ordered = true;
                }
                continue 'blocks;
            };
            let entries = row.get_ref(0)?.as_blob().map_err(|_| {
                Error::failure("corrupt trigram row; run `lantern index --rebuild`")
            })?;
            let Some(bytes) = find_entry(entries, need.trigram)? else {
                if !ordered && idx > 0 {
                    needs.swap(0, idx);
                    ordered = true;
                }
                continue 'blocks;
            };
            if !ordered {
                lengths[idx] = bytes.len();
            }
            if first {
                decode_first(bytes, base, need, &mut alive)?;
                first = false;
            } else {
                decode_intersect(bytes, base, need, &alive, &mut next_alive)?;
                std::mem::swap(&mut alive, &mut next_alive);
            }
            if alive.is_empty() {
                if !ordered && idx > 0 {
                    let best = (0..=idx).min_by_key(|&i| lengths[i]).unwrap_or(0);
                    needs.swap(0, best);
                    ordered = true;
                }
                continue 'blocks;
            }
        }
        if !ordered {
            let mut order: Vec<usize> = (0..needs.len()).collect();
            order.sort_unstable_by_key(|&i| lengths[i]);
            let mut reordered = Vec::with_capacity(needs.len());
            let mut slots: Vec<Option<Need>> = needs.into_iter().map(Some).collect();
            for i in order {
                if let Some(need) = slots[i].take() {
                    reordered.push(need);
                }
            }
            needs = reordered;
            ordered = true;
        }
        found.extend(alive.iter().copied());
    }
    Ok(found)
}

fn decode_first(bytes: &[u8], base: i64, need: &Need, out: &mut Vec<(i64, u32)>) -> Result<()> {
    let corrupt = || Error::failure("corrupt trigram row; run `lantern index --rebuild`");
    out.clear();
    let mut at = 0;
    let mut blob = base;
    let mut last_blob = None;
    while at < bytes.len() {
        let head = take_varint(bytes, &mut at).ok_or_else(corrupt)?;
        let delta = i64::try_from(head >> 2).map_err(|_| corrupt())?;
        blob = blob.checked_add(delta).ok_or_else(corrupt)?;
        if last_blob == Some(blob) || blob >= base + BLOCK {
            return Err(corrupt());
        }
        last_blob = Some(blob);
        let small = (head & 3) as u32 + 1;
        let count = if small == PAIR_FROM {
            let rest = take_varint(bytes, &mut at).ok_or_else(corrupt)?;
            rest.checked_add(u64::from(PAIR_FROM))
                .and_then(|count| u32::try_from(count).ok())
                .ok_or_else(corrupt)?
        } else {
            small
        };
        let next = *bytes.get(at).ok_or_else(corrupt)?;
        at += 1;
        let pair = if count >= PAIR_FROM {
            at += 1;
            *bytes.get(at - 1).ok_or_else(corrupt)?
        } else {
            0
        };
        let posting = Posting {
            blob,
            count,
            next,
            pair,
        };
        if posting.allows(need) {
            out.push((blob, count));
        }
    }
    Ok(())
}

fn decode_intersect(
    bytes: &[u8],
    base: i64,
    need: &Need,
    previous: &[(i64, u32)],
    out: &mut Vec<(i64, u32)>,
) -> Result<()> {
    let corrupt = || Error::failure("corrupt trigram row; run `lantern index --rebuild`");
    out.clear();
    let mut at = 0;
    let mut blob = base;
    let mut last_blob = None;
    let mut prev_idx = 0;
    while at < bytes.len() && prev_idx < previous.len() {
        let head = take_varint(bytes, &mut at).ok_or_else(corrupt)?;
        let delta = i64::try_from(head >> 2).map_err(|_| corrupt())?;
        blob = blob.checked_add(delta).ok_or_else(corrupt)?;
        if last_blob == Some(blob) || blob >= base + BLOCK {
            return Err(corrupt());
        }
        last_blob = Some(blob);
        let small = (head & 3) as u32 + 1;
        let count = if small == PAIR_FROM {
            let rest = take_varint(bytes, &mut at).ok_or_else(corrupt)?;
            rest.checked_add(u64::from(PAIR_FROM))
                .and_then(|count| u32::try_from(count).ok())
                .ok_or_else(corrupt)?
        } else {
            small
        };
        let next = *bytes.get(at).ok_or_else(corrupt)?;
        at += 1;
        let pair = if count >= PAIR_FROM {
            at += 1;
            *bytes.get(at - 1).ok_or_else(corrupt)?
        } else {
            0
        };
        while prev_idx < previous.len() && previous[prev_idx].0 < blob {
            prev_idx += 1;
        }
        if prev_idx < previous.len() && previous[prev_idx].0 == blob {
            let posting = Posting {
                blob,
                count,
                next,
                pair,
            };
            if posting.allows(need) {
                out.push((blob, previous[prev_idx].1.min(count)));
            }
            prev_idx += 1;
        }
    }
    Ok(())
}

/// What a blob with the literal has for one of its trigrams.
#[derive(Debug)]
struct Need {
    trigram: Trigram,
    /// How often the literal holds the trigram.
    times: u32,
    /// The union over those places; `exact` and `known` only count when `times` is 1.
    follow: Follow,
}

fn needs(chars: &[char]) -> Vec<Need> {
    let mut needs: BTreeMap<Trigram, Need> = BTreeMap::new();
    for (at, window) in chars.windows(3).enumerate() {
        let trigram = Trigram::new([window[0], window[1], window[2]]);
        let here = follow(chars, at);
        let need = needs.entry(trigram).or_insert(Need {
            trigram,
            times: 0,
            follow: here,
        });
        need.times += 1;
        need.follow.next |= here.next;
        need.follow.pair |= here.pair;
    }
    needs.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_variants_that_regex_treats_as_equal_fold_alike() {
        for group in [
            &['k', 'K', 'K'][..],
            &['s', 'S', 'ſ'],
            &['µ', 'μ', 'Μ'],
            &['σ', 'Σ', 'ς'],
        ] {
            let folded: Vec<char> = group.iter().map(|&c| fold(c)).collect();
            assert!(
                folded.windows(2).all(|pair| pair[0] == pair[1]),
                "{group:?} -> {folded:?}"
            );
        }
    }

    #[test]
    fn fold_table_is_unchanged() {
        let digest = (0..=u32::from(char::MAX))
            .filter_map(char::from_u32)
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, c| {
                (hash ^ u64::from(u32::from(fold(c)))).wrapping_mul(0x0100_0000_01b3)
            });
        assert_eq!(
            digest, 1_234_273_128_870_392_462,
            "the fold changed, so stored trigrams are stale: bump SCHEMA_VERSION, then this digest"
        );
    }

    #[test]
    fn postings_round_trip() {
        let base = 3 * BLOCK;
        let postings = vec![
            Posting {
                blob: base,
                count: 1,
                next: 0,
                pair: 0,
            },
            Posting {
                blob: base + 5,
                count: 3,
                next: 0x81,
                pair: 0,
            },
            Posting {
                blob: base + 6,
                count: 4,
                next: 0x81,
                pair: 0x42,
            },
            Posting {
                blob: base + 255,
                count: 70_000,
                next: 0xFF,
                pair: 0xFF,
            },
        ];
        assert_eq!(decode(&encode(&postings, base), base).ok(), Some(postings));
    }

    fn allowed(text: &str, literal: &str) -> bool {
        let chars: Vec<char> = literal.chars().collect();
        let stored = Trigrams::of(text).0;
        needs(&chars).iter().all(|need| {
            stored
                .iter()
                .find(|(trigram, _)| *trigram == need.trigram)
                .is_some_and(|&(_, seen)| Posting::new(1, seen).allows(need))
        })
    }

    #[test]
    fn a_blob_with_the_literal_is_never_filtered_out() {
        let text = "abcabcabcabd abcd xyz xyzw aaaaaa abcab";
        let chars: Vec<char> = text.chars().collect();
        for length in 3..=8 {
            for literal in chars.windows(length) {
                let literal: String = literal.iter().collect();
                assert!(allowed(text, &literal), "{literal:?}");
            }
        }
    }

    #[test]
    fn the_characters_after_a_trigram_filter() {
        assert!(!allowed("abcd abce", "abcx"));
        assert!(!allowed("abcde", "abcdx"));
        assert!(!allowed(
            "abcd abcd abcd abcde bcdw bcdw bcdw bcdw",
            "abcdw"
        ));
        assert!(!allowed("aaa", "aaaa"));
    }

    #[test]
    fn packed_buckets_merge_and_remove_latin1_and_wide() {
        let conn = Connection::open_in_memory().expect("memory db");
        conn.execute_batch("CREATE TABLE trigrams (k INTEGER PRIMARY KEY, entries BLOB NOT NULL);")
            .expect("schema");

        // Two blobs share Latin-1 prefix "ab" ("abc", "abd") and wide trigrams ("αβγ", "αβδ").
        let mut pending = Pending::new(&conn).expect("pending");
        pending
            .add(&conn, 1, &Trigrams::of("abc αβγ"))
            .expect("add 1");
        pending
            .add(&conn, 2, &Trigrams::of("abd αβδ"))
            .expect("add 2");
        pending.finish(&conn).expect("finish");

        assert!(candidates(&conn, "abc").expect("abc").contains_key(&1));
        assert!(candidates(&conn, "abd").expect("abd").contains_key(&2));
        assert!(candidates(&conn, "αβγ").expect("wide1").contains_key(&1));
        assert!(candidates(&conn, "αβδ").expect("wide2").contains_key(&2));

        // Removing blob 1 preserves sibling entries in the same bucket.
        let mut pending = Pending::new(&conn).expect("pending 2");
        pending
            .remove(&conn, 1, &Trigrams::of("abc αβγ"))
            .expect("remove 1");
        pending.finish(&conn).expect("finish 2");

        assert!(candidates(&conn, "abc").expect("abc gone").is_empty());
        assert!(candidates(&conn, "αβγ").expect("wide1 gone").is_empty());
        assert!(candidates(&conn, "abd").expect("abd kept").contains_key(&2));
        assert!(
            candidates(&conn, "αβδ")
                .expect("wide2 kept")
                .contains_key(&2)
        );

        // Removing blob 2 deletes the now-empty buckets completely.
        let mut pending = Pending::new(&conn).expect("pending 3");
        pending
            .remove(&conn, 2, &Trigrams::of("abd αβδ"))
            .expect("remove 2");
        pending.finish(&conn).expect("finish 3");

        let rows: i64 = conn
            .query_row("SELECT count(*) FROM trigrams", [], |row| row.get(0))
            .expect("count");
        assert_eq!(rows, 0);
    }
}
