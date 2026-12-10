//! Compact text for agents and people by default, JSON documents with `--json`, and errors on
//! stderr.

use std::io::Write;

use crate::changes::{ChangedFile, ChangedLine, Move, SymbolStatus, Unparsed};
use crate::error::Error;
use crate::extract::{RefKind, SymbolKind};
use crate::git::FileStatus;
use crate::query::code::CodeHit;
use crate::query::graph::{Edge, Graph, Node, SharedName};
use crate::query::outline::{Outline, OutlineNode};
use crate::query::refs::RefHit;
use crate::query::symbols::SymbolHit;
use crate::query::{Freshness, Page};
use serde::ser::SerializeSeq;
use serde::{Serialize, Serializer};
use serde_json::{Value, json};

/// Document schema version; every stdout document carries it.
const SCHEMA: u32 = 1;
const MAX_ERROR_BYTES: usize = 4 * 1024;

#[derive(Debug)]
pub struct Printer {
    json: bool,
}

impl Printer {
    pub fn new(json: bool) -> Self {
        Self { json }
    }

    pub fn json(&self) -> bool {
        self.json
    }

    /// Prints one text line, such as the `== QUERY` line above each page of a multi-query command.
    pub fn heading(&self, text: &str) -> Result<(), Error> {
        emit(text)
    }

    /// Prints a report as one document; text output gets it indented.
    pub fn document<T: Serialize>(&self, report: &T) -> Result<(), Error> {
        let mut document = to_value(report);
        document["schema"] = json!(SCHEMA);
        drop_nulls(&mut document);
        if self.json {
            emit(&document.to_string())
        } else {
            emit(&serde_json::to_string_pretty(&document).unwrap_or_default())
        }
    }

    /// Prints a page with the `extra` JSON fields; `max_bytes` drops rows from the end until
    /// the output fits.
    ///
    /// A usage error when not even one row fits, since an empty page would repeat forever.
    pub fn page<T: Serialize>(
        &self,
        page: &Page<T>,
        max_bytes: Option<u64>,
        extra: &[(&str, Value)],
        empty: &str,
        text: impl Fn(&[T]) -> Vec<String>,
    ) -> Result<(), Error> {
        let render = |keep: usize| {
            let rows = &page.rows[..keep];
            let next_cursor = if keep < page.rows.len() {
                Some(page.cursor_at(keep))
            } else {
                page.next_cursor.clone()
            };
            if !self.json {
                let mut lines = text(rows);
                // First, so `| head` cannot cut it off.
                if let Some(cursor) = next_cursor {
                    lines.insert(0, format!("-- more: --cursor {cursor}"));
                }
                return joined(&lines, empty);
            }
            let mut document = json!({
                "schema": SCHEMA,
                "freshness": page.freshness,
                "indexed_at": page.indexed_at,
                "results": rows,
            });
            if let Some(cursor) = next_cursor {
                document["truncated"] = json!(true);
                document["next_cursor"] = json!(cursor);
            }
            if page.rows.is_empty() {
                document["hint"] = json!(hint(empty));
            }
            for (key, value) in extra {
                document[*key] = value.clone();
            }
            drop_nulls(&mut document);
            document.to_string()
        };
        emit(&fit(page.rows.len(), max_bytes, render)?)
    }

    /// Prints a graph; `max_bytes` drops the last nodes found, with their edges, until it fits.
    pub fn graph(&self, graph: &Graph, max_bytes: Option<u64>, empty: &str) -> Result<(), Error> {
        let render = |keep: usize| {
            if !self.json {
                return render_graph_text(graph, keep, empty);
            }
            render_graph_json(graph, keep, empty)
        };
        emit(&fit(graph.nodes.len(), max_bytes, render)?)
    }

    /// `unparsed_note` is empty, or the hint for files that ran out of parse time.
    pub fn outline(
        &self,
        outline: &Outline,
        max_bytes: Option<u64>,
        unparsed_note: &str,
    ) -> Result<(), Error> {
        let extra = [
            ("path", json!(outline.path)),
            ("language", json!(outline.language)),
        ];
        let empty = match (outline.language.as_ref(), unparsed_note) {
            (Some(_), "") => "no results".to_owned(),
            (Some(_), note) => format!("no results;{note}"),
            (None, _) => {
                "no results; this file type has no outline. To search its text, try: lantern code \"<text>\" --path <file>".to_owned()
            }
        };
        self.page(&outline.symbols, max_bytes, &extra, &empty, |nodes| {
            let mut lines = Vec::new();
            outline_lines(nodes, 0, &mut lines);
            lines
        })
    }
}

/// The largest of `total` items whose output fits in `max_bytes`, rendered.
///
/// A usage error when items exist but not even one fits.
fn fit(
    total: usize,
    max_bytes: Option<u64>,
    render: impl Fn(usize) -> String,
) -> Result<String, Error> {
    let Some(max_bytes) = max_bytes else {
        return Ok(render(total));
    };
    let fits = |keep: usize| render(keep).len() as u64 <= max_bytes;
    // The output grows with the item count, so search for the largest count that fits.
    let (mut low, mut high) = (0, total);
    while low < high {
        let middle = (low + high).div_ceil(2);
        if fits(middle) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    if low == 0 && total > 0 {
        return Err(Error::usage(format!(
            "--max-bytes {max_bytes} is smaller than one result, which needs {} bytes",
            render(1).len()
        )));
    }
    Ok(render(low))
}

/// One line per definition; with `--body`, its `line:text` source lines follow.
pub fn symbol_lines(hits: &[SymbolHit]) -> Vec<String> {
    let mut lines = Vec::new();
    for hit in hits {
        lines.push(format!(
            "{}:{}-{} {}: {}",
            hit.path,
            hit.line,
            hit.end_line,
            kind_in(hit.kind, hit.container.as_deref()),
            hit.signature
        ));
        let Some(body) = &hit.body else {
            continue;
        };
        for (line, text) in (body.line..).zip(&body.text) {
            lines.push(format!("{line}:{text}"));
        }
        let cut = (hit.end_line + 1 - body.line) as usize - body.text.len();
        if cut > 0 {
            lines.push(format!("-- body cut: {cut} more lines"));
        }
    }
    lines
}

/// One heading per file, then rg-style `line:text` matches and `line-text` context, with an
/// indented `in kind name` line right above a match whose enclosing definition changes.
pub fn code_lines(hits: &[CodeHit]) -> Vec<String> {
    let mut lines = Vec::new();
    for hit in hits {
        let shown = hit.matches.len();
        lines.push(if shown == 0 {
            format!("{} ({} matches)", hit.path, hit.match_count)
        } else if hit.match_count > shown {
            format!("{} ({} matches, {shown} shown)", hit.path, hit.match_count)
        } else {
            hit.path.clone()
        });
        let mut site = None;
        for found in &hit.matches {
            let before = found.before.as_deref().unwrap_or_default();
            let first = found.line - before.len();
            for (offset, text) in before.iter().enumerate() {
                lines.push(format!("{}-{text}", first + offset));
            }
            if found.enclosing.as_ref() != site {
                site = found.enclosing.as_ref();
                lines.push(
                    site.map_or("  not in a named definition".to_owned(), |enclosing| {
                        format!(
                            "  in {} {}",
                            enclosing.kind.as_str(),
                            qualified(enclosing.container.as_deref(), &enclosing.name)
                        )
                    }),
                );
            }
            lines.push(format!("{}:{}", found.line, found.text));
            for (offset, text) in found.after.iter().flatten().enumerate() {
                lines.push(format!("{}-{text}", found.line + 1 + offset));
            }
        }
    }
    lines
}

/// One heading per file with its status and line counts, then one line per changed definition
/// and, with `--diff`, its `+line:text` and `-line:text` lines.
pub fn change_lines(files: &[ChangedFile]) -> Vec<String> {
    let mut lines = Vec::new();
    for file in files {
        let mut notes = Vec::new();
        match (file.status, &file.old_path) {
            (FileStatus::Renamed, Some(old_path)) => notes.push(format!("renamed from {old_path}")),
            (FileStatus::Copied, Some(old_path)) => notes.push(format!("copied from {old_path}")),
            (FileStatus::Modified | FileStatus::Renamed | FileStatus::Copied, _) => {}
            (FileStatus::Added, _) => notes.push("added".to_owned()),
            (FileStatus::Deleted, _) => notes.push("deleted".to_owned()),
            (FileStatus::Untracked, _) => notes.push("untracked".to_owned()),
        }
        notes.push(counts(file.added, file.removed));
        notes.extend(file.unparsed.map(|unparsed| {
            match unparsed {
                Unparsed::Binary => "binary",
                Unparsed::TooLarge => "larger than --max-file-size",
                Unparsed::NoParser => "no parser",
                Unparsed::TimedOut => "parsing ran out of time",
                Unparsed::Unreadable => "unreadable",
                Unparsed::OutOfSync => "the file differs from git's diff",
            }
            .to_owned()
        }));
        notes.retain(|note| !note.is_empty());
        lines.push(if notes.is_empty() {
            file.path.clone()
        } else {
            format!("{} ({})", file.path, notes.join(", "))
        });
        let changed = |line: &ChangedLine| format!("{}{}:{}", line.sign, line.line, line.text);
        lines.extend(file.lines.iter().flatten().map(changed));
        for symbol in &file.symbols {
            let status = match symbol.status {
                SymbolStatus::Added => "added",
                SymbolStatus::Removed => "removed",
                SymbolStatus::Modified => "modified",
                SymbolStatus::Moved => "moved",
            };
            let mut row = format!(
                "  {status} {} {} {}-{}",
                symbol.kind.as_str(),
                qualified(symbol.container.as_deref(), &symbol.name),
                symbol.line,
                symbol.end_line,
            );
            match &symbol.moved {
                Some(Move::From(place)) => row += &format!(" from {}:{}", place.path, place.line),
                Some(Move::To(place)) => row += &format!(" to {}:{}", place.path, place.line),
                None => {}
            }
            let counts = counts(symbol.added, symbol.removed);
            if !counts.is_empty() {
                row += &format!(" ({counts})");
            }
            lines.push(row);
            lines.extend(symbol.lines.iter().flatten().map(changed));
        }
    }
    lines
}

/// `+3 -1`, without a zero side.
fn counts(added: usize, removed: usize) -> String {
    match (added, removed) {
        (0, 0) => String::new(),
        (added, 0) => format!("+{added}"),
        (0, removed) => format!("-{removed}"),
        (added, removed) => format!("+{added} -{removed}"),
    }
}

/// One heading per run of references in the same file.
pub fn ref_lines(hits: &[RefHit]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut file = None;
    for hit in hits {
        if file != Some(hit.path.as_str()) {
            lines.push(hit.path.clone());
            file = Some(hit.path.as_str());
        }
        let site = hit.enclosing.as_ref().map_or(String::new(), |enclosing| {
            format!(
                " in {}",
                qualified(enclosing.container.as_deref(), &enclosing.name)
            )
        });
        lines.push(format!(
            "{}:{} {}{site}: {}",
            hit.line,
            hit.column,
            hit.kind.as_str(),
            hit.text
        ));
    }
    lines
}

fn outline_lines(nodes: &[OutlineNode], depth: usize, lines: &mut Vec<String>) {
    for node in nodes {
        lines.push(format!(
            "{:indent$}{}-{} {} {}",
            "",
            node.line,
            node.end_line,
            node.kind.as_str(),
            node.name,
            indent = depth * 2
        ));
        outline_lines(&node.children, depth + 1, lines);
    }
}

/// `-- truncated` first when cut, and a line for names with several definitions; then nodes as
/// `id kind name path:line`, then edges as `from -> to kind at line N` of the `from` node's file.
fn render_graph_text(graph: &Graph, keep: usize, empty: &str) -> String {
    let nodes = &graph.nodes[..keep];
    let truncated = graph.truncated || keep < graph.nodes.len();
    let mut out = String::with_capacity(nodes.len() * 64 + graph.edges.len() * 28);
    let mut need_newline = false;
    let push_nl = |out: &mut String, need_newline: &mut bool| {
        if *need_newline {
            out.push('\n');
        }
        *need_newline = true;
    };
    if truncated {
        push_nl(&mut out, &mut need_newline);
        out.push_str("-- truncated");
    }
    if !graph.shared_names.is_empty() && !nodes.is_empty() {
        push_nl(&mut out, &mut need_newline);
        out.push_str("-- shared names: ");
        for (index, SharedName { name, definitions }) in graph.shared_names.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            push_escaped(&mut out, name);
            out.push_str(" (");
            push_usize(&mut out, *definitions);
            out.push(')');
        }
        out.push_str("; edges link by name, so one can mean another definition. Edges in the same file come first");
    }
    let mut root_at = 0;
    for node in nodes {
        push_nl(&mut out, &mut need_newline);
        while graph.roots.get(root_at).is_some_and(|&root| root < node.id) {
            root_at += 1;
        }
        let is_root = graph.roots.get(root_at) == Some(&node.id);
        push_usize(&mut out, node.id);
        if node.kind == "file" {
            out.push_str(" file ");
            push_escaped(&mut out, &node.path);
        } else {
            out.push(' ');
            out.push_str(node.kind);
            out.push(' ');
            if let Some(container) = node.container.as_deref() {
                push_escaped(&mut out, container);
                out.push('.');
            }
            push_escaped(&mut out, &node.name);
            out.push(' ');
            push_escaped(&mut out, &node.path);
            out.push(':');
            push_usize(&mut out, node.line as usize);
        }
        if is_root {
            out.push_str(" (root)");
        }
    }
    for edge in &graph.edges {
        if edge.from < keep && edge.to < keep {
            push_nl(&mut out, &mut need_newline);
            push_usize(&mut out, edge.from);
            out.push_str(" -> ");
            push_usize(&mut out, edge.to);
            out.push(' ');
            out.push_str(edge.kind.as_str());
            out.push_str(" at line ");
            push_usize(&mut out, edge.line as usize);
        }
    }
    if !graph.unresolved.is_empty() {
        push_nl(&mut out, &mut need_newline);
        out.push_str("unresolved: ");
        for (index, name) in graph.unresolved.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            push_escaped(&mut out, name);
        }
    }
    if out.is_empty() {
        return empty.to_owned();
    }
    out
}

fn render_graph_json(graph: &Graph, keep: usize, empty: &str) -> String {
    // Field order matches `serde_json::Map` (alphabetical) so output matches `to_value`.
    #[derive(Serialize)]
    struct GraphJson<'a> {
        edges: KeptEdges<'a>,
        freshness: Freshness,
        #[serde(skip_serializing_if = "Option::is_none")]
        hint: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        indexed_at: Option<i64>,
        nodes: KeptNodes<'a>,
        resolution: &'static str,
        roots: KeptRoots<'a>,
        schema: u32,
        #[serde(skip_serializing_if = "KeptSharedNames::is_empty")]
        shared_names: KeptSharedNames<'a>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
        #[serde(skip_serializing_if = "slice_is_empty")]
        unresolved: &'a [String],
    }

    struct KeptEdges<'a>(&'a [Edge], usize);
    impl Serialize for KeptEdges<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            #[derive(Serialize)]
            struct EdgeJson {
                from: usize,
                kind: RefKind,
                line: u32,
                to: usize,
            }
            let mut seq = serializer.serialize_seq(None)?;
            for edge in self.0 {
                if edge.from < self.1 && edge.to < self.1 {
                    seq.serialize_element(&EdgeJson {
                        from: edge.from,
                        kind: edge.kind,
                        line: edge.line,
                        to: edge.to,
                    })?;
                }
            }
            seq.end()
        }
    }

    struct KeptNodes<'a>(&'a [Node]);
    impl Serialize for KeptNodes<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            #[derive(Serialize)]
            struct NodeJson<'a> {
                #[serde(skip_serializing_if = "Option::is_none")]
                container: Option<&'a str>,
                id: usize,
                kind: &'static str,
                line: u32,
                name: &'a str,
                path: &'a str,
            }
            let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
            for node in self.0 {
                seq.serialize_element(&NodeJson {
                    container: node.container.as_deref(),
                    id: node.id,
                    kind: node.kind,
                    line: node.line,
                    name: &node.name,
                    path: &node.path,
                })?;
            }
            seq.end()
        }
    }

    struct KeptRoots<'a>(&'a [usize], usize);
    impl Serialize for KeptRoots<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut seq = serializer.serialize_seq(None)?;
            for &root in self.0 {
                if root < self.1 {
                    seq.serialize_element(&root)?;
                }
            }
            seq.end()
        }
    }

    struct KeptSharedNames<'a>(&'a [SharedName]);
    impl KeptSharedNames<'_> {
        fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
    }
    impl Serialize for KeptSharedNames<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            #[derive(Serialize)]
            struct SharedNameJson<'a> {
                definitions: usize,
                name: &'a str,
            }
            let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
            for item in self.0 {
                seq.serialize_element(&SharedNameJson {
                    definitions: item.definitions,
                    name: &item.name,
                })?;
            }
            seq.end()
        }
    }

    fn slice_is_empty<T>(slice: &[T]) -> bool {
        slice.is_empty()
    }

    let view = GraphJson {
        edges: KeptEdges(&graph.edges, keep),
        freshness: graph.freshness,
        hint: graph.nodes.is_empty().then(|| hint(empty)).flatten(),
        indexed_at: graph.indexed_at,
        nodes: KeptNodes(&graph.nodes[..keep]),
        resolution: graph.resolution,
        roots: KeptRoots(&graph.roots, keep),
        schema: SCHEMA,
        shared_names: KeptSharedNames(&graph.shared_names),
        truncated: graph.truncated || keep < graph.nodes.len(),
        unresolved: &graph.unresolved,
    };
    serde_json::to_string(&view).expect("graph serializes to JSON")
}

fn push_usize(out: &mut String, mut value: usize) {
    let mut buf = [0u8; 20];
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    // SAFETY: `buf[at..]` contains only ASCII digits `'0'..='9'`.
    out.push_str(unsafe { std::str::from_utf8_unchecked(&buf[at..]) });
}

fn push_escaped(out: &mut String, text: &str) {
    if text
        .bytes()
        .all(|b| (0x20..0x7F).contains(&b) || b == b'\t')
    {
        out.push_str(text);
        return;
    }
    for c in text.chars() {
        if c.is_control() && c != '\t' {
            for escaped in c.escape_debug() {
                out.push(escaped);
            }
        } else {
            out.push(c);
        }
    }
}

fn kind_in(kind: SymbolKind, container: Option<&str>) -> String {
    match container {
        Some(container) => format!("{} in {container}", kind.as_str()),
        None => kind.as_str().to_owned(),
    }
}

fn qualified(container: Option<&str>, name: &str) -> String {
    match container {
        Some(container) => format!("{container}.{name}"),
        None => name.to_owned(),
    }
}

/// The hint of an `empty` text, for JSON; `None` for a bare `no results`.
fn hint(empty: &str) -> Option<&str> {
    empty.strip_prefix("no results;").map(str::trim)
}

/// `empty` is the text for no lines: `no results`, or that with a hint toward a better command.
fn joined(lines: &[String], empty: &str) -> String {
    if lines.is_empty() {
        return empty.to_owned();
    }
    // Each element is one line: a newline in a file name must not print a fake result line, and
    // an escape sequence must not reach the terminal.
    let capacity: usize = lines.iter().map(String::len).sum::<usize>() + lines.len();
    let mut out = String::with_capacity(capacity);
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        push_escaped(&mut out, line);
    }
    out
}

/// Absent fields cost an agent nothing to read, so null fields are left out.
fn drop_nulls(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, field| !field.is_null());
            map.values_mut().for_each(drop_nulls);
        }
        Value::Array(items) => items.iter_mut().for_each(drop_nulls),
        _ => {}
    }
}

pub fn print_error(json: bool, code: &str, message: &str) {
    let mut message = message.to_owned();
    if message.len() > MAX_ERROR_BYTES {
        let mut end = MAX_ERROR_BYTES;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
    }
    let text = if json {
        json!({ "error": { "code": code, "message": message } }).to_string()
    } else {
        format!("lantern: {message}")
    };
    let _ = writeln!(std::io::stderr(), "{text}");
}

fn to_value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("report types serialize to JSON")
}

/// Writes one line to stdout; a closed pipe ends the output quietly.
fn emit(text: &str) -> Result<(), Error> {
    match writeln!(std::io::stdout().lock(), "{text}") {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => {
            Err(Error::failure(format!("stdout: {error}")))
        }
        _ => Ok(()),
    }
}
