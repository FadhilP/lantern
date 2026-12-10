//! Queries over the shard of one root.

pub(crate) mod code;
pub(crate) mod graph;
pub(crate) mod outline;
pub(crate) mod refs;
pub(crate) mod symbols;

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use rusqlite::Connection;
use serde::Serialize;

use crate::error::{Error, ErrorKind, Result};
use crate::extract::truncate_chars;
use crate::home::Home;
use crate::language::Language;
use crate::limits::{MAX_LIMIT, MAX_QUERY_CHARS, MAX_SIGNATURE_CHARS};
use crate::paths;
use crate::store::shard;
use crate::workspace::Resolved;

pub(crate) const BATCH_SIZE: usize = 128;

#[derive(Default)]
pub(crate) struct IntHasher(u64);

impl Hasher for IntHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(byte)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_i64(&mut self, value: i64) {
        self.write_u64(value.cast_unsigned());
    }
}

pub(crate) type IntMap<K, V> = HashMap<K, V, BuildHasherDefault<IntHasher>>;
pub(crate) type IntSet<K> = HashSet<K, BuildHasherDefault<IntHasher>>;

pub(crate) fn batch_bucket(len: usize) -> usize {
    if len <= 1 {
        1
    } else if len <= 8 {
        8
    } else if len <= 32 {
        32
    } else {
        BATCH_SIZE
    }
}

pub(crate) fn in_sql(prefix: &str, count: usize, suffix: &str) -> String {
    let mut sql = String::with_capacity(prefix.len() + count * 2 + suffix.len());
    sql.push_str(prefix);
    for i in 0..count {
        if i > 0 {
            sql.push(',');
        }
        sql.push('?');
    }
    sql.push_str(suffix);
    sql
}

/// Pads `ids` to `bucket` by repeating the last id so SQLite reuses one cached `IN` statement.
pub(crate) fn padded_ids(ids: &[i64], bucket: usize) -> impl Iterator<Item = i64> + '_ {
    let pad = ids.last().copied().unwrap_or(0);
    ids.iter()
        .copied()
        .chain(std::iter::repeat_n(pad, bucket.saturating_sub(ids.len())))
}

pub(crate) fn dedup_i64(values: &mut Vec<i64>) {
    if values.len() > 1 {
        values.sort_unstable();
        values.dedup();
    }
}

pub(crate) fn col_str<'row>(
    row: &'row rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<&'row str> {
    row.get_ref(index)?.as_str().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

pub(crate) fn col_blob<'row>(
    row: &'row rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<&'row [u8]> {
    row.get_ref(index)?.as_blob().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Blob,
            Box::new(error),
        )
    })
}

/// Whether a query refreshed first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Freshness {
    /// The query walked the tree and refreshed before it ran.
    Walk,
    /// The query used the committed state without a refresh.
    Stale,
}

/// The page a list query returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageRequest {
    pub limit: usize,
    pub cursor: Option<String>,
    /// Longer line text is cut, with `…`.
    pub line_chars: usize,
}

/// One page of results.
#[derive(Debug, Clone)]
pub struct Page<T> {
    pub freshness: Freshness,
    pub indexed_at: Option<i64>,
    pub rows: Vec<T>,
    pub next_cursor: Option<String>,
    /// Counted only for an empty page.
    pub incomplete: shard::Incomplete,
    cursor: CursorBase,
}

impl<T> Page<T> {
    /// The same page with its rows replaced.
    pub fn try_map<U>(self, map: impl FnOnce(Vec<T>) -> Result<Vec<U>>) -> Result<Page<U>> {
        Ok(Page {
            freshness: self.freshness,
            indexed_at: self.indexed_at,
            rows: map(self.rows)?,
            next_cursor: self.next_cursor,
            incomplete: self.incomplete,
            cursor: self.cursor,
        })
    }

    /// A cursor that resumes at `row` of this page; used when a byte cap drops rows.
    #[must_use]
    pub fn cursor_at(&self, row: usize) -> String {
        self.cursor.encode(self.cursor.offset + row)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CursorBase {
    offset: usize,
    query: String,
    state: String,
}

impl CursorBase {
    fn encode(&self, offset: usize) -> String {
        format!("{offset}.{}.{}", self.query, self.state)
    }
}

const INVALID_CURSOR: &str =
    "invalid cursor; pass the value after `-- more: --cursor` on the last page, unchanged";

/// The shard of one root, open for one query.
#[derive(Debug)]
pub(crate) struct Opened {
    pub conn: Connection,
    pub root: PathBuf,
    /// The start directory relative to the root; results outside it are dropped.
    pub scope: String,
    pub freshness: Freshness,
    pub indexed_at: Option<i64>,
    /// The root and its generation; a cursor from another state is stale.
    state: String,
}

pub(crate) fn open(home: &Home, resolved: &Resolved, freshness: Freshness) -> Result<Opened> {
    try_open(home, resolved, freshness)?.ok_or_else(|| {
        Error::failure(format!(
            "{} is not indexed; run `lantern index` first",
            resolved.target.root.display()
        ))
    })
}

pub(crate) fn try_open(
    home: &Home,
    resolved: &Resolved,
    freshness: Freshness,
) -> Result<Option<Opened>> {
    let Some(conn) = shard::open_existing(&home.shard_path(&resolved.target.root_key))? else {
        return Ok(None);
    };
    from_conn(conn, resolved, freshness)
}

/// Wraps an already-open shard connection in a read-only query snapshot.
pub(crate) fn from_conn(
    conn: Connection,
    resolved: &Resolved,
    freshness: Freshness,
) -> Result<Option<Opened>> {
    conn.set_prepared_statement_cache_capacity(64);
    // One read transaction, so every statement of the query sees one commit.
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA cache_size = -65536; BEGIN")?;
    let Some(meta) = shard::meta(&conn)? else {
        return Ok(None);
    };
    let state = format!("{}\0{}", meta.root_key, meta.generation);
    Ok(Some(Opened {
        conn,
        root: resolved.target.root.clone(),
        scope: resolved.scope.clone(),
        freshness,
        indexed_at: meta.indexed_at,
        state: blake3::hash(state.as_bytes()).to_hex()[..16].to_owned(),
    }))
}

impl Opened {
    /// True when `path` passes the scope and the glob.
    pub fn accept(&self, path: &str, filter: &PathFilter) -> bool {
        paths::is_within(path, &self.scope) && filter.matches(path)
    }

    /// Why an empty result may be empty.
    pub fn incomplete(&self, filter: &PathFilter) -> Result<shard::Incomplete> {
        let mut incomplete = shard::incomplete(&self.conn)?;
        incomplete.no_file_in_path = !filter.is_empty() && !self.any_file_passes(filter)?;
        Ok(incomplete)
    }

    fn any_file_passes(&self, filter: &PathFilter) -> Result<bool> {
        let mut statement = self.conn.prepare("SELECT path FROM files")?;
        let paths = statement.query_map([], |row| row.get::<_, String>(0))?;
        for path in paths {
            if self.accept(&path?, filter) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Cuts one page from rows sorted in their final order.
    pub fn page<T>(
        &self,
        query: &str,
        request: &PageRequest,
        filter: &PathFilter,
        rows: Vec<T>,
    ) -> Result<Page<T>> {
        let mut page = page(&self.state, query, request, rows)?;
        page.freshness = self.freshness;
        page.indexed_at = self.indexed_at;
        if page.rows.is_empty() {
            page.incomplete = self.incomplete(filter)?;
        }
        Ok(page)
    }

    /// Which sorted rows a page needs.
    pub fn needed(&self, query: &str, request: &PageRequest) -> Result<Needed> {
        let offset = start(&self.state, query, request)?.offset;
        Ok(Needed {
            offset,
            rows: offset + request.limit + 1,
        })
    }
}

/// Decodes the request cursor and checks it belongs to this query and to `state`, which names
/// what the rows came from.
fn start(state: &str, query: &str, request: &PageRequest) -> Result<CursorBase> {
    let query = blake3::hash(query.as_bytes()).to_hex()[..16].to_owned();
    let offset = match &request.cursor {
        None => 0,
        Some(cursor) => {
            let mut parts = cursor.splitn(3, '.');
            let (Some(offset), Some(for_query), Some(for_state)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return Err(Error::usage(INVALID_CURSOR));
            };
            let offset: usize = offset.parse().map_err(|_| Error::usage(INVALID_CURSOR))?;
            if offset.checked_add(request.limit + 1).is_none() {
                return Err(Error::usage(INVALID_CURSOR));
            }
            if for_query != query {
                return Err(Error::usage("the cursor belongs to a different query"));
            }
            if for_state != state {
                return Err(Error::new(
                    ErrorKind::StaleCursor,
                    "results changed; run the query again without --cursor",
                ));
            }
            offset
        }
    };
    Ok(CursorBase {
        offset,
        query,
        state: state.to_owned(),
    })
}

/// Cuts one page from rows sorted in their final order. For a result without a shard, the page
/// reads as fresh.
pub(crate) fn page<T>(
    state: &str,
    query: &str,
    request: &PageRequest,
    rows: Vec<T>,
) -> Result<Page<T>> {
    let cursor = start(state, query, request)?;
    let mut rows: Vec<T> = rows.into_iter().skip(cursor.offset).collect();
    let next_cursor =
        (rows.len() > request.limit).then(|| cursor.encode(cursor.offset + request.limit));
    rows.truncate(request.limit);
    Ok(Page {
        freshness: Freshness::Walk,
        indexed_at: None,
        rows,
        next_cursor,
        incomplete: shard::Incomplete::default(),
        cursor,
    })
}

/// The sorted rows a page needs: `rows` counts the skipped rows before `offset`, the page, and
/// one row to detect more.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Needed {
    pub offset: usize,
    pub rows: usize,
}

/// The `--path` globs, resolved against the start directory. A path passes if any include glob
/// matches (or there is none) and no `!` exclude glob matches.
#[derive(Debug, Default)]
pub(crate) struct PathFilter {
    includes: Vec<GlobMatcher>,
    excludes: Vec<GlobMatcher>,
}

impl PathFilter {
    pub fn new(globs: &[String], root: &Path, cwd_scope: &str) -> Result<Self> {
        let mut filter = Self::default();
        for glob in globs {
            let (list, glob) = match glob.strip_prefix('!') {
                Some(excluded) => (&mut filter.excludes, excluded),
                None => (&mut filter.includes, glob.as_str()),
            };
            // One reading of an ambiguous glob may not compile, such as `a\[b` read with `\`
            // as a separator; the value fails only when no reading compiles.
            let mut first_error = None;
            let before = list.len();
            for text in glob_readings(glob) {
                match compile_path_glob(&text, root, cwd_scope) {
                    Ok(matcher) => list.push(matcher),
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
            if list.len() == before
                && let Some(error) = first_error
            {
                return Err(error);
            }
        }
        Ok(filter)
    }

    pub fn is_empty(&self) -> bool {
        self.includes.is_empty() && self.excludes.is_empty()
    }

    pub fn matches(&self, full: &str) -> bool {
        let included =
            self.includes.is_empty() || self.includes.iter().any(|glob| glob.is_match(full));
        included && !self.excludes.iter().any(|glob| glob.is_match(full))
    }
}

/// The globs a `--path` value can mean: as written, the folder it names, and with brackets and
/// braces as text. On Windows `\` is a separator, so `\[` is read both as a separator and as an
/// escape.
fn glob_readings(glob: &str) -> Vec<String> {
    let mut bases = Vec::new();
    if cfg!(windows) {
        bases.push(glob.replace('\\', "/"));
        bases.extend(without_bracket_escapes(glob));
    } else {
        bases.push(glob.to_owned());
    }
    let mut readings = Vec::new();
    for base in bases {
        readings.extend(inside_folder(&base));
        if let Some(literal) = brackets_as_text(&base) {
            readings.push(literal);
            let names_folder = !base.contains(['*', '?']);
            if names_folder && let Some(folder) = folder_glob(&base) {
                readings.push(brackets_as_text(&folder).unwrap_or(folder));
            }
        }
        readings.push(base);
    }
    readings
}

/// `app\[id\]` as `app[id]`, for `brackets_as_text`. Windows names cannot hold `*` or `?`, so
/// only brackets and braces need an escape.
fn without_bracket_escapes(glob: &str) -> Option<String> {
    let escapes = [r"\[", r"\]", r"\{", r"\}"];
    if !escapes.iter().any(|escape| glob.contains(escape)) {
        return None;
    }
    let mut text = glob.to_owned();
    for escape in escapes {
        text = text.replace(escape, &escape[1..]);
    }
    Some(text)
}

/// A value without glob syntax can name a folder, as in `--path src`; the folder's files then
/// match too. Without a `/`, the folder matches at any depth, like any glob without one.
fn inside_folder(glob: &str) -> Option<String> {
    if glob.contains(['*', '?', '[', '{']) {
        return None;
    }
    folder_glob(glob)
}

fn folder_glob(glob: &str) -> Option<String> {
    let folder = glob.trim_end_matches(['/', '\\']);
    if folder.is_empty() {
        return None;
    }
    let anchored = folder.contains(['/', '\\']) || folder == "." || folder == "..";
    if anchored {
        Some(format!("{folder}/**"))
    } else {
        Some(format!("**/{folder}/**"))
    }
}

/// Folder names such as Next.js `[id]` and `[...path]` are text, not a character class. A
/// character after `\` is already escaped and stays as it is.
fn brackets_as_text(glob: &str) -> Option<String> {
    if !glob.contains(['[', ']', '{', '}']) {
        return None;
    }
    let mut text = String::with_capacity(glob.len() + 8);
    let mut escaped = false;
    for c in glob.chars() {
        let bracket = matches!(c, '[' | ']' | '{' | '}');
        if bracket && !escaped {
            text.push('[');
            text.push(c);
            text.push(']');
        } else {
            text.push(c);
        }
        escaped = c == '\\' && !escaped;
    }
    Some(text)
}

fn compile_path_glob(glob: &str, root: &Path, cwd_scope: &str) -> Result<GlobMatcher> {
    // Windows users type `\`; globset reads it as an escape.
    let glob = if cfg!(windows) {
        glob.replace('\\', "/")
    } else {
        glob.to_owned()
    };
    let absolute = glob.starts_with('/') || glob.contains(':');
    let (glob, cwd_scope) = if absolute {
        let inside = within_root(&glob, root).ok_or_else(|| {
            Error::usage(
                "--path is outside the workspace; give it relative to the current directory",
            )
        })?;
        (inside, "")
    } else {
        (glob, cwd_scope)
    };
    let pattern = if glob.contains('/') {
        paths::resolve_lexically(cwd_scope, &glob)
    } else {
        Some(paths::join(cwd_scope, &format!("**/{glob}")))
    }
    .ok_or_else(|| Error::usage("--path escapes the workspace"))?;
    Ok(GlobBuilder::new(&pattern)
        .literal_separator(true)
        .build()
        .map_err(|error| Error::usage(format!("invalid --path glob: {error}")))?
        .compile_matcher())
}

/// An absolute `/`-separated glob as a glob relative to `root`, when it lies inside it.
fn within_root(glob: &str, root: &Path) -> Option<String> {
    let root = root.to_string_lossy().replace('\\', "/");
    let root = root.trim_end_matches('/');
    let head = glob.get(..root.len())?;
    let same_root = if cfg!(windows) {
        head.eq_ignore_ascii_case(root)
    } else {
        head == root
    };
    if !same_root {
        return None;
    }
    match &glob[root.len()..] {
        "" | "/" => Some("**".to_owned()),
        rest => rest.strip_prefix('/').map(str::to_owned),
    }
}

/// The stored language names that `--language` selects.
pub(crate) fn language_names(filter: Option<&str>) -> Result<Option<Vec<&'static str>>> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    let language = Language::from_name(&filter.to_ascii_lowercase()).ok_or_else(|| {
        let known: Vec<&str> = Language::ALL
            .iter()
            .map(|language| language.name())
            .collect();
        Error::usage(format!(
            "unknown language {filter:?}; expected one of {}",
            known.join(", ")
        ))
    })?;
    Ok(Some(match language {
        Language::TypeScript => vec![Language::TypeScript.name(), Language::Tsx.name()],
        other => vec![other.name()],
    }))
}

/// Rejects empty, oversized, or multi-line query text.
pub(crate) fn validate_text(what: &str, text: &str) -> Result<()> {
    if text.trim().is_empty() {
        return Err(Error::usage(format!("{what} must not be empty")));
    }
    if text.chars().count() > MAX_QUERY_CHARS {
        return Err(Error::usage(format!(
            "{what} is longer than {MAX_QUERY_CHARS} characters"
        )));
    }
    if text.contains(['\0', '\r', '\n']) {
        return Err(Error::usage(format!(
            "{what} must not contain NUL, CR, or LF"
        )));
    }
    Ok(())
}

pub(crate) fn validate_limit(request: &PageRequest) -> Result<()> {
    if request.limit == 0 || request.limit > MAX_LIMIT {
        return Err(Error::usage(format!(
            "--limit must be between 1 and {MAX_LIMIT}"
        )));
    }
    Ok(())
}

/// A definition's line as results show it.
pub(crate) fn signature(lines: &[&str], line: u32, line_chars: usize) -> String {
    truncate_chars(
        line_at(lines, line).trim(),
        line_chars.min(MAX_SIGNATURE_CHARS),
    )
}

/// The 1-based `line` of `str::lines` output; empty past the end.
pub(crate) fn line_at<'text>(lines: &[&'text str], line: u32) -> &'text str {
    (line as usize)
        .checked_sub(1)
        .and_then(|index| lines.get(index))
        .copied()
        .unwrap_or_default()
}

/// Trigram `AND` query for `detail=none` FTS5; callers verify exact substring order in Rust.
pub(crate) fn fts_trigram_query(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut parts: Vec<String> = Vec::with_capacity(chars.len().saturating_sub(2));
    for window in chars.windows(3) {
        let mut tri = String::with_capacity(8);
        tri.push('"');
        for &c in window {
            if c == '"' {
                tri.push('"');
            }
            tri.push(c);
        }
        tri.push('"');
        if !parts.contains(&tri) {
            parts.push(tri);
        }
    }
    parts.join(" AND ")
}
