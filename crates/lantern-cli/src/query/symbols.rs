//! `symbols`: where is X defined?

use std::collections::HashSet;
use std::rc::Rc;

use rusqlite::{params, params_from_iter};
use serde::Serialize;

use super::{
    BATCH_SIZE, IntMap, Opened, Page, PageRequest, PathFilter, batch_bucket, col_blob, col_str,
    fts_trigram_query, in_sql, language_names, line_at, padded_ids, signature, validate_limit,
    validate_text,
};
use crate::error::Result;
use crate::extract::{SymbolKind, truncate_chars};
use crate::language::FileFlags;
use crate::store::shard;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SymbolQuery {
    /// `None` lists every definition in path and line order.
    pub query: Option<String>,
    /// Empty means any kind.
    pub kind: Vec<SymbolKind>,
    pub language: Option<String>,
    pub path: Vec<String>,
    pub include_generated: bool,
    /// Adds at most this many source lines of each definition.
    pub body_lines: Option<u32>,
    /// When a name matches exactly (in any case), drops the prefix, initials, and substring
    /// matches, and counts them in [`SymbolsFound::hidden_near_misses`].
    pub exact_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SymbolHit {
    pub name: String,
    pub container: Option<String>,
    pub kind: SymbolKind,
    #[serde(skip)]
    pub language: Option<String>,
    pub path: String,
    pub line: u32,
    pub end_line: u32,
    pub signature: String,
    /// Set only with `--body`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<Body>,
}

/// Source lines from the first decorator, attribute, or doc comment to `end_line`, at most
/// `--body N` lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Body {
    /// The first line of `text`; at or before the row's `line`.
    pub line: u32,
    pub text: Vec<String>,
}

#[derive(Debug)]
pub struct SymbolsFound {
    pub page: Page<SymbolHit>,
    /// For `Container.name` that matched nothing: other containers that define `name`.
    pub other_containers: Vec<String>,
    /// Near misses that `exact_only` dropped.
    pub hidden_near_misses: usize,
}

/// The match tier, a match inside a word, the name length, the kind rank, a test file, and the
/// path length; smaller sorts first.
type RankKey = (Tier, bool, usize, u8, bool, usize);

struct Ranked {
    key: RankKey,
    row: Row,
}

pub(crate) fn run(
    opened: &Opened,
    query: &SymbolQuery,
    request: &PageRequest,
) -> Result<SymbolsFound> {
    validate_limit(request)?;
    let filter = PathFilter::new(&query.path, &opened.root, &opened.scope)?;
    let languages = language_names(query.language.as_deref())?;
    let description = format!("symbols:{query:?}:{}", opened.scope);
    let needed = opened.needed(&description, request)?;
    let (mut rows, other_containers, hidden_near_misses) = match &query.query {
        Some(text) => {
            validate_text("the symbol query", text)?;
            ranked(
                opened,
                &filter,
                query,
                languages.as_deref(),
                text,
                needed.rows,
            )?
        }
        None => (
            listed(opened, &filter, query, languages.as_deref(), needed.rows)?,
            Vec::new(),
            0,
        ),
    };
    // Only the page's own rows are shown; the rest need no text.
    let shown = rows.iter_mut().skip(needed.offset).take(request.limit);
    add_text(opened, shown, query.body_lines, request.line_chars)?;
    let page = opened.page(
        &description,
        request,
        &filter,
        rows.into_iter().map(|row| row.hit).collect(),
    )?;
    Ok(SymbolsFound {
        page,
        other_containers,
        hidden_near_misses,
    })
}

type NameKey = (Tier, bool, usize);

struct CandidateName {
    id: i64,
    name: Rc<str>,
    key: NameKey,
}

/// The best `rows` definitions whose name matches `text`, best first; for `Container.name` that
/// matched nothing, other containers that define `name`; and the near misses `exact_only` hid.
fn ranked(
    opened: &Opened,
    filter: &PathFilter,
    query: &SymbolQuery,
    languages: Option<&[&str]>,
    text: &str,
    rows: usize,
) -> Result<(Vec<Row>, Vec<String>, usize)> {
    let (container, name) = split_qualified(text);
    let mut cand_names = candidate_names(opened, name)?;
    if cand_names.is_empty() {
        return Ok((Vec::new(), Vec::new(), 0));
    }
    cand_names.sort_unstable_by_key(|candidate| candidate.key);

    let mut all: Vec<Ranked> = Vec::new();
    let mut other_containers: Vec<String> = Vec::new();
    let mut exact_matched = false;
    let mut hidden = 0usize;

    for group in cand_names.chunk_by(|a, b| a.key == b.key) {
        let group_is_exact = group[0].key.0 <= Tier::ExactIgnoringCase;
        let counting_hidden = query.exact_only && exact_matched;
        if counting_hidden && !group_is_exact {
            // Exact rows are already collected; only count surviving non-exact rows for `hidden`.
            let mut group_rows = load_group_rows(opened, filter, query, languages, group)?;
            if let Some(container) = container {
                group_rows
                    .retain(|row| container_matches(Some(container), row.hit.container.as_deref()));
            }
            drop_constructors_beside_their_type(&mut group_rows);
            hidden += group_rows.len();
            continue;
        }
        let mut group_rows = load_group_rows(opened, filter, query, languages, group)?;
        if let Some(container) = container {
            if group_is_exact && all.is_empty() {
                let found_others = keep_in_container(&mut group_rows, name, container);
                if !found_others.is_empty() {
                    other_containers.extend(found_others);
                    other_containers.sort_unstable();
                    other_containers.dedup();
                    other_containers.truncate(5);
                }
            } else {
                group_rows
                    .retain(|row| container_matches(Some(container), row.hit.container.as_deref()));
            }
        }
        drop_constructors_beside_their_type(&mut group_rows);
        if group_is_exact && !group_rows.is_empty() {
            exact_matched = true;
            other_containers.clear();
        }
        for row in group_rows {
            let (tier, inside_word, name_len) = group[0].key;
            all.push(Ranked {
                key: (
                    tier,
                    inside_word,
                    name_len,
                    row.hit.kind.rank(),
                    FileFlags(row.flags).is_test(),
                    row.hit.path.len(),
                ),
                row,
            });
        }
        // Any later `NameKey` group has strictly worse `(tier, inside_word, name.len())`.
        let counting_hidden = query.exact_only && exact_matched;
        if !counting_hidden && all.len() >= rows {
            break;
        }
    }
    if !all.is_empty() {
        other_containers.clear();
    }

    let order = |a: &Ranked, b: &Ranked| {
        let (x, y) = (&a.row, &b.row);
        a.key
            .cmp(&b.key)
            .then_with(|| x.hit.path.cmp(&y.hit.path))
            .then_with(|| x.hit.line.cmp(&y.hit.line))
            .then_with(|| x.column.cmp(&y.column))
            .then_with(|| x.hit.name.cmp(&y.hit.name))
    };
    if all.len() > rows {
        all.select_nth_unstable_by(rows, order);
        all.truncate(rows);
    }
    all.sort_unstable_by(order);
    let found = all.into_iter().map(|ranked| ranked.row).collect();
    Ok((found, other_containers, hidden))
}

/// The first `rows` definitions in the files that pass `filter`, in path and line order.
fn listed(
    opened: &Opened,
    filter: &PathFilter,
    query: &SymbolQuery,
    languages: Option<&[&str]>,
    rows: usize,
) -> Result<Vec<Row>> {
    let mut files = opened.conn.prepare_cached(if languages.is_some() {
        "SELECT f.path, f.flags, f.blob_id, b.language
         FROM files f JOIN blobs b ON b.id = f.blob_id
         WHERE (?1 OR f.flags & 1 = 0)
         ORDER BY f.path"
    } else {
        "SELECT f.path, f.flags, f.blob_id, NULL
         FROM files f
         WHERE f.blob_id IS NOT NULL AND (?1 OR f.flags & 1 = 0)
         ORDER BY f.path"
    })?;
    let mut symbols = opened.conn.prepare_cached(
        "SELECT n.name, s.kind, s.container, s.line, s.end_line, s.col, s.start_line
         FROM symbols s JOIN names n ON n.id = s.name_id
         WHERE s.blob_id = ?1 ORDER BY s.line, s.col",
    )?;
    let mut file_rows = files.query([query.include_generated])?;
    let mut found = Vec::new();
    while let Some(file) = file_rows.next()? {
        let path = col_str(file, 0)?;
        if !opened.accept(path, filter) {
            continue;
        }
        let lang = file.get_ref(3)?.as_str_or_null().map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
        if languages.is_some_and(|names| !lang.is_some_and(|l| names.contains(&l))) {
            continue;
        }
        let flags: u8 = file.get(1)?;
        let blob_id: i64 = file.get(2)?;
        let path = path.to_owned();
        let language = lang.map(str::to_owned);
        let mut in_file = symbols.query([blob_id])?;
        while let Some(row) = in_file.next()? {
            let kind: SymbolKind = row.get(1)?;
            if !query.kind.is_empty() && !query.kind.contains(&kind) {
                continue;
            }
            found.push(Row {
                hit: SymbolHit {
                    name: row.get(0)?,
                    kind,
                    container: row.get(2)?,
                    line: row.get(3)?,
                    end_line: row.get(4)?,
                    signature: String::new(),
                    language: language.clone(),
                    path: path.clone(),
                    body: None,
                },
                flags,
                column: row.get(5)?,
                blob_id,
                start_line: row.get(6)?,
            });
            if found.len() == rows {
                return Ok(found);
            }
        }
    }
    Ok(found)
}

/// Splits `Container.name` or `Container::name` into its container and name.
pub(crate) fn split_qualified(query: &str) -> (Option<&str>, &str) {
    let text = query.trim();
    match text.rsplit_once("::").or_else(|| text.rsplit_once('.')) {
        Some((container, name)) if !container.is_empty() && !name.is_empty() => {
            (Some(container), name)
        }
        _ => (None, text),
    }
}

/// True when no container is wanted, or `found` is the wanted one, ignoring ASCII case.
pub(crate) fn container_matches(wanted: Option<&str>, found: Option<&str>) -> bool {
    wanted.is_none_or(|wanted| found.is_some_and(|found| wanted.eq_ignore_ascii_case(found)))
}

/// A constructor shares its type's name, so a query for the type finds both; the type's row
/// already spans the constructor. A constructor without its type on the list stays.
fn drop_constructors_beside_their_type(rows: &mut Vec<Row>) {
    let has_constructor = rows.iter().any(|row| {
        row.hit.kind == SymbolKind::Method
            && row.hit.container.as_deref() == Some(row.hit.name.as_str())
    });
    if !has_constructor {
        return;
    }
    let types: HashSet<(&str, &str)> = rows
        .iter()
        .filter(|row| row.hit.kind.is_type_like())
        .map(|row| (row.hit.path.as_str(), row.hit.name.as_str()))
        .collect();
    let keep: Vec<bool> = rows
        .iter()
        .map(|row| {
            let hit = &row.hit;
            let constructor =
                hit.kind == SymbolKind::Method && hit.container.as_deref() == Some(&hit.name);
            !constructor || !types.contains(&(hit.path.as_str(), hit.name.as_str()))
        })
        .collect();
    let mut keep = keep.into_iter();
    rows.retain(|_| keep.next().unwrap_or(true));
}

/// Keeps the rows defined in `container`. When none are, returns up to 5 other containers that
/// define `name`, so a wrong guess of the container gets a direction.
fn keep_in_container(rows: &mut Vec<Row>, name: &str, container: &str) -> Vec<String> {
    let in_container = |row: &Row| container_matches(Some(container), row.hit.container.as_deref());
    let mut others: Vec<String> = Vec::new();
    if !rows.iter().any(in_container) {
        others = rows
            .iter()
            .filter(|row| row.hit.name.eq_ignore_ascii_case(name))
            .filter_map(|row| row.hit.container.clone())
            .collect();
        others.sort_unstable();
        others.dedup();
        others.truncate(5);
    }
    rows.retain(in_container);
    others
}

/// Fills each row's signature, and with `body_lines` its body from the stored start line, reading
/// each file once.
fn add_text<'row>(
    opened: &Opened,
    rows: impl Iterator<Item = &'row mut Row>,
    body_lines: Option<u32>,
    line_chars: usize,
) -> Result<()> {
    let mut rows_of: IntMap<i64, Vec<&mut Row>> = IntMap::default();
    for row in rows {
        rows_of.entry(row.blob_id).or_default().push(row);
    }
    let blob_ids: Vec<i64> = rows_of.keys().copied().collect();
    for chunk in blob_ids.chunks(BATCH_SIZE) {
        let bucket = batch_bucket(chunk.len());
        let sql = in_sql(
            "SELECT id, content, language FROM blobs WHERE id IN (",
            bucket,
            ")",
        );
        let mut stmt = opened.conn.prepare_cached(&sql)?;
        let mut blobs = stmt.query(params_from_iter(padded_ids(chunk, bucket)))?;
        while let Some(blob) = blobs.next()? {
            let blob_id: i64 = blob.get(0)?;
            let Some(rows) = rows_of.get_mut(&blob_id) else {
                continue;
            };
            let text = shard::decompress(col_blob(blob, 1)?)?;
            let language: Option<String> = blob.get(2)?;
            let lines: Vec<&str> = text.lines().collect();
            for row in rows.iter_mut() {
                if row.hit.language.is_none() {
                    row.hit.language = language.clone();
                }
                row.hit.signature = signature(&lines, row.hit.line, line_chars);
                let Some(body_lines) = body_lines else {
                    continue;
                };
                let first = row.start_line;
                let last = row.hit.end_line.min(first + body_lines - 1);
                let text = (first..=last)
                    .map(|line| truncate_chars(line_at(&lines, line), line_chars))
                    .collect();
                row.hit.body = Some(Body { line: first, text });
            }
        }
    }
    Ok(())
}

/// How a name matches the query, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    Exact,
    ExactIgnoringCase,
    Prefix,
    Initials,
    Substring,
}

impl Tier {
    fn of(name: &str, name_initials: &str, query: &str, query_lower: &str) -> Self {
        if name == query {
            return Self::Exact;
        }
        if name.eq_ignore_ascii_case(query) {
            return Self::ExactIgnoringCase;
        }
        if matches_at(name, 0, query) {
            return Self::Prefix;
        }
        if name_initials.starts_with(query_lower) {
            return Self::Initials;
        }
        Self::Substring
    }
}

fn matches_at(name: &str, at: usize, query: &str) -> bool {
    name[at..]
        .get(..query.len())
        .is_some_and(|part| part.eq_ignore_ascii_case(query))
}

/// True when `query` occurs in `name` at the start of a word, as `Tree` does in `parseTreeNode`
/// and in `parse_tree`.
fn starts_a_word(name: &str, query: &str) -> bool {
    name.char_indices().any(|(at, current)| {
        let word_start = match name[..at].chars().next_back() {
            None => true,
            Some(previous) if !previous.is_alphanumeric() => true,
            Some(previous) => current.is_uppercase() && !previous.is_uppercase(),
        };
        word_start && matches_at(name, at, query)
    })
}

struct Row {
    hit: SymbolHit,
    column: u32,
    start_line: u32,
    flags: u8,
    blob_id: i64,
}

fn contains_ignore_case(haystack: &str, needle: &str, needle_lower: &str) -> bool {
    if haystack.is_ascii() && needle.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle.as_bytes();
        return h.len() >= n.len() && h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(needle_lower)
}

/// Candidate symbol names ranked by `(tier, inside_word, name.len())` before joining `symbols`.
fn candidate_names(opened: &Opened, name: &str) -> Result<Vec<CandidateName>> {
    let char_count = name.chars().count();
    let sql = if char_count >= 3 {
        "WITH candidates(id) AS (
            SELECT rowid FROM names_fts WHERE names_fts MATCH ?1
            UNION
            SELECT id FROM names WHERE name COLLATE NOCASE >= ?2 AND name COLLATE NOCASE < ?3 AND initials IS NOT NULL
            UNION
            SELECT id FROM names WHERE initials >= ?4 AND initials < ?5 AND initials IS NOT NULL
         )
         SELECT n.id, n.name, n.initials
         FROM candidates c CROSS JOIN names n ON n.id = c.id
         WHERE n.initials IS NOT NULL"
    } else {
        "WITH candidates(id) AS (
            SELECT id FROM names WHERE name COLLATE NOCASE >= ?2 AND name COLLATE NOCASE < ?3 AND initials IS NOT NULL
            UNION
            SELECT id FROM names WHERE initials >= ?4 AND initials < ?5 AND initials IS NOT NULL
         )
         SELECT n.id, n.name, n.initials
         FROM candidates c CROSS JOIN names n ON n.id = c.id
         WHERE n.initials IS NOT NULL"
    };
    let lowered = name.to_lowercase();
    let upper = format!("{name}{}", char::MAX);
    let initials_upper = format!("{lowered}{}", char::MAX);
    let fts_query = if char_count >= 3 {
        fts_trigram_query(name)
    } else {
        String::new()
    };
    let mut statement = opened.conn.prepare_cached(sql)?;
    let mut rows = statement.query(params![fts_query, name, upper, lowered, initials_upper])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let sym_name = col_str(row, 1)?;
        let sym_initials = col_str(row, 2)?;
        let tier = Tier::of(sym_name, sym_initials, name, &lowered);
        // `detail=none` FTS5 matches trigrams in any order; drop false positives before joining.
        if tier == Tier::Substring
            && char_count > 3
            && !contains_ignore_case(sym_name, name, &lowered)
        {
            continue;
        }
        let inside_word = tier == Tier::Substring && !starts_a_word(sym_name, name);
        found.push(CandidateName {
            id,
            key: (tier, inside_word, sym_name.len()),
            name: Rc::from(sym_name),
        });
    }
    Ok(found)
}

fn load_group_rows(
    opened: &Opened,
    filter: &PathFilter,
    query: &SymbolQuery,
    languages: Option<&[&str]>,
    group: &[CandidateName],
) -> Result<Vec<Row>> {
    let mut names_by_id: IntMap<i64, Rc<str>> = IntMap::default();
    names_by_id.reserve(group.len());
    let mut ids: Vec<i64> = Vec::with_capacity(group.len());
    for candidate in group {
        names_by_id.insert(candidate.id, Rc::clone(&candidate.name));
        ids.push(candidate.id);
    }
    let mut found = Vec::new();
    for chunk in ids.chunks(BATCH_SIZE) {
        let bucket = batch_bucket(chunk.len());
        let sql = if languages.is_some() {
            in_sql(
                "SELECT s.name_id, s.kind, s.container, s.line, s.end_line, b.language, f.path, f.flags, s.col, s.blob_id, s.start_line \
                 FROM symbols s INDEXED BY symbols_name \
                 CROSS JOIN blobs b ON b.id = s.blob_id \
                 CROSS JOIN files f ON f.blob_id = s.blob_id AND (? OR f.flags & 1 = 0) \
                 WHERE s.name_id IN (",
                bucket,
                ")",
            )
        } else {
            in_sql(
                "SELECT s.name_id, s.kind, s.container, s.line, s.end_line, NULL, f.path, f.flags, s.col, s.blob_id, s.start_line \
                 FROM symbols s INDEXED BY symbols_name \
                 CROSS JOIN files f ON f.blob_id = s.blob_id AND (? OR f.flags & 1 = 0) \
                 WHERE s.name_id IN (",
                bucket,
                ")",
            )
        };
        let mut statement = opened.conn.prepare_cached(&sql)?;
        let params =
            std::iter::once(i64::from(query.include_generated)).chain(padded_ids(chunk, bucket));
        let mut rows = statement.query(params_from_iter(params))?;
        while let Some(row) = rows.next()? {
            let kind: SymbolKind = row.get(1)?;
            if !query.kind.is_empty() && !query.kind.contains(&kind) {
                continue;
            }
            let path = col_str(row, 6)?;
            if !opened.accept(path, filter) {
                continue;
            }
            let lang = row.get_ref(5)?.as_str_or_null().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    5,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            if languages.is_some_and(|names| !lang.is_some_and(|l| names.contains(&l))) {
                continue;
            }
            let name_id: i64 = row.get(0)?;
            let Some(sym_name) = names_by_id.get(&name_id) else {
                continue;
            };
            found.push(Row {
                hit: SymbolHit {
                    name: sym_name.to_string(),
                    kind,
                    container: row.get(2)?,
                    line: row.get(3)?,
                    end_line: row.get(4)?,
                    signature: String::new(),
                    language: lang.map(str::to_owned),
                    path: path.to_owned(),
                    body: None,
                },
                flags: row.get(7)?,
                column: row.get(8)?,
                blob_id: row.get(9)?,
                start_line: row.get(10)?,
            });
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_substring_at_a_word_start_is_told_from_one_inside_a_word() {
        assert_eq!(
            Tier::of("parseTreeNode", "ptn", "tree", "tree"),
            Tier::Substring
        );
        assert!(starts_a_word("parseTreeNode", "tree"));
        assert!(starts_a_word("parse_tree", "tree"));
        assert!(!starts_a_word("streetreeIndex", "tree"));
    }
}
