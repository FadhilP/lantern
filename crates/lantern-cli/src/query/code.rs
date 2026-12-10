//! `code`: where does this text or pattern occur? Trigrams only filter; the real matcher decides.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeSet, HashMap};

use clap::ValueEnum;
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use regex_syntax::hir::{Class, Hir, HirKind};
use rusqlite::params_from_iter;
use serde::Serialize;

use super::refs::Enclosing;
use super::{
    BATCH_SIZE, IntMap, IntSet, Needed, Opened, Page, PageRequest, PathFilter, batch_bucket,
    col_blob, col_str, dedup_i64, in_sql, language_names, padded_ids, validate_limit,
    validate_text,
};
use crate::error::{Error, Result};
use crate::extract::truncate_chars;
use crate::language::FileFlags;
use crate::limits::{MAX_CONTEXT, MAX_PER_FILE};
use crate::store::{shard, trigram};
use crate::trace;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub enum CodeSort {
    /// Non-generated files first, then score, then path.
    Relevance,
    Path,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CodeQuery {
    pub pattern: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub word: bool,
    pub path: Vec<String>,
    pub language: Option<String>,
    pub per_file: usize,
    pub context: usize,
    pub sort: CodeSort,
    pub include_generated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CodeHit {
    pub path: String,
    /// Matching lines in the file, including those beyond `--per-file`.
    pub match_count: usize,
    pub matches: Vec<LineMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineMatch {
    pub line: usize,
    /// 1-based byte column of the first match on the line.
    pub column: usize,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Vec<String>>,
    /// The innermost definition around the line, for the shown page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enclosing: Option<Enclosing>,
}

#[derive(Debug)]
struct Candidate {
    blob_id: i64,
    /// An upper bound; verification can only lower the score.
    rank: Rank,
}

#[derive(Debug, Clone)]
struct Rank {
    generated: bool,
    score: f64,
    path: String,
}

impl Rank {
    fn order(&self, other: &Self) -> Ordering {
        self.generated
            .cmp(&other.generated)
            .then(other.score.total_cmp(&self.score))
            .then_with(|| self.path.cmp(&other.path))
    }
}

/// Each repeat of a literal adds less than the one before.
fn score(counts: impl Iterator<Item = u32>) -> f64 {
    counts.map(|n| f64::from(n) / (f64::from(n) + 1.0)).sum()
}

#[derive(Debug, Clone)]
struct FileMatches {
    match_count: usize,
    matches: Vec<LineMatch>,
    score: f64,
}

/// Candidates verified per batch; the batch decompresses and matches in parallel.
const VERIFY_BATCH: usize = 64;

/// Bounds the compressed text held at once.
const MAX_VERIFY_BATCH: usize = 4096;

/// Up to this many candidate blobs, looking up their files beats a scan of all files.
const FILE_LOOKUPS: usize = 1024;

pub(crate) fn run(opened: &Opened, query: &CodeQuery, request: &PageRequest) -> Result<CodeFound> {
    // An empty pattern matches every line, as in grep, so `"" -l --path GLOB` lists files.
    if !query.pattern.is_empty() {
        validate_text("the pattern", &query.pattern)?;
    }
    validate_limit(request)?;
    if query.per_file > MAX_PER_FILE {
        return Err(Error::usage(format!(
            "--per-file must be at most {MAX_PER_FILE}"
        )));
    }
    let filter = PathFilter::new(&query.path, &opened.root, &opened.scope)?;
    let languages = language_names(query.language.as_deref())?;
    let description = format!("code:{query:?}:{}", opened.scope);
    let needed = opened.needed(&description, request)?;
    let search = Search {
        opened,
        query,
        request,
        filter: &filter,
        languages: languages.as_deref(),
        needed,
    };
    let (hits, fallback) = search_with_fallback(&search, query)?;
    Ok(CodeFound {
        page: opened.page(&description, request, &filter, hits)?,
        fallback,
    })
}

/// A page of `code` results.
#[derive(Debug)]
pub struct CodeFound {
    pub page: Page<CodeHit>,
    pub fallback: Option<Fallback>,
}

/// What was searched instead of the pattern as given.
#[derive(Debug)]
pub struct Fallback {
    /// Searched as literal alternatives.
    pub parts: Vec<String>,
    /// The syntax error of a `--regex` pattern, such as `unclosed group`. `None` when a literal
    /// `a|b` matched nothing as a whole.
    pub invalid_regex: Option<String>,
}

fn search_with_fallback(
    search: &Search<'_>,
    query: &CodeQuery,
) -> Result<(Vec<CodeHit>, Option<Fallback>)> {
    if query.regex
        && let Some(invalid_regex) = regex_syntax_error(&query.pattern)
    {
        let parts = regex_as_literal_parts(&query.pattern);
        let hits = search.any_literal(&parts)?;
        if !hits.is_empty() {
            let fallback = Fallback {
                parts,
                invalid_regex: Some(invalid_regex),
            };
            return Ok((hits, Some(fallback)));
        }
        // Nothing matched as text either, so the search below returns the regex error.
    }
    let hits = search.hits(&query.pattern, query.regex)?;
    if hits.is_empty()
        && let Some(parts) = literal_alternatives(query)
    {
        let hits = search.any_literal(&parts)?;
        let fallback = Fallback {
            parts,
            invalid_regex: None,
        };
        return Ok((hits, Some(fallback)));
    }
    Ok((hits, None))
}

/// The kind of a syntax error, not of a compile error such as a regex that is too big.
fn regex_syntax_error(pattern: &str) -> Option<String> {
    let error = regex_syntax::Parser::new().parse(pattern).err()?;
    Some(match &error {
        regex_syntax::Error::Parse(error) => error.kind().to_string(),
        regex_syntax::Error::Translate(error) => error.kind().to_string(),
        other => other.to_string(),
    })
}

/// A `--regex` pattern that does not parse is most often names and calls, as in
/// `load(|save(`, sometimes with grep's `\|`; an escaped punctuation character stands for itself.
fn regex_as_literal_parts(pattern: &str) -> Vec<String> {
    let separator = Regex::new(r"\\?\|").expect("valid regex");
    let escaped = Regex::new(r"\\([^\w\s])").expect("valid regex");
    separator
        .split(pattern)
        .map(|part| escaped.replace_all(part, "$1").into_owned())
        .filter(|part| !part.is_empty())
        .collect()
}

/// Agents write `a|b` without `--regex` about one call in five, expecting alternation. Grep's
/// `a\|b` keeps its own hint.
fn literal_alternatives(query: &CodeQuery) -> Option<Vec<String>> {
    if query.regex || query.pattern.contains(r"\|") {
        return None;
    }
    let parts: Vec<String> = query.pattern.split('|').map(str::to_owned).collect();
    let all_filled = parts.iter().all(|part| !part.is_empty());
    let reads_as_alternation =
        Regex::new(r"[^\s|]\|[^\s|]").is_ok_and(|syntax| syntax.is_match(&query.pattern));
    (all_filled && reads_as_alternation).then_some(parts)
}

struct Search<'a> {
    opened: &'a Opened,
    query: &'a CodeQuery,
    request: &'a PageRequest,
    filter: &'a PathFilter,
    languages: Option<&'a [&'a str]>,
    needed: Needed,
}

impl Search<'_> {
    fn any_literal(&self, parts: &[String]) -> Result<Vec<CodeHit>> {
        if parts.is_empty() {
            return Ok(Vec::new());
        }
        let source: Vec<String> = parts.iter().map(|part| regex::escape(part)).collect();
        self.hits(&source.join("|"), true)
    }

    /// The sorted hits up to the end of the page, with the page's definitions named.
    fn hits(&self, pattern: &str, regex: bool) -> Result<Vec<CodeHit>> {
        let (opened, query, request) = (self.opened, self.query, self.request);
        // Clamped, not rejected: the docs promise "up to", and an error costs the caller a turn.
        let context = query.context.min(MAX_CONTEXT);
        let needed = self.needed;
        let source = if regex {
            pattern.to_owned()
        } else {
            regex::escape(pattern)
        };
        let build = |source: &str| {
            RegexBuilder::new(source)
                .case_insensitive(!query.case_sensitive)
                .multi_line(true)
                .crlf(true)
                .build()
        };
        // Checked unwrapped first, so an error shows the pattern as the caller wrote it.
        let mut matcher = build(&source).map_err(|error| {
            Error::usage(format!(
                "invalid regex: {error}{}",
                regex_error_hint(&source)
            ))
        })?;
        if query.word {
            // Half boundaries, as in `rg -w`: no word character right before or after the match.
            matcher = build(&format!(r"\b{{start-half}}(?:{source})\b{{end-half}}"))
                .map_err(|error| Error::usage(format!("invalid regex: {error}")))?;
        }
        let need = need_of(pattern, regex);
        let scored = match query.sort {
            CodeSort::Relevance => need.literals(),
            CodeSort::Path => Vec::new(),
        };
        let candidates = trace::time("candidates", || {
            candidates(opened, query, &need, &scored, self.filter, self.languages)
        })?;

        // A verified file is final once no unverified candidate can rank before it.
        let mut verified: IntMap<i64, Option<FileMatches>> = IntMap::default();
        let mut ready: Vec<(Rank, i64, FileMatches)> = Vec::new();
        let mut hits: Vec<(i64, CodeHit)> = Vec::new();
        let fast_lines = !regex || (!pattern.contains("\\A") && !pattern.contains("\\z"));
        let mut next = 0;
        while hits.len() < needed.rows {
            let best = (0..ready.len()).min_by(|&a, &b| ready[a].0.order(&ready[b].0));
            let settled = best.filter(|&at| {
                candidates
                    .get(next)
                    .is_none_or(|bound| ready[at].0.order(&bound.rank) != Ordering::Greater)
            });
            if let Some(at) = settled {
                let (rank, blob_id, found) = ready.swap_remove(at);
                hits.push((
                    blob_id,
                    CodeHit {
                        path: rank.path,
                        match_count: found.match_count,
                        matches: found.matches,
                    },
                ));
                continue;
            }
            if next == candidates.len() {
                break;
            }
            // Doubling keeps a search with few hits to a few rounds; each missing row needs a file.
            let size = VERIFY_BATCH
                .max(next)
                .max(needed.rows - hits.len())
                .min(MAX_VERIFY_BATCH);
            let batch = &candidates[next..(next + size).min(candidates.len())];
            let _verify = trace::span("verify batch");
            verify(opened, batch, &mut verified, |text| {
                let mut found = find(
                    text,
                    &matcher,
                    query.per_file,
                    context,
                    request.line_chars,
                    fast_lines,
                )?;
                if !scored.is_empty() {
                    let text = trigram::folded(text);
                    found.score = score(
                        scored
                            .iter()
                            .map(|literal| trigram::occurrences(&text, literal)),
                    );
                }
                Some(found)
            })?;
            for candidate in batch {
                if let Some(found) = &verified[&candidate.blob_id] {
                    let rank = Rank {
                        score: found.score,
                        ..candidate.rank.clone()
                    };
                    ready.push((rank, candidate.blob_id, found.clone()));
                }
            }
            next += batch.len();
        }
        trace::time("enclosing", || {
            name_enclosing_batch(
                opened,
                hits.iter_mut().skip(needed.offset).take(request.limit),
            )
        })?;
        Ok(hits.into_iter().map(|(_, hit)| hit).collect())
    }
}

/// A definition's decorators and doc comments count as inside it.
fn name_enclosing_batch<'hit>(
    opened: &Opened,
    shown: impl Iterator<Item = &'hit mut (i64, CodeHit)>,
) -> Result<()> {
    let mut by_blob: IntMap<i64, Vec<&mut LineMatch>> = IntMap::default();
    for (blob_id, hit) in shown {
        if hit.matches.is_empty() {
            continue;
        }
        by_blob
            .entry(*blob_id)
            .or_default()
            .extend(hit.matches.iter_mut());
    }
    if by_blob.is_empty() {
        return Ok(());
    }
    let blob_ids: Vec<i64> = by_blob.keys().copied().collect();
    let mut symbols_of: IntMap<i64, Vec<(Enclosing, i64, i64)>> = IntMap::default();
    for chunk in blob_ids.chunks(BATCH_SIZE) {
        let bucket = batch_bucket(chunk.len());
        let sql = in_sql(
            "SELECT s.blob_id, n.name, s.container, s.kind, s.start_line, s.end_line \
             FROM symbols s JOIN names n ON n.id = s.name_id WHERE s.blob_id IN (",
            bucket,
            ")",
        );
        let mut statement = opened.conn.prepare_cached(&sql)?;
        let mut rows = statement.query(params_from_iter(padded_ids(chunk, bucket)))?;
        while let Some(row) = rows.next()? {
            let blob_id: i64 = row.get(0)?;
            let enclosing = Enclosing {
                name: row.get(1)?,
                container: row.get(2)?,
                kind: row.get(3)?,
            };
            symbols_of
                .entry(blob_id)
                .or_default()
                .push((enclosing, row.get(4)?, row.get(5)?));
        }
    }
    for (blob_id, matches) in by_blob {
        let Some(symbols) = symbols_of.get(&blob_id) else {
            continue;
        };
        for found in matches {
            let line = i64::try_from(found.line).unwrap_or(i64::MAX);
            found.enclosing = symbols
                .iter()
                .filter(|(_, start, end)| (*start..=*end).contains(&line))
                .max_by_key(|&&(_, start, end)| (start, Reverse(end)))
                .map(|(enclosing, _, _)| enclosing.clone());
        }
    }
    Ok(())
}

fn verify<F>(
    opened: &Opened,
    batch: &[Candidate],
    verified: &mut IntMap<i64, Option<FileMatches>>,
    check: F,
) -> Result<()>
where
    F: Fn(&str) -> Option<FileMatches> + Sync,
{
    let mut needed_blobs: Vec<i64> = Vec::new();
    for candidate in batch {
        let blob_id = candidate.blob_id;
        if !verified.contains_key(&blob_id) {
            needed_blobs.push(blob_id);
        }
    }
    dedup_i64(&mut needed_blobs);
    if needed_blobs.is_empty() {
        return Ok(());
    }
    let mut pending: Vec<(i64, Vec<u8>)> = Vec::with_capacity(needed_blobs.len());
    for chunk in needed_blobs.chunks(BATCH_SIZE) {
        let bucket = batch_bucket(chunk.len());
        let sql = in_sql("SELECT id, content FROM blobs WHERE id IN (", bucket, ")");
        let mut statement = opened.conn.prepare_cached(&sql)?;
        let mut rows = statement.query(params_from_iter(padded_ids(chunk, bucket)))?;
        while let Some(row) = rows.next()? {
            pending.push((row.get(0)?, col_blob(row, 1)?.to_vec()));
        }
    }
    let checked: Vec<(i64, Option<FileMatches>)> = pending
        .into_par_iter()
        .map(|(blob_id, compressed)| Ok((blob_id, check(&shard::decompress(&compressed)?))))
        .collect::<Result<_>>()?;
    verified.extend(checked);
    Ok(())
}

fn candidates(
    opened: &Opened,
    query: &CodeQuery,
    need: &Need,
    scored: &[String],
    filter: &PathFilter,
    languages: Option<&[&str]>,
) -> Result<Vec<Candidate>> {
    let mut bounds: HashMap<&str, IntMap<i64, u32>> = HashMap::new();
    for literal in need.literals_ref() {
        bounds.insert(literal, trigram::candidates(&opened.conn, literal)?);
    }
    let blobs = need.blobs(&bounds);
    let allowed = languages
        .map(|names| language_blobs(opened, names))
        .transpose()?;
    let mut candidates = Vec::new();
    for (path, flags, blob_id) in file_rows(opened, blobs.as_ref(), allowed.as_ref(), filter)? {
        let best = score(scored.iter().map(|literal| {
            bounds
                .get(literal.as_str())
                .and_then(|found| found.get(&blob_id))
                .copied()
                .unwrap_or(0)
        }));
        candidates.push(Candidate {
            blob_id,
            rank: Rank {
                // Generated files rank last unless the caller includes them as ordinary files.
                generated: query.sort == CodeSort::Relevance
                    && FileFlags(flags).is_generated()
                    && !query.include_generated,
                score: best,
                path,
            },
        });
    }
    candidates.sort_by(|a, b| a.rank.order(&b.rank));
    Ok(candidates)
}

type FileRow = (String, u8, i64);

fn language_blobs(opened: &Opened, names: &[&str]) -> Result<IntSet<i64>> {
    let mut statement = opened
        .conn
        .prepare_cached("SELECT id FROM blobs WHERE language = ?1")?;
    let mut ids = IntSet::default();
    for name in names {
        for id in statement.query_map([name], |row| row.get(0))? {
            ids.insert(id?);
        }
    }
    Ok(ids)
}

/// `None` means every text file.
fn file_rows(
    opened: &Opened,
    blobs: Option<&IntSet<i64>>,
    allowed: Option<&IntSet<i64>>,
    filter: &PathFilter,
) -> Result<Vec<FileRow>> {
    let mut files: Vec<FileRow> = Vec::new();
    if let Some(blobs) = blobs.filter(|blobs| blobs.len() <= FILE_LOOKUPS) {
        let mut ids: Vec<i64> = blobs
            .iter()
            .copied()
            .filter(|id| allowed.is_none_or(|allowed| allowed.contains(id)))
            .collect();
        ids.sort_unstable();
        for chunk in ids.chunks(BATCH_SIZE) {
            let bucket = batch_bucket(chunk.len());
            let sql = in_sql(
                "SELECT blob_id, path, flags FROM files WHERE blob_id IN (",
                bucket,
                ")",
            );
            let mut statement = opened.conn.prepare_cached(&sql)?;
            let mut rows = statement.query(params_from_iter(padded_ids(chunk, bucket)))?;
            while let Some(row) = rows.next()? {
                let path = col_str(row, 1)?;
                if opened.accept(path, filter) {
                    files.push((path.to_owned(), row.get(2)?, row.get(0)?));
                }
            }
        }
    } else {
        let mut statement = opened
            .conn
            .prepare_cached("SELECT blob_id, path, flags FROM files WHERE blob_id IS NOT NULL")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let blob_id: i64 = row.get(0)?;
            if blobs.is_some_and(|blobs| !blobs.contains(&blob_id))
                || allowed.is_some_and(|allowed| !allowed.contains(&blob_id))
            {
                continue;
            }
            let path = col_str(row, 1)?;
            if opened.accept(path, filter) {
                files.push((path.to_owned(), row.get(2)?, blob_id));
            }
        }
    }
    Ok(files)
}

/// True when a literal pattern reads as a regex, such as `a|b`, `retry\(`, or `foo.*bar`, and
/// would compile as one. `a || b`, `cmd | grep`, and `\n` do not count.
pub(crate) fn looks_like_regex(pattern: &str) -> bool {
    let syntax = Regex::new(r"\\[dwsbDWSB(){}\[\].|*+?^$]|\.[*+]|[^\s|]\|[^\s|]");
    syntax.is_ok_and(|syntax| syntax.is_match(pattern)) && Regex::new(pattern).is_ok()
}

/// An unclosed group is most often a `(` meant literally, as in `retry(|wait(`, and often comes
/// with grep's `\|`, so one retry can fix both.
fn regex_error_hint(pattern: &str) -> String {
    let unclosed = regex_syntax::ast::parse::Parser::new()
        .parse(pattern)
        .is_err_and(|error| matches!(error.kind(), regex_syntax::ast::ErrorKind::GroupUnclosed));
    let mut hint = String::new();
    if unclosed {
        hint.push_str("\nTo match a literal `(`, write `\\(`");
    }
    if pattern.contains("\\|") {
        hint.push_str("\nFor alternation, write `a|b`; `\\|` matches a literal `|`");
    }
    hint
}

/// Line-oriented matching, like `rg`: a match never spans lines. Context windows of nearby
/// matches do not overlap, so each line is shown once. `per_file` 0 only counts.
fn find(
    text: &str,
    matcher: &Regex,
    per_file: usize,
    context: usize,
    line_chars: usize,
    fast_lines: bool,
) -> Option<FileMatches> {
    if fast_lines && context == 0 {
        return find_no_context(text, matcher, per_file, line_chars);
    }
    if !matcher.is_match(text) {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    let cut = |line: &&str| truncate_chars(line, line_chars);
    let around = |range: std::ops::Range<usize>| {
        (context > 0).then(|| lines[range].iter().map(cut).collect::<Vec<String>>())
    };
    let mut count = 0;
    let mut matches: Vec<LineMatch> = Vec::new();
    // One past the last line shown by the previous kept match.
    let mut shown_until = 0;
    for (index, line) in lines.iter().enumerate() {
        let Some(found) = matcher.find(line) else {
            continue;
        };
        count += 1;
        if matches.len() >= per_file {
            continue;
        }
        if let Some(previous) = matches.last_mut()
            && let Some(after) = &mut previous.after
        {
            after.truncate(index.saturating_sub(previous.line));
        }
        let before_start = index.saturating_sub(context).max(shown_until).min(index);
        let after_end = (index + 1 + context).min(lines.len());
        matches.push(LineMatch {
            line: index + 1,
            column: found.start() + 1,
            text: match_text(line, found.start(), line_chars),
            before: around(before_start..index),
            after: around(index + 1..after_end),
            enclosing: None,
        });
        shown_until = after_end;
    }
    (count > 0).then_some(FileMatches {
        match_count: count,
        matches,
        score: 0.0,
    })
}

fn find_no_context(
    text: &str,
    matcher: &Regex,
    per_file: usize,
    line_chars: usize,
) -> Option<FileMatches> {
    let bytes = text.as_bytes();
    let mut count = 0;
    let mut matches: Vec<LineMatch> = Vec::new();
    let mut pos = 0;
    let mut line_num = 1usize;
    let mut counted_to = 0usize;
    while pos < bytes.len() {
        let Some(found) = matcher.find_at(text, pos) else {
            break;
        };
        let start = found.start();
        let line_start = bytes[pos..start]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(pos, |off| pos + off + 1);
        let nl = bytes[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|off| start + off);
        let mut line_end = nl.unwrap_or(bytes.len());
        if line_end > line_start && bytes[line_end - 1] == b'\r' {
            line_end -= 1;
        }
        let line = &text[line_start..line_end];
        let col_start = if found.end() <= line_end {
            Some(start - line_start)
        } else {
            matcher.find(line).map(|in_line| in_line.start())
        };
        if let Some(col_start) = col_start {
            count += 1;
            if matches.len() < per_file {
                line_num += bytes[counted_to..line_start]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count();
                counted_to = line_start;
                matches.push(LineMatch {
                    line: line_num,
                    column: col_start + 1,
                    text: match_text(line, col_start, line_chars),
                    before: None,
                    after: None,
                    enclosing: None,
                });
            }
        }
        pos = match nl {
            Some(idx) => idx + 1,
            None => break,
        };
    }
    (count > 0).then_some(FileMatches {
        match_count: count,
        matches,
        score: 0.0,
    })
}

/// The match line cut to `max` characters. When the match starts too late to show, the text is
/// a window that starts shortly before the match, after a `…`.
fn match_text(line: &str, start: usize, max: usize) -> String {
    let lead = max / 5;
    let start_char = line[..start].chars().count();
    if start_char <= max - lead {
        return truncate_chars(line, max);
    }
    let skip = start_char - lead;
    let window = line
        .char_indices()
        .nth(skip)
        .map_or("", |(byte, _)| &line[byte..]);
    format!("…{}", truncate_chars(window, max))
}

/// What a match requires of the text, as trigram-searchable literals.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Need {
    Anything,
    Literal(String),
    All(Vec<Need>),
    Either(Vec<Need>),
}

fn need_of(pattern: &str, regex: bool) -> Need {
    if !regex {
        return literal(&trigram::folded(pattern));
    }
    // Parsed case-sensitively: the trigram index folds case, so the literals stay a valid filter.
    regex_syntax::ParserBuilder::new()
        .build()
        .parse(pattern)
        .map_or(Need::Anything, |hir| need(&hir))
}

fn need(hir: &Hir) -> Need {
    if let Some(texts) = texts(hir) {
        return any_of(&texts);
    }
    match hir.kind() {
        HirKind::Capture(capture) => need(&capture.sub),
        HirKind::Repetition(repetition) if repetition.min >= 1 => need(&repetition.sub),
        HirKind::Concat(parts) => {
            let mut needs = Vec::new();
            let mut run = BTreeSet::from([String::new()]);
            for part in parts {
                let known = texts(part);
                let longer = known.as_ref().and_then(|tails| joined(&run, tails));
                if let Some(longer) = longer {
                    run = longer;
                    continue;
                }
                needs.push(any_of(&run));
                run = match known {
                    Some(texts) => texts,
                    None => {
                        needs.push(need(part));
                        BTreeSet::from([String::new()])
                    }
                };
            }
            needs.push(any_of(&run));
            Need::all(needs)
        }
        HirKind::Alternation(branches) => Need::either(branches.iter().map(need).collect()),
        _ => Need::Anything,
    }
}

/// More texts than this, and a part of a pattern is not spelled out: each costs an index lookup.
const MAX_TEXTS: usize = 4;

/// Every text the expression can match, folded, when they are few. `(?i)` makes each letter a
/// class of its case variants, which fold to one text.
fn texts(hir: &Hir) -> Option<BTreeSet<String>> {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => Some(BTreeSet::from([String::new()])),
        HirKind::Literal(literal) => {
            let text = std::str::from_utf8(&literal.0).ok()?;
            Some(BTreeSet::from([trigram::folded(text)]))
        }
        HirKind::Class(Class::Unicode(class)) => {
            let members: usize = class.ranges().iter().map(|range| range.len()).sum();
            let folded: BTreeSet<String> = (members <= 2 * MAX_TEXTS).then(|| {
                let chars = class
                    .ranges()
                    .iter()
                    .flat_map(|range| range.start()..=range.end());
                chars.map(|c| trigram::fold(c).to_string()).collect()
            })?;
            (folded.len() <= MAX_TEXTS).then_some(folded)
        }
        HirKind::Capture(capture) => texts(&capture.sub),
        HirKind::Concat(parts) => {
            let mut run = BTreeSet::from([String::new()]);
            for part in parts {
                run = joined(&run, &texts(part)?)?;
            }
            Some(run)
        }
        HirKind::Alternation(branches) => {
            let mut all = BTreeSet::new();
            for branch in branches {
                all.extend(texts(branch)?);
            }
            (all.len() <= MAX_TEXTS).then_some(all)
        }
        _ => None,
    }
}

fn joined(heads: &BTreeSet<String>, tails: &BTreeSet<String>) -> Option<BTreeSet<String>> {
    (heads.len() * tails.len() <= MAX_TEXTS).then(|| {
        heads
            .iter()
            .flat_map(|head| tails.iter().map(move |tail| format!("{head}{tail}")))
            .collect()
    })
}

fn any_of(texts: &BTreeSet<String>) -> Need {
    Need::either(texts.iter().map(|text| literal(text)).collect())
}

/// Trigram search needs at least three characters. `text` must be folded.
fn literal(text: &str) -> Need {
    if text.chars().count() >= 3 {
        Need::Literal(text.to_owned())
    } else {
        Need::Anything
    }
}

impl Need {
    fn all(needs: Vec<Self>) -> Self {
        let mut needs: Vec<Self> = needs
            .into_iter()
            .filter(|need| *need != Self::Anything)
            .collect();
        match needs.len() {
            0 => Self::Anything,
            1 => needs.remove(0),
            _ => Self::All(needs),
        }
    }

    fn either(mut needs: Vec<Self>) -> Self {
        if needs.is_empty() || needs.contains(&Self::Anything) {
            return Self::Anything;
        }
        if needs.len() == 1 {
            return needs.remove(0);
        }
        Self::Either(needs)
    }

    fn literals(&self) -> Vec<String> {
        let mut literals: Vec<String> = Vec::new();
        for literal in self.literals_ref() {
            if !literals.iter().any(|seen| seen == literal) {
                literals.push(literal.to_owned());
            }
        }
        literals
    }

    fn literals_ref(&self) -> Vec<&str> {
        match self {
            Self::Anything => Vec::new(),
            Self::Literal(text) => vec![text.as_str()],
            Self::All(needs) | Self::Either(needs) => {
                needs.iter().flat_map(Self::literals_ref).collect()
            }
        }
    }

    /// `None` when any blob can.
    fn blobs(&self, bounds: &HashMap<&str, IntMap<i64, u32>>) -> Option<IntSet<i64>> {
        match self {
            Self::Anything => None,
            Self::Literal(text) => Some(
                bounds
                    .get(text.as_str())
                    .map(|found| found.keys().copied().collect())
                    .unwrap_or_default(),
            ),
            Self::All(needs) => needs
                .iter()
                .filter_map(|need| need.blobs(bounds))
                .reduce(|a, b| a.intersection(&b).copied().collect()),
            Self::Either(needs) => needs
                .iter()
                .map(|need| need.blobs(bounds))
                .collect::<Option<Vec<_>>>()
                .map(|sets| sets.into_iter().flatten().collect()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Need, looks_like_regex, need_of, trigram};

    #[test]
    fn regex_syntax_in_a_literal_is_told_from_code_punctuation() {
        for pattern in [r"a|b", r"getStats\(", r"Colors\.", "foo.*bar", r"\bword"] {
            assert!(looks_like_regex(pattern), "{pattern}");
        }
        for pattern in ["retry(", "row.id", "a || b", "cmd | grep", r"\n", "a|b("] {
            assert!(!looks_like_regex(pattern), "{pattern}");
        }
    }

    #[test]
    fn literals_become_trigram_filters() {
        let literal = |text: &str| Need::Literal(text.to_owned());
        assert_eq!(need_of("Retry(", false), literal("retry("));
        assert_eq!(need_of("ab", false), Need::Anything);
        assert_eq!(need_of(r"retry\(", true), literal("retry("));
        assert_eq!(
            need_of(r"foo\d+bar", true),
            Need::All(vec![literal("foo"), literal("bar")])
        );
        assert_eq!(
            need_of("(alpha|beta)x", true),
            Need::Either(vec![literal("alphax"), literal("betax")])
        );
        assert_eq!(
            need_of(r"on(Did|Will)Change[A-Z]\w+", true),
            Need::Either(vec![literal("ondidchange"), literal("onwillchange")])
        );
        assert_eq!(
            need_of(r"\b[gs]et\b", true),
            Need::Either(vec![literal("get"), literal("set")])
        );
        assert_eq!(
            need_of("(a|b|c)(d|e|f)xyz", true),
            Need::Either(vec![literal("dxyz"), literal("exyz"), literal("fxyz")])
        );
    }

    #[test]
    fn case_variants_in_a_pattern_fold_to_one_literal() {
        let literal = |text: &str| Need::Literal(text.to_owned());
        assert_eq!(need_of("(?i)Hello_World", true), literal("hello_world"));
        assert_eq!(need_of("(?i)STRASSE", true), literal("strasse"));
        assert_eq!(
            need_of("(?i)Über|[Kk]elvin", true),
            Need::Either(vec![literal("kelvin"), literal(&trigram::folded("über"))])
        );
    }

    #[test]
    fn short_or_optional_parts_force_a_full_scan() {
        for pattern in ["ab|cde", "(?:hello)?", r"\w+", "(?i)he", "[a-z]bc"] {
            assert_eq!(need_of(pattern, true), Need::Anything, "{pattern}");
        }
    }
}
