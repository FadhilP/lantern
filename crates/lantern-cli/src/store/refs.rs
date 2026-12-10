//! References: one row per blob, with the references to each name in a group of its own.
//!
//! A row is the id of the blob's first symbol, then per name: its id, the byte length of its
//! group, and the group. A reference in a group is its line as a delta, its column, and its kind
//! with the place of its enclosing symbol among the blob's symbols.

use std::collections::HashMap;

use rusqlite::{Connection, params};

use super::{put_varint, take_varint};
use crate::error::{Error, Result};
use crate::extract::{RefKind, Reference};

/// Enough for eight kinds; a ninth needs a schema version.
const KIND_BITS: u32 = 3;

/// A blob's references, grouped by name and encoded. The writer adds the ids.
#[derive(Debug, Default)]
pub(crate) struct Grouped {
    /// In order of first use.
    groups: Vec<(String, Vec<u8>)>,
    count: i64,
}

impl Grouped {
    pub(crate) fn of(refs: &[Reference]) -> Self {
        let mut index_of: HashMap<&str, usize> = HashMap::new();
        let mut keyed: Vec<(usize, &Reference)> = refs
            .iter()
            .map(|reference| {
                let next = index_of.len();
                let index = *index_of.entry(&reference.name).or_insert(next);
                (index, reference)
            })
            .collect();
        let key = |&(name, reference): &(usize, &Reference)| {
            (name, reference.line, reference.col, reference.kind as u8)
        };
        keyed.sort_by_key(key);
        // Two refs at one position with one name and kind say nothing more than one.
        keyed.dedup_by_key(|entry| key(entry));
        let groups = keyed
            .chunk_by(|a, b| a.0 == b.0)
            .map(|group| (group[0].1.name.clone(), encode(group)))
            .collect();
        Self {
            groups,
            count: i64::try_from(keyed.len()).unwrap_or(i64::MAX),
        }
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.groups.iter().map(|(name, _)| name.as_str())
    }
}

fn encode(group: &[(usize, &Reference)]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(group.len() * 3);
    let mut previous = 0;
    for &(_, reference) in group {
        put_varint(&mut bytes, u64::from(reference.line - previous));
        previous = reference.line;
        put_varint(&mut bytes, u64::from(reference.col));
        let enclosing = reference.enclosing.map_or(0, |index| index as u64 + 1);
        put_varint(&mut bytes, enclosing << KIND_BITS | reference.kind as u64);
    }
    bytes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ref {
    pub line: u32,
    pub col: u32,
    pub kind: RefKind,
    /// The id of the innermost symbol around the reference.
    pub enclosing: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlobEdge {
    pub enclosing: i64,
    pub name_id: i64,
    pub line: u32,
    pub col: u32,
    pub kind: RefKind,
}

/// About 16 bytes each, so the writer's buffer stays near 32 MB.
const FLUSH_NAMES: usize = 2_000_000;

/// Writes the rows of new blobs and buffers their `ref_names` changes: one sorted batch is
/// faster than random B-tree updates. Call [`Pending::finish`] before commit, or changes are lost.
#[derive(Debug, Default)]
#[must_use = "rows are lost unless `finish` writes them"]
pub(crate) struct Pending {
    /// Name id, then blob id.
    names: Vec<(i64, i64)>,
    deletes: Vec<(i64, i64)>,
    row: Vec<u8>,
}

impl Pending {
    /// `name_ids` are the ids of [`Grouped::names`], in that order. The blob's symbols have
    /// consecutive ids from `first_symbol`.
    pub(crate) fn insert(
        &mut self,
        conn: &Connection,
        blob: i64,
        first_symbol: i64,
        name_ids: &[i64],
        grouped: &Grouped,
    ) -> Result<()> {
        if grouped.groups.is_empty() {
            return Ok(());
        }
        self.row.clear();
        put_varint(&mut self.row, first_symbol.cast_unsigned());
        for (&name_id, (_, group)) in name_ids.iter().zip(&grouped.groups) {
            put_varint(&mut self.row, name_id.cast_unsigned());
            put_varint(&mut self.row, group.len() as u64);
            self.row.extend_from_slice(group);
            self.names.push((name_id, blob));
        }
        conn.prepare_cached("INSERT INTO refs (blob_id, count, groups) VALUES (?1, ?2, ?3)")?
            .execute(params![blob, grouped.count, self.row.as_slice()])?;
        if self.names.len() >= FLUSH_NAMES {
            self.flush(conn)?;
        }
        Ok(())
    }

    pub(crate) fn delete(&mut self, conn: &Connection, blob: i64) -> Result<()> {
        // Pending inserts could belong to `blob`, so flush them before queuing its deletion.
        if !self.names.is_empty() {
            self.flush(conn)?;
        }
        let mut read = conn.prepare_cached("SELECT groups FROM refs WHERE blob_id = ?1")?;
        let mut rows = read.query([blob])?;
        let Some(row) = rows.next()? else {
            return Ok(());
        };
        let stored = row
            .get_ref(0)?
            .as_blob()
            .map_err(|_| Error::failure("corrupt refs row; run `lantern index --rebuild`"))?;
        for_each_group(stored, |_, name_id, _| {
            self.deletes.push((name_id, blob));
            Ok(())
        })?;
        drop(rows);
        conn.prepare_cached("DELETE FROM refs WHERE blob_id = ?1")?
            .execute([blob])?;
        if self.deletes.len() >= FLUSH_NAMES {
            self.flush(conn)?;
        }
        Ok(())
    }

    pub(crate) fn finish(mut self, conn: &Connection) -> Result<()> {
        self.flush(conn)
    }

    fn flush(&mut self, conn: &Connection) -> Result<()> {
        if !self.deletes.is_empty() {
            self.deletes.sort_unstable();
            let mut delete = conn.prepare_cached(
                "DELETE FROM ref_names WHERE name_id = ?1 AND blob_id = ?2",
            )?;
            for (name_id, blob) in self.deletes.drain(..) {
                delete.execute(params![name_id, blob])?;
            }
        }
        if !self.names.is_empty() {
            self.names.sort_unstable();
            let mut name = conn
                .prepare_cached("INSERT INTO ref_names (name_id, blob_id) VALUES (?1, ?2)")?;
            for (name_id, blob) in self.names.drain(..) {
                name.execute(params![name_id, blob])?;
            }
        }
        Ok(())
    }
}

/// The references to one name in a stored row, in position order.
pub(crate) fn of_name(row: &[u8], name_id: i64) -> Result<Vec<Ref>> {
    decode_name(row, name_id, false)
}

/// Calls and value uses of one name in a stored row, in position order.
pub(crate) fn decode_name_edges(row: &[u8], name_id: i64) -> Result<Vec<Ref>> {
    decode_name(row, name_id, true)
}

/// Enclosed calls and value uses of a stored row, sorted by `(enclosing, line, col)`.
pub(crate) fn decode_blob_edges(stored: &[u8]) -> Result<Vec<BlobEdge>> {
    let mut edges = Vec::new();
    for_each_group(stored, |first_symbol, name_id, group| {
        decode_into(group, first_symbol, true, |reference| {
            if let Some(enclosing) = reference.enclosing {
                edges.push(BlobEdge {
                    enclosing,
                    name_id,
                    line: reference.line,
                    col: reference.col,
                    kind: reference.kind,
                });
            }
        })
    })?;
    edges.sort_by_key(|edge| (edge.enclosing, edge.line, edge.col));
    Ok(edges)
}

fn corrupt() -> Error {
    Error::failure("corrupt refs row; run `lantern index --rebuild`")
}

fn for_each_group<'row>(
    row: &'row [u8],
    mut visit: impl FnMut(i64, i64, &'row [u8]) -> Result<()>,
) -> Result<()> {
    let mut at = 0;
    let first_symbol = take_varint(row, &mut at).ok_or_else(corrupt)?.cast_signed();
    while at < row.len() {
        let name_id = take_varint(row, &mut at).ok_or_else(corrupt)?.cast_signed();
        let len = take_varint(row, &mut at).ok_or_else(corrupt)?;
        let end = usize::try_from(len)
            .ok()
            .and_then(|len| at.checked_add(len))
            .ok_or_else(corrupt)?;
        let group = row.get(at..end).ok_or_else(corrupt)?;
        visit(first_symbol, name_id, group)?;
        at = end;
    }
    Ok(())
}

fn decode_name(row: &[u8], name_id: i64, edges_only: bool) -> Result<Vec<Ref>> {
    let mut at = 0;
    let first_symbol = take_varint(row, &mut at).ok_or_else(corrupt)?.cast_signed();
    while at < row.len() {
        let id = take_varint(row, &mut at).ok_or_else(corrupt)?.cast_signed();
        let len = take_varint(row, &mut at).ok_or_else(corrupt)?;
        let end = usize::try_from(len)
            .ok()
            .and_then(|len| at.checked_add(len))
            .ok_or_else(corrupt)?;
        let group = row.get(at..end).ok_or_else(corrupt)?;
        if id == name_id {
            let mut refs = Vec::new();
            decode_into(group, first_symbol, edges_only, |reference| {
                refs.push(reference);
            })?;
            return Ok(refs);
        }
        at = end;
    }
    Ok(Vec::new())
}

fn ref_kind(bits: u64) -> Result<RefKind> {
    match bits {
        0 => Ok(RefKind::Call),
        1 => Ok(RefKind::Type),
        2 => Ok(RefKind::Import),
        3 => Ok(RefKind::Implementation),
        4 => Ok(RefKind::Value),
        _ => Err(corrupt()),
    }
}

fn decode_into(
    group: &[u8],
    first_symbol: i64,
    edges_only: bool,
    mut push: impl FnMut(Ref),
) -> Result<()> {
    let mut at = 0;
    let mut line = 0u32;
    while at < group.len() {
        let delta = take_varint(group, &mut at).ok_or_else(corrupt)?;
        let col = take_varint(group, &mut at).ok_or_else(corrupt)?;
        let tail = take_varint(group, &mut at).ok_or_else(corrupt)?;
        line = u32::try_from(delta)
            .ok()
            .and_then(|delta| line.checked_add(delta))
            .ok_or_else(corrupt)?;
        let kind = ref_kind(tail & ((1 << KIND_BITS) - 1))?;
        let col = u32::try_from(col).map_err(|_| corrupt())?;
        if edges_only && !matches!(kind, RefKind::Call | RefKind::Value) {
            continue;
        }
        let enclosing = match tail >> KIND_BITS {
            0 => None,
            place => Some(
                i64::try_from(place - 1)
                    .ok()
                    .and_then(|index| first_symbol.checked_add(index))
                    .ok_or_else(corrupt)?,
            ),
        };
        push(Ref {
            line,
            col,
            kind,
            enclosing,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::ValueEnum;

    use super::*;

    fn reference(name: &str, kind: RefKind, line: u32, enclosing: Option<usize>) -> Reference {
        Reference {
            name: name.to_owned(),
            kind,
            line,
            col: line + 2,
            enclosing,
        }
    }

    #[test]
    fn a_row_round_trips_every_kind_and_drops_a_repeat() {
        let kinds = RefKind::value_variants().len();
        let mut refs: Vec<Reference> = RefKind::value_variants()
            .iter()
            .zip(1..)
            .map(|(&kind, line)| reference("used", kind, line * 300, Some(40)))
            .collect();
        refs.push(reference("other", RefKind::Call, 7, None));
        refs.push(reference("used", RefKind::Call, 300, None));
        let grouped = Grouped::of(&refs);
        assert_eq!(grouped.names().collect::<Vec<_>>(), ["used", "other"]);
        assert_eq!(grouped.count, kinds as i64 + 1);

        let dir = tempfile::tempdir().expect("temp dir");
        let conn = super::super::shard::open(&dir.path().join("shard.sqlite")).expect("open");
        conn.pragma_update(None, "foreign_keys", false)
            .expect("foreign keys off");
        let mut pending = Pending::default();
        pending
            .insert(&conn, 9, 1000, &[5, 6], &grouped)
            .expect("insert");
        let stored: Vec<u8> = conn
            .query_row("SELECT groups FROM refs WHERE blob_id = 9", [], |row| {
                row.get(0)
            })
            .expect("row");
        let expected: Vec<Ref> = refs[..kinds]
            .iter()
            .map(|reference| Ref {
                line: reference.line,
                col: reference.col,
                kind: reference.kind,
                enclosing: Some(1040),
            })
            .collect();
        assert_eq!(of_name(&stored, 5).expect("decode"), expected);
        let name_edges = decode_name_edges(&stored, 5).expect("decode_name_edges");
        assert_eq!(
            name_edges,
            expected
                .iter()
                .copied()
                .filter(|r| matches!(r.kind, RefKind::Call | RefKind::Value))
                .collect::<Vec<_>>()
        );
        let blob_edges = decode_blob_edges(&stored).expect("decode_blob_edges");
        assert_eq!(
            blob_edges,
            name_edges
                .iter()
                .map(|r| BlobEdge {
                    enclosing: r.enclosing.expect("enclosing"),
                    name_id: 5,
                    line: r.line,
                    col: r.col,
                    kind: r.kind,
                })
                .collect::<Vec<_>>()
        );

        pending.delete(&conn, 9).expect("delete");
        pending.finish(&conn).expect("finish");
        let left: i64 = conn
            .query_row(
                "SELECT (SELECT count(*) FROM refs) + (SELECT count(*) FROM ref_names)",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(left, 0);
    }
}
