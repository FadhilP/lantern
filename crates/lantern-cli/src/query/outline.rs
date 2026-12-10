//! `outline`: what is in this file? Symbols nested by line range and by container.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::OptionalExtension;
use serde::Serialize;

use super::{Opened, Page, PageRequest, PathFilter, signature, validate_limit};
use crate::error::{Error, Result};
use crate::extract::{self, SymbolKind};
use crate::fsmeta::{self, Content};
use crate::language::{FileFlags, Language};
use crate::paths;
use crate::store::shard;

/// One file's symbols; a page holds top-level symbols, each with all of its children.
#[derive(Debug, Clone)]
pub struct Outline {
    pub path: String,
    pub language: Option<String>,
    pub symbols: Page<OutlineNode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutlineNode {
    pub name: String,
    pub kind: SymbolKind,
    pub line: u32,
    pub end_line: u32,
    pub signature: String,
    #[serde(skip)]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<OutlineNode>,
}

/// `file` is relative to the directory `base` of the root. A file on the disk that the index
/// lacks, such as an ignored one, is parsed from the disk.
pub(crate) fn run(
    opened: &Opened,
    base: &str,
    file: &str,
    max_file_size: u64,
    request: &PageRequest,
) -> Result<Outline> {
    validate_limit(request)?;
    let full = paths::resolve_lexically(base, &file.replace('\\', "/"))
        .filter(|full| !full.is_empty())
        .ok_or_else(|| Error::usage(format!("{file} is outside the workspace")))?;
    let stored: Option<(Option<i64>, Option<String>, u8)> = opened
        .conn
        .query_row(
            "SELECT f.blob_id, b.language, f.flags
             FROM files f LEFT JOIN blobs b ON b.id = f.blob_id WHERE f.path = ?1",
            [&full],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let shown = paths::from_dir(&opened.scope, &full);
    let (blob_id, language) = match stored {
        Some((Some(blob_id), language, _)) => (blob_id, language),
        Some((None, _, flags)) if flags & FileFlags::UNREADABLE != 0 => {
            return Err(Error::failure(format!(
                "{shown} could not be opened at the last refresh (access denied or locked), so it has no outline"
            )));
        }
        Some((None, _, _)) => {
            return Err(Error::failure(format!(
                "{shown} is binary or larger than --max-file-size, so it has no outline"
            )));
        }
        None => {
            let on_disk = opened.root.join(&full);
            if on_disk.is_file() {
                let mut outline = from_disk(&on_disk, &shown, max_file_size, request)?;
                outline.path = full;
                return Ok(outline);
            }
            return Err(not_indexed(opened, &full, &shown)?);
        }
    };
    let mut statement = opened.conn.prepare_cached(
        "SELECT n.name, s.kind, s.line, s.end_line, s.container
         FROM symbols s JOIN names n ON n.id = s.name_id
         WHERE s.blob_id = ?1 ORDER BY s.line, s.end_line DESC, s.col",
    )?;
    let raw: Vec<(String, SymbolKind, u32, u32, Option<String>)> = statement
        .query_map([blob_id], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let flat: Vec<OutlineNode> = if raw.is_empty() {
        Vec::new()
    } else {
        let text = shard::blob_text(&opened.conn, blob_id)?;
        let lines: Vec<&str> = text.lines().collect();
        raw.into_iter()
            .map(|(name, kind, line, end_line, container)| OutlineNode {
                name,
                kind,
                line,
                end_line,
                signature: signature(&lines, line, request.line_chars),
                container,
                children: Vec::new(),
            })
            .collect()
    };
    let symbols = opened.page(
        &format!("outline:{full}"),
        request,
        &PathFilter::default(),
        nest(flat),
    )?;
    Ok(Outline {
        path: full,
        language,
        symbols,
    })
}

/// The outline of a file that no index holds, parsed from the disk and not stored.
pub(crate) fn from_disk(
    path: &Path,
    shown: &str,
    max_file_size: u64,
    request: &PageRequest,
) -> Result<Outline> {
    validate_limit(request)?;
    let stat = fsmeta::lstat(path).map_err(|error| Error::io(path, &error))?;
    let text = match fsmeta::read_stable(path, &stat, max_file_size)? {
        Content::Text(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Content::Binary | Content::TooLarge => {
            return Err(Error::failure(format!(
                "{shown} is binary or larger than --max-file-size, so it has no outline"
            )));
        }
        Content::Unreadable => {
            return Err(Error::failure(format!(
                "{shown} could not be opened (access denied or locked), so it has no outline"
            )));
        }
    };
    let language = Language::detect(shown, &text);
    let extraction = language.map(|language| extract::extract_symbols(language, &text));
    let lines: Vec<&str> = text.lines().collect();
    let mut symbols: Vec<extract::Symbol> = extraction
        .as_ref()
        .map(|extraction| extraction.symbols.clone())
        .unwrap_or_default();
    symbols.sort_by_key(|symbol| (symbol.line, std::cmp::Reverse(symbol.end_line), symbol.col));
    let flat = symbols
        .into_iter()
        .map(|symbol| OutlineNode {
            signature: signature(&lines, symbol.line, request.line_chars),
            name: symbol.name,
            kind: symbol.kind,
            line: symbol.line,
            end_line: symbol.end_line,
            container: symbol.container,
            children: Vec::new(),
        })
        .collect();
    let hash = blake3::hash(text.as_bytes()).to_hex();
    let mut page = super::page(
        &hash[..16],
        &format!("outline:{shown}"),
        request,
        nest(flat),
    )?;
    if page.rows.is_empty() && extraction.is_some_and(|extraction| extraction.timed_out) {
        page.incomplete.unparsed_files = 1;
    }
    Ok(Outline {
        path: shown.to_owned(),
        language: language.map(|language| language.name().to_owned()),
        symbols: page,
    })
}

/// Indexed files listed when `outline` gets a folder.
const FOLDER_LISTING: usize = 10;

/// The error for a path the index lacks: the files inside it when it is a folder, or else indexed
/// text files of the same name, since the caller often guessed the folder.
fn not_indexed(opened: &Opened, full: &str, shown: &str) -> Result<Error> {
    let prefix = format!("{full}/");
    let upper = format!("{full}0");
    let mut statement = opened.conn.prepare_cached(
        "SELECT path FROM files WHERE blob_id IS NOT NULL
           AND path >= ?1 AND path < ?2
         ORDER BY path LIMIT ?3",
    )?;
    let inside: Vec<String> = statement
        .query_map(
            rusqlite::params![prefix, upper, (FOLDER_LISTING + 1) as i64],
            |row| row.get::<_, String>(0),
        )?
        .map(|path| path.map(|path| paths::from_dir(&opened.scope, &path)))
        .collect::<rusqlite::Result<_>>()?;
    if !inside.is_empty() {
        let more = if inside.len() > FOLDER_LISTING {
            ", and more"
        } else {
            ""
        };
        return Ok(Error::usage(format!(
            "{shown} is a folder; outline takes one file. Indexed files in it: {}{more}",
            inside[..inside.len().min(FOLDER_LISTING)].join(", ")
        )));
    }
    let name = full.rsplit('/').next().unwrap_or(full);
    let mut statement = opened.conn.prepare(
        "SELECT path FROM files WHERE blob_id IS NOT NULL
           AND (path = ?1 OR substr(path, -length(?1) - 1) = '/' || ?1)
         ORDER BY path LIMIT 5",
    )?;
    let same_name: Vec<String> = statement
        .query_map([name], |row| row.get::<_, String>(0))?
        .map(|path| path.map(|path| paths::from_dir(&opened.scope, &path)))
        .collect::<rusqlite::Result<_>>()?;
    let listing = if same_name.is_empty() {
        String::new()
    } else {
        format!(". Indexed files named {name}: {}", same_name.join(", "))
    };
    Ok(Error::failure(format!(
        "{shown} is not in the index: it does not exist or is ignored{listing}"
    )))
}

/// Nests nodes sorted by start line (outer first) by line-range containment.
fn nest(flat: Vec<OutlineNode>) -> Vec<OutlineNode> {
    let mut roots: Vec<OutlineNode> = Vec::new();
    let mut open: Vec<OutlineNode> = Vec::new();
    for node in flat {
        while let Some(top) = open.last() {
            if is_inside(&node, top) {
                break;
            }
            close(&mut open, &mut roots);
        }
        open.push(node);
    }
    while !open.is_empty() {
        close(&mut open, &mut roots);
    }
    adopt_members(roots)
}

/// A member on the line of its container, as in `enum E { A, B }`, is inside it too. A
/// constructor shares its type's name but holds no members.
fn is_inside(node: &OutlineNode, outer: &OutlineNode) -> bool {
    let is_constructor = outer.container.as_deref() == Some(outer.name.as_str());
    let in_container = !is_constructor && node.container.as_deref() == Some(outer.name.as_str());
    let starts_inside = node.line > outer.line || in_container;
    starts_inside && node.end_line <= outer.end_line
}

/// Moves members defined outside their type (Rust `impl`, Go receivers) under the type, when
/// the type comes first in the file.
fn adopt_members(roots: Vec<OutlineNode>) -> Vec<OutlineNode> {
    let mut kept: Vec<OutlineNode> = Vec::with_capacity(roots.len());
    let mut owners: HashMap<String, usize> = HashMap::new();
    for node in roots {
        let owner = node
            .container
            .as_deref()
            .and_then(|container| owners.get(container).copied());
        match owner {
            Some(index) => kept[index].children.push(node),
            None => {
                if node.kind.is_type_like() {
                    owners.entry(node.name.clone()).or_insert(kept.len());
                }
                kept.push(node);
            }
        }
    }
    kept
}

fn close(open: &mut Vec<OutlineNode>, roots: &mut Vec<OutlineNode>) {
    let Some(done) = open.pop() else {
        return;
    };
    match open.last_mut() {
        Some(parent) => parent.children.push(done),
        None => roots.push(done),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, line: u32, end_line: u32) -> OutlineNode {
        OutlineNode {
            name: name.to_owned(),
            kind: SymbolKind::Function,
            line,
            end_line,
            signature: String::new(),
            container: None,
            children: Vec::new(),
        }
    }

    fn member(name: &str, line: u32, end_line: u32, container: &str) -> OutlineNode {
        OutlineNode {
            container: Some(container.to_owned()),
            ..node(name, line, end_line)
        }
    }

    fn names(nodes: &[OutlineNode]) -> Vec<&str> {
        nodes.iter().map(|node| node.name.as_str()).collect()
    }

    #[test]
    fn nests_members_by_container() {
        let nested = nest(vec![
            OutlineNode {
                kind: SymbolKind::Enum,
                ..node("Status", 1, 1)
            },
            member("Open", 1, 1, "Status"),
            member("Status", 1, 1, "Status"),
            member("Shut", 1, 1, "Status"),
            node("ONE", 2, 2),
            node("TWO", 2, 2),
            OutlineNode {
                kind: SymbolKind::Struct,
                ..node("Cache", 3, 5)
            },
            node("helper", 6, 7),
            member("get", 9, 11, "Cache"),
            member("load", 12, 14, "Elsewhere"),
        ]);
        assert_eq!(
            names(&nested),
            ["Status", "ONE", "TWO", "Cache", "helper", "load"]
        );
        assert_eq!(names(&nested[0].children), ["Open", "Status", "Shut"]);
        assert_eq!(names(&nested[3].children), ["get"]);
    }

    #[test]
    fn nests_by_containment() {
        let nested = nest(vec![
            node("A", 1, 10),
            node("a1", 2, 4),
            node("a2", 5, 9),
            node("x", 6, 7),
            node("B", 11, 12),
        ]);
        let shape: Vec<(String, Vec<String>)> = nested
            .iter()
            .map(|node| {
                (
                    node.name.clone(),
                    node.children
                        .iter()
                        .map(|child| child.name.clone())
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("A".to_owned(), vec!["a1".to_owned(), "a2".to_owned()]),
                ("B".to_owned(), vec![])
            ]
        );
        assert_eq!(nested[0].children[1].children[0].name, "x");
    }
}
