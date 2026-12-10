//! `refs`: who uses X? Name-based: unrelated definitions with one name share references.

use rusqlite::{OptionalExtension, params, params_from_iter};
use serde::Serialize;

use super::{
    BATCH_SIZE, IntMap, Opened, Page, PageRequest, PathFilter, batch_bucket, col_blob, col_str,
    dedup_i64, in_sql, line_at, padded_ids, validate_limit, validate_text,
};
use crate::error::Result;
use crate::extract::{RefKind, SymbolKind, truncate_chars};
use crate::store::{refs, shard};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefsQuery {
    pub name: String,
    /// Empty means any kind.
    pub kind: Vec<RefKind>,
    pub path: Vec<String>,
    pub include_generated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefHit {
    pub path: String,
    pub line: u32,
    pub column: u32,
    pub kind: RefKind,
    pub text: String,
    pub enclosing: Option<Enclosing>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Enclosing {
    pub name: String,
    pub container: Option<String>,
    pub kind: SymbolKind,
}

struct Row {
    blob_id: i64,
    enclosing: Option<i64>,
    hit: RefHit,
}

pub(crate) fn run(
    opened: &Opened,
    query: &RefsQuery,
    request: &PageRequest,
) -> Result<Page<RefHit>> {
    validate_text("the name", &query.name)?;
    validate_limit(request)?;
    let filter = PathFilter::new(&query.path, &opened.root, &opened.scope)?;
    let description = format!("refs:{query:?}:{}", opened.scope);
    let needed = opened.needed(&description, request)?;

    let name_id: Option<i64> = opened
        .conn
        .prepare_cached("SELECT id FROM names WHERE name COLLATE NOCASE = ?1 AND name = ?1")?
        .query_row([query.name.trim()], |row| row.get(0))
        .optional()?;
    let Some(name_id) = name_id else {
        return opened.page(&description, request, &filter, Vec::new());
    };

    let mut file_stmt = opened.conn.prepare_cached(
        "SELECT f.path, rn.blob_id
         FROM ref_names rn
         JOIN files f ON f.blob_id = rn.blob_id AND (?2 OR f.flags & 1 = 0)
         WHERE rn.name_id = ?1",
    )?;
    let mut file_rows = file_stmt.query(params![name_id, query.include_generated])?;
    let mut files: Vec<(String, i64)> = Vec::new();
    while let Some(row) = file_rows.next()? {
        let path = col_str(row, 0)?;
        if opened.accept(path, &filter) {
            files.push((path.to_owned(), row.get(1)?));
        }
    }
    drop(file_rows);
    drop(file_stmt);
    // Paths are unique and `refs::of_name` is already in `(line, col)` order, so reading
    // files in path order produces final order and stops at `needed.rows`.
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let mut rows: Vec<Row> = Vec::new();
    let mut offset = 0;
    while offset < files.len() && rows.len() < needed.rows {
        let remaining = needed.rows - rows.len();
        let batch_end = (offset + remaining.clamp(1, BATCH_SIZE)).min(files.len());
        let batch = &files[offset..batch_end];
        let mut blob_ids: Vec<i64> = batch.iter().map(|&(_, blob_id)| blob_id).collect();
        dedup_i64(&mut blob_ids);
        let mut decoded: IntMap<i64, Vec<refs::Ref>> = IntMap::default();
        for chunk in blob_ids.chunks(BATCH_SIZE) {
            let bucket = batch_bucket(chunk.len());
            let sql = in_sql(
                "SELECT blob_id, groups FROM refs WHERE blob_id IN (",
                bucket,
                ")",
            );
            let mut stmt = opened.conn.prepare_cached(&sql)?;
            let mut groups = stmt.query(params_from_iter(padded_ids(chunk, bucket)))?;
            while let Some(row) = groups.next()? {
                let blob_id: i64 = row.get(0)?;
                let found = refs::of_name(col_blob(row, 1)?, name_id)?;
                decoded.insert(blob_id, found);
            }
        }
        for (path, blob_id) in batch {
            let Some(in_blob) = decoded.get(blob_id) else {
                continue;
            };
            for reference in in_blob {
                if !query.kind.is_empty() && !query.kind.contains(&reference.kind) {
                    continue;
                }
                rows.push(Row {
                    blob_id: *blob_id,
                    enclosing: reference.enclosing,
                    hit: RefHit {
                        path: path.clone(),
                        line: reference.line,
                        column: reference.col,
                        kind: reference.kind,
                        text: String::new(),
                        enclosing: None,
                    },
                });
                if rows.len() == needed.rows {
                    break;
                }
            }
            if rows.len() == needed.rows {
                break;
            }
        }
        offset = batch_end;
    }

    // Only the page's own rows are shown; the rest need no text and no enclosing definition.
    let mut positions_of: IntMap<i64, Vec<usize>> = IntMap::default();
    let mut enclosing_ids: Vec<i64> = Vec::new();
    let shown = rows
        .iter()
        .enumerate()
        .skip(needed.offset)
        .take(request.limit);
    for (position, row) in shown {
        positions_of.entry(row.blob_id).or_default().push(position);
        if let Some(symbol) = row.enclosing {
            enclosing_ids.push(symbol);
        }
    }
    dedup_i64(&mut enclosing_ids);

    let mut enclosing_map: IntMap<i64, Enclosing> = IntMap::default();
    for chunk in enclosing_ids.chunks(BATCH_SIZE) {
        let bucket = batch_bucket(chunk.len());
        let sql = in_sql(
            "SELECT s.id, n.name, s.container, s.kind \
             FROM symbols s JOIN names n ON n.id = s.name_id WHERE s.id IN (",
            bucket,
            ")",
        );
        let mut stmt = opened.conn.prepare_cached(&sql)?;
        let mut found = stmt.query(params_from_iter(padded_ids(chunk, bucket)))?;
        while let Some(row) = found.next()? {
            enclosing_map.insert(
                row.get(0)?,
                Enclosing {
                    name: row.get(1)?,
                    container: row.get(2)?,
                    kind: row.get(3)?,
                },
            );
        }
    }

    let blob_ids: Vec<i64> = positions_of.keys().copied().collect();
    for chunk in blob_ids.chunks(BATCH_SIZE) {
        let bucket = batch_bucket(chunk.len());
        let sql = in_sql("SELECT id, content FROM blobs WHERE id IN (", bucket, ")");
        let mut stmt = opened.conn.prepare_cached(&sql)?;
        let mut blobs = stmt.query(params_from_iter(padded_ids(chunk, bucket)))?;
        while let Some(row) = blobs.next()? {
            let blob_id: i64 = row.get(0)?;
            let Some(positions) = positions_of.get(&blob_id) else {
                continue;
            };
            let text = shard::decompress(col_blob(row, 1)?)?;
            let lines: Vec<&str> = text.lines().collect();
            for &position in positions {
                let row = &mut rows[position];
                row.hit.text =
                    truncate_chars(line_at(&lines, row.hit.line).trim(), request.line_chars);
                if let Some(symbol) = row.enclosing {
                    row.hit.enclosing = enclosing_map.get(&symbol).cloned();
                }
            }
        }
    }
    opened.page(
        &description,
        request,
        &filter,
        rows.into_iter().map(|row| row.hit).collect(),
    )
}
