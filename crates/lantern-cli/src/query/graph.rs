//! `graph`: what calls X, and what does X call? Edges are calls and value uses, resolved by name.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::rc::Rc;

use clap::ValueEnum;
use rusqlite::{OptionalExtension, params_from_iter};
use serde::Serialize;

use super::symbols::{container_matches, split_qualified};
use super::{
    BATCH_SIZE, Freshness, IntMap, IntSet, Opened, PathFilter, batch_bucket, col_blob, col_str,
    dedup_i64, in_sql, padded_ids, validate_text,
};
use crate::error::{Error, Result};
use crate::extract::{RefKind, SymbolKind};
use crate::language::FileFlags;
use crate::limits::{MAX_GRAPH_DEPTH, MAX_GRAPH_NODES};
use crate::store::{refs, shard};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ValueEnum)]
pub enum Direction {
    Callers,
    Callees,
    Both,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GraphQuery {
    pub name: String,
    pub direction: Direction,
    pub depth: usize,
    pub max_nodes: usize,
    /// Empty means any kind.
    pub kind: Vec<SymbolKind>,
    pub path: Vec<String>,
    pub include_generated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Graph {
    pub freshness: Freshness,
    pub indexed_at: Option<i64>,
    pub resolution: &'static str,
    pub roots: Vec<usize>,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<String>,
    /// The root's name and called names that more than one definition has: edges are found by
    /// name, so some of them can mean another definition.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shared_names: Vec<SharedName>,
    /// Counted only for an empty graph.
    #[serde(skip)]
    pub incomplete: shard::Incomplete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SharedName {
    pub name: String,
    pub definitions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Node {
    pub id: usize,
    pub name: String,
    pub container: Option<String>,
    /// A symbol kind, or `file` for references outside any definition.
    pub kind: &'static str,
    pub path: String,
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Edge {
    pub from: usize,
    pub to: usize,
    pub kind: RefKind,
    /// The line of the reference in the file of the `from` node.
    pub line: u32,
}

#[derive(Debug, Clone)]
struct Definition {
    id: i64,
    blob_id: i64,
    name_id: i64,
    name: Rc<str>,
    container: Option<Rc<str>>,
    kind: SymbolKind,
    path: Rc<str>,
    line: u32,
    test: bool,
}

#[derive(Debug, Clone)]
struct SymbolMeta {
    name_id: i64,
    name: Rc<str>,
    container: Option<Rc<str>>,
    kind: SymbolKind,
    line: u32,
}

#[derive(Debug, Clone)]
struct NameDefs {
    name: Rc<str>,
    defs: Rc<[Definition]>,
    non_test_count: usize,
}

#[derive(Debug, Clone, Copy)]
struct CallerSite {
    enclosing: Option<i64>,
    kind: RefKind,
    line: u32,
}

#[derive(Debug)]
struct CallerFile {
    path: Rc<str>,
    blob_id: i64,
    test: bool,
    sites: Option<Rc<[CallerSite]>>,
}

struct Builder<'graph> {
    opened: &'graph Opened,
    filter: &'graph PathFilter,
    include_generated: bool,
    max_nodes: usize,
    symbol_ids: IntMap<i64, usize>,
    file_ids: HashMap<Rc<str>, usize>,
    nodes: Vec<Node>,
    definitions: Vec<Option<Definition>>,
    edges: Vec<Edge>,
    edge_keys: IntSet<u64>,
    truncated: bool,
    unresolved: BTreeSet<Rc<str>>,
    shared: BTreeMap<Rc<str>, usize>,
    defs_by_name_id: IntMap<i64, NameDefs>,
    callers_by_name_id: IntMap<i64, Vec<CallerFile>>,
    blob_edges: IntMap<i64, Rc<[refs::BlobEdge]>>,
    symbol_meta: IntMap<i64, Option<SymbolMeta>>,
}

pub(crate) fn run(opened: &Opened, query: &GraphQuery) -> Result<Graph> {
    validate_text("the name", &query.name)?;
    if query.depth == 0 || query.depth > MAX_GRAPH_DEPTH {
        return Err(Error::usage(format!(
            "--depth must be between 1 and {MAX_GRAPH_DEPTH}"
        )));
    }
    if query.max_nodes == 0 || query.max_nodes > MAX_GRAPH_NODES {
        return Err(Error::usage(format!(
            "--max-nodes must be between 1 and {MAX_GRAPH_NODES}"
        )));
    }
    let filter = PathFilter::new(&query.path, &opened.root, &opened.scope)?;
    let mut builder = Builder {
        opened,
        filter: &filter,
        include_generated: query.include_generated,
        max_nodes: query.max_nodes,
        symbol_ids: IntMap::default(),
        file_ids: HashMap::new(),
        nodes: Vec::new(),
        definitions: Vec::new(),
        edges: Vec::new(),
        edge_keys: IntSet::default(),
        truncated: false,
        unresolved: BTreeSet::new(),
        shared: BTreeMap::new(),
        defs_by_name_id: IntMap::default(),
        callers_by_name_id: IntMap::default(),
        blob_edges: IntMap::default(),
        symbol_meta: IntMap::default(),
    };
    let (container, name) = split_qualified(&query.name);
    let mut roots = Vec::new();
    let name_id: Option<i64> = opened
        .conn
        .prepare_cached("SELECT id FROM names WHERE name COLLATE NOCASE = ?1 AND name = ?1")?
        .query_row([name], |row| row.get(0))
        .optional()?;
    if let Some(name_id) = name_id {
        builder.prefetch_defs_by_name_id(&[name_id], Some((name_id, name)))?;
        if let Some(named) = builder.defs_by_name_id.get(&name_id).cloned() {
            builder.note_shared(&named.name, named.defs.len());
            for definition in named.defs.iter() {
                if !query.kind.is_empty() && !query.kind.contains(&definition.kind) {
                    continue;
                }
                if !container_matches(container, definition.container.as_deref()) {
                    continue;
                }
                if let Some(id) = builder.symbol_node(definition) {
                    roots.push(id);
                }
            }
        }
    }

    let mut queue: VecDeque<(usize, usize)> = roots.iter().map(|&id| (id, 1)).collect();
    let mut expanded = vec![false; builder.nodes.len()];
    let mut next = Vec::new();
    let mut chunk = Vec::new();
    while !queue.is_empty() && !builder.truncated {
        chunk.clear();
        let Some(&(_, current_depth)) = queue.front() else {
            break;
        };
        let chunk_limit = builder.remaining_nodes().clamp(1, BATCH_SIZE);
        while chunk.len() < chunk_limit {
            let Some(&(id, depth)) = queue.front() else {
                break;
            };
            if depth != current_depth {
                break;
            }
            queue.pop_front();
            if id >= expanded.len() {
                expanded.resize(id + 1, false);
            }
            if expanded[id] || builder.definitions[id].is_none() {
                continue;
            }
            expanded[id] = true;
            chunk.push(id);
        }
        if chunk.is_empty() {
            continue;
        }
        builder.prefetch_frontier(&chunk, query.direction)?;
        let collect = current_depth < query.depth;
        for &id in &chunk {
            if builder.truncated {
                break;
            }
            let Some(definition) = builder.definitions[id].clone() else {
                continue;
            };
            next.clear();
            if query.direction != Direction::Callees {
                builder.callers(id, &definition, collect.then_some(&mut next))?;
            }
            if query.direction != Direction::Callers {
                builder.callees(id, &definition, collect.then_some(&mut next))?;
            }
            if collect {
                queue.extend(next.drain(..).map(|next_id| (next_id, current_depth + 1)));
            }
        }
    }

    let incomplete = if builder.nodes.is_empty() {
        opened.incomplete(&filter)?
    } else {
        shard::Incomplete::default()
    };
    Ok(Graph {
        freshness: opened.freshness,
        indexed_at: opened.indexed_at,
        resolution: "name",
        roots,
        nodes: builder.nodes,
        edges: builder.edges,
        truncated: builder.truncated,
        unresolved: builder
            .unresolved
            .into_iter()
            .map(|name| name.to_string())
            .collect(),
        shared_names: builder
            .shared
            .into_iter()
            .map(|(name, definitions)| SharedName {
                name: name.to_string(),
                definitions,
            })
            .collect(),
        incomplete,
    })
}

impl Builder<'_> {
    fn remaining_nodes(&self) -> usize {
        self.max_nodes.saturating_sub(self.nodes.len())
    }

    fn symbol_node(&mut self, definition: &Definition) -> Option<usize> {
        if let Some(&id) = self.symbol_ids.get(&definition.id) {
            return Some(id);
        }
        if self.nodes.len() >= self.max_nodes {
            self.truncated = true;
            return None;
        }
        let id = self.nodes.len();
        self.nodes.push(Node {
            id,
            name: definition.name.to_string(),
            container: definition.container.as_deref().map(str::to_owned),
            kind: definition.kind.as_str(),
            path: definition.path.to_string(),
            line: definition.line,
        });
        self.definitions.push(Some(definition.clone()));
        self.symbol_ids.insert(definition.id, id);
        Some(id)
    }

    fn file_node(&mut self, path: &Rc<str>) -> Option<usize> {
        if let Some(&id) = self.file_ids.get(path.as_ref()) {
            return Some(id);
        }
        if self.nodes.len() >= self.max_nodes {
            self.truncated = true;
            return None;
        }
        let id = self.nodes.len();
        let owned = path.to_string();
        self.nodes.push(Node {
            id,
            name: owned.clone(),
            container: None,
            kind: "file",
            path: owned,
            line: 1,
        });
        self.definitions.push(None);
        self.file_ids.insert(Rc::clone(path), id);
        Some(id)
    }

    fn note_shared(&mut self, name: &Rc<str>, definitions: usize) {
        if definitions > 1 {
            self.shared.insert(Rc::clone(name), definitions);
        }
    }

    fn prefetch_frontier(&mut self, node_ids: &[usize], direction: Direction) -> Result<()> {
        if direction != Direction::Callees {
            let mut missing_names = Vec::new();
            for &id in node_ids {
                if let Some(def) = &self.definitions[id]
                    && !self.callers_by_name_id.contains_key(&def.name_id)
                {
                    missing_names.push(def.name_id);
                }
            }
            dedup_i64(&mut missing_names);
            self.prefetch_caller_files(&missing_names)?;
            self.prefetch_frontier_caller_sites(node_ids)?;
        }
        if direction != Direction::Callers {
            let mut missing_blobs = Vec::new();
            for &id in node_ids {
                if let Some(def) = &self.definitions[id]
                    && !self.blob_edges.contains_key(&def.blob_id)
                {
                    missing_blobs.push(def.blob_id);
                }
            }
            dedup_i64(&mut missing_blobs);
            self.prefetch_blob_edges(&missing_blobs)?;

            let mut missing_callees = Vec::new();
            for &id in node_ids {
                let Some(def) = &self.definitions[id] else {
                    continue;
                };
                if let Some(all_edges) = self.blob_edges.get(&def.blob_id) {
                    let start = all_edges.partition_point(|edge| edge.enclosing < def.id);
                    for edge in &all_edges[start..] {
                        if edge.enclosing != def.id {
                            break;
                        }
                        if !self.defs_by_name_id.contains_key(&edge.name_id) {
                            missing_callees.push(edge.name_id);
                        }
                    }
                }
            }
            dedup_i64(&mut missing_callees);
            self.prefetch_defs_by_name_id(&missing_callees, None)?;
        }
        Ok(())
    }

    /// Loads definitions for each uncached id in `name_ids`, sorted by `(path, line)`.
    fn prefetch_defs_by_name_id(
        &mut self,
        name_ids: &[i64],
        known_name: Option<(i64, &str)>,
    ) -> Result<()> {
        let missing: Vec<i64> = name_ids
            .iter()
            .copied()
            .filter(|id| !self.defs_by_name_id.contains_key(id))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let mut names: IntMap<i64, Rc<str>> = IntMap::default();
        names.reserve(missing.len());
        let mut need_names = Vec::new();
        for &id in &missing {
            if let Some((known_id, known)) = known_name
                && id == known_id
            {
                names.insert(id, Rc::from(known));
            } else {
                need_names.push(id);
            }
        }
        for chunk in need_names.chunks(BATCH_SIZE) {
            let bucket = batch_bucket(chunk.len());
            let sql = in_sql("SELECT id, name FROM names WHERE id IN (", bucket, ")");
            let mut statement = self.opened.conn.prepare_cached(&sql)?;
            let mut rows = statement.query(params_from_iter(padded_ids(chunk, bucket)))?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let text = col_str(row, 1)?;
                names.insert(id, Rc::from(text));
            }
        }

        let mut grouped: IntMap<i64, Vec<Definition>> = IntMap::default();
        for chunk in missing.chunks(BATCH_SIZE) {
            let bucket = batch_bucket(chunk.len());
            // Every path of a shared blob, so the first one in scope names the definition.
            let sql = in_sql(
                "SELECT s.name_id, s.id, s.blob_id, s.kind, s.container, s.line, f.path, f.flags \
                 FROM symbols s \
                 JOIN files f ON f.blob_id = s.blob_id AND (? OR f.flags & 1 = 0) \
                 WHERE s.name_id IN (",
                bucket,
                ") ORDER BY s.name_id, s.id, f.path",
            );
            let mut statement = self.opened.conn.prepare_cached(&sql)?;
            let params =
                std::iter::once(i64::from(self.include_generated)).chain(padded_ids(chunk, bucket));
            let mut rows = statement.query(params_from_iter(params))?;
            while let Some(row) = rows.next()? {
                let name_id: i64 = row.get(0)?;
                let id: i64 = row.get(1)?;
                let list = grouped.entry(name_id).or_default();
                if list.last().is_some_and(|last| last.id == id) {
                    continue;
                }
                let path = col_str(row, 6)?;
                if !self.opened.accept(path, self.filter) {
                    continue;
                }
                let Some(name) = names.get(&name_id) else {
                    continue;
                };
                let container: Option<String> = row.get(4)?;
                list.push(Definition {
                    id,
                    blob_id: row.get(2)?,
                    name_id,
                    name: Rc::clone(name),
                    kind: row.get(3)?,
                    container: container.map(Rc::from),
                    line: row.get(5)?,
                    path: Rc::from(path),
                    test: FileFlags(row.get(7)?).is_test(),
                });
            }
        }

        for id in missing {
            let Some(name) = names.remove(&id) else {
                continue;
            };
            let mut defs = grouped.remove(&id).unwrap_or_default();
            defs.sort_by(|a, b| (a.path.as_ref(), a.line).cmp(&(b.path.as_ref(), b.line)));
            let non_test_count = defs.iter().filter(|d| !d.test).count();
            self.defs_by_name_id.insert(
                id,
                NameDefs {
                    name,
                    defs: Rc::from(defs),
                    non_test_count,
                },
            );
        }
        Ok(())
    }

    fn prefetch_caller_files(&mut self, name_ids: &[i64]) -> Result<()> {
        let missing: Vec<i64> = name_ids
            .iter()
            .copied()
            .filter(|id| !self.callers_by_name_id.contains_key(id))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        for &id in &missing {
            self.callers_by_name_id.insert(id, Vec::new());
        }
        for chunk in missing.chunks(BATCH_SIZE) {
            let bucket = batch_bucket(chunk.len());
            let sql = in_sql(
                "SELECT rn.name_id, f.path, f.flags, rn.blob_id \
                 FROM ref_names rn \
                 JOIN files f ON f.blob_id = rn.blob_id AND (? OR f.flags & 1 = 0) \
                 WHERE rn.name_id IN (",
                bucket,
                ")",
            );
            let mut statement = self.opened.conn.prepare_cached(&sql)?;
            let params =
                std::iter::once(i64::from(self.include_generated)).chain(padded_ids(chunk, bucket));
            let mut rows = statement.query(params_from_iter(params))?;
            while let Some(row) = rows.next()? {
                let path = col_str(row, 1)?;
                if !self.opened.accept(path, self.filter) {
                    continue;
                }
                let name_id: i64 = row.get(0)?;
                if let Some(files) = self.callers_by_name_id.get_mut(&name_id) {
                    files.push(CallerFile {
                        path: Rc::from(path),
                        blob_id: row.get(3)?,
                        test: FileFlags(row.get(2)?).is_test(),
                        sites: None,
                    });
                }
            }
        }
        for id in missing {
            if let Some(files) = self.callers_by_name_id.get_mut(&id) {
                files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
            }
        }
        Ok(())
    }

    /// Batch-loads `refs.groups` and missing enclosing `symbol_meta` across the whole BFS chunk so
    /// depth-2/3 nodes with 1–2 callers each do not issue one query per node.
    fn prefetch_frontier_caller_sites(&mut self, node_ids: &[usize]) -> Result<()> {
        let remaining = self.remaining_nodes();
        if node_ids.len() <= 1 || remaining == 0 {
            return Ok(());
        }
        let budget = (remaining * 2).min(BATCH_SIZE * 4);
        let per_node = if node_ids.len() >= 16 { 4 } else { 16 };
        let mut requests: IntMap<i64, Vec<(i64, usize)>> = IntMap::default();
        let mut blobs = Vec::new();
        let mut total = 0usize;
        for &id in node_ids {
            if total >= budget {
                break;
            }
            let Some(def) = &self.definitions[id] else {
                continue;
            };
            let name_id = def.name_id;
            let Some(files) = self.callers_by_name_id.get(&name_id) else {
                continue;
            };
            if files.is_empty() {
                continue;
            }
            let same = files
                .binary_search_by(|file| file.path.as_ref().cmp(def.path.as_ref()))
                .ok();
            let order = same
                .into_iter()
                .chain((0..files.len()).filter(|&i| Some(i) != same));
            let mut picked = 0usize;
            for file_idx in order {
                if picked >= per_node || total >= budget {
                    break;
                }
                if files[file_idx].sites.is_none() {
                    let blob_id = files[file_idx].blob_id;
                    let entry = requests.entry(blob_id).or_default();
                    if entry.is_empty() {
                        blobs.push(blob_id);
                    }
                    if !entry.contains(&(name_id, file_idx)) {
                        entry.push((name_id, file_idx));
                        picked += 1;
                        total += 1;
                    }
                }
            }
        }
        if blobs.is_empty() {
            return Ok(());
        }
        blobs.sort_unstable();
        let mut missing_syms = Vec::new();
        let sym_budget = remaining.saturating_add(1).min(BATCH_SIZE * 4);
        type DecodedSites = Vec<(i64, usize, Rc<[CallerSite]>)>;
        let empty: Rc<[CallerSite]> = Rc::from([]);
        let mut filled: IntMap<i64, DecodedSites> = IntMap::default();
        for chunk in blobs.chunks(BATCH_SIZE) {
            let bucket = batch_bucket(chunk.len());
            let sql = in_sql(
                "SELECT blob_id, groups FROM refs WHERE blob_id IN (",
                bucket,
                ")",
            );
            let mut statement = self.opened.conn.prepare_cached(&sql)?;
            let mut rows = statement.query(params_from_iter(padded_ids(chunk, bucket)))?;
            while let Some(row) = rows.next()? {
                let blob_id: i64 = row.get(0)?;
                let stored = col_blob(row, 1)?;
                let Some(targets) = requests.get(&blob_id) else {
                    continue;
                };
                let decoded_for_blob = filled.entry(blob_id).or_default();
                for &(name_id, file_idx) in targets {
                    let sites = if let Some((_, _, existing)) =
                        decoded_for_blob.iter().find(|&&(nid, _, _)| nid == name_id)
                    {
                        Rc::clone(existing)
                    } else {
                        let calls = refs::decode_name_edges(stored, name_id)?;
                        let deduped: Rc<[CallerSite]> = Rc::from(dedup_caller_sites(&calls));
                        if missing_syms.len() < sym_budget {
                            for site in deduped.iter() {
                                if let Some(sym_id) = site.enclosing
                                    && !self.symbol_ids.contains_key(&sym_id)
                                    && !self.symbol_meta.contains_key(&sym_id)
                                {
                                    missing_syms.push(sym_id);
                                    if missing_syms.len() >= sym_budget {
                                        break;
                                    }
                                }
                            }
                        }
                        deduped
                    };
                    decoded_for_blob.push((name_id, file_idx, sites));
                }
            }
        }
        for (blob_id, targets) in requests {
            let mut entries = filled.remove(&blob_id).unwrap_or_default();
            for (name_id, file_idx) in targets {
                let sites = entries
                    .iter()
                    .find(|&&(nid, idx, _)| nid == name_id && idx == file_idx)
                    .map(|(_, _, s)| Rc::clone(s))
                    .unwrap_or_else(|| Rc::clone(&empty));
                if let Some(files) = self.callers_by_name_id.get_mut(&name_id) {
                    files[file_idx].sites = Some(sites);
                }
            }
            entries.clear();
        }
        if !missing_syms.is_empty() {
            dedup_i64(&mut missing_syms);
            self.prefetch_symbol_meta(&missing_syms)?;
        }
        Ok(())
    }

    fn prefetch_caller_sites(&mut self, name_id: i64, file_indices: &[usize]) -> Result<()> {
        let Some(files) = self.callers_by_name_id.get(&name_id) else {
            return Ok(());
        };
        if file_indices.iter().all(|&idx| files[idx].sites.is_some()) {
            return Ok(());
        }
        let mut blobs_to_indices: IntMap<i64, Vec<usize>> = IntMap::default();
        let mut missing_blobs = Vec::new();
        for &file_idx in file_indices {
            if files[file_idx].sites.is_none() {
                let blob_id = files[file_idx].blob_id;
                let entry = blobs_to_indices.entry(blob_id).or_default();
                if entry.is_empty() {
                    missing_blobs.push(blob_id);
                }
                entry.push(file_idx);
            }
        }
        if missing_blobs.is_empty() {
            return Ok(());
        }
        let mut decoded: IntMap<i64, Rc<[CallerSite]>> = IntMap::default();
        for chunk in missing_blobs.chunks(BATCH_SIZE) {
            let bucket = batch_bucket(chunk.len());
            let sql = in_sql(
                "SELECT blob_id, groups FROM refs WHERE blob_id IN (",
                bucket,
                ")",
            );
            let mut statement = self.opened.conn.prepare_cached(&sql)?;
            let mut rows = statement.query(params_from_iter(padded_ids(chunk, bucket)))?;
            while let Some(row) = rows.next()? {
                let blob_id: i64 = row.get(0)?;
                let stored = col_blob(row, 1)?;
                let calls = refs::decode_name_edges(stored, name_id)?;
                decoded.insert(blob_id, Rc::from(dedup_caller_sites(&calls)));
            }
        }
        let empty: Rc<[CallerSite]> = Rc::from([]);
        if let Some(files) = self.callers_by_name_id.get_mut(&name_id) {
            for (blob_id, indices) in blobs_to_indices {
                let sites = decoded
                    .remove(&blob_id)
                    .unwrap_or_else(|| Rc::clone(&empty));
                for file_idx in indices {
                    files[file_idx].sites = Some(Rc::clone(&sites));
                }
            }
        }
        Ok(())
    }

    fn prefetch_symbol_meta(&mut self, symbol_ids: &[i64]) -> Result<()> {
        let missing: Vec<i64> = symbol_ids
            .iter()
            .copied()
            .filter(|id| !self.symbol_meta.contains_key(id))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        for &id in &missing {
            self.symbol_meta.insert(id, None);
        }
        for chunk in missing.chunks(BATCH_SIZE) {
            let bucket = batch_bucket(chunk.len());
            let sql = in_sql(
                "SELECT s.id, s.name_id, n.name, s.container, s.kind, s.line \
                 FROM symbols s JOIN names n ON n.id = s.name_id \
                 WHERE s.id IN (",
                bucket,
                ")",
            );
            let mut statement = self.opened.conn.prepare_cached(&sql)?;
            let mut rows = statement.query(params_from_iter(padded_ids(chunk, bucket)))?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let name = col_str(row, 2)?;
                let container: Option<String> = row.get(3)?;
                self.symbol_meta.insert(
                    id,
                    Some(SymbolMeta {
                        name_id: row.get(1)?,
                        name: Rc::from(name),
                        container: container.map(Rc::from),
                        kind: row.get(4)?,
                        line: row.get(5)?,
                    }),
                );
            }
        }
        Ok(())
    }

    fn prefetch_blob_edges(&mut self, blob_ids: &[i64]) -> Result<()> {
        let missing: Vec<i64> = blob_ids
            .iter()
            .copied()
            .filter(|id| !self.blob_edges.contains_key(id))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let empty: Rc<[refs::BlobEdge]> = Rc::from([]);
        for &id in &missing {
            self.blob_edges.insert(id, Rc::clone(&empty));
        }
        for chunk in missing.chunks(BATCH_SIZE) {
            let bucket = batch_bucket(chunk.len());
            let sql = in_sql(
                "SELECT blob_id, groups FROM refs WHERE blob_id IN (",
                bucket,
                ")",
            );
            let mut statement = self.opened.conn.prepare_cached(&sql)?;
            let mut rows = statement.query(params_from_iter(padded_ids(chunk, bucket)))?;
            while let Some(row) = rows.next()? {
                let blob_id: i64 = row.get(0)?;
                let stored = col_blob(row, 1)?;
                let edges = refs::decode_blob_edges(stored)?;
                self.blob_edges.insert(blob_id, Rc::from(edges));
            }
        }
        Ok(())
    }

    /// Calls and value uses of the definition's name, grouped by the definition that contains
    /// each one; same-file callers come first so the node cap cuts others.
    fn callers(
        &mut self,
        target: usize,
        definition: &Definition,
        mut next: Option<&mut Vec<usize>>,
    ) -> Result<()> {
        let name_id = definition.name_id;
        self.prefetch_caller_files(&[name_id])?;
        let (file_count, same_file) = {
            let Some(files) = self.callers_by_name_id.get(&name_id) else {
                return Ok(());
            };
            let same = files
                .binary_search_by(|file| file.path.as_ref().cmp(definition.path.as_ref()))
                .ok();
            (files.len(), same)
        };
        if file_count == 0 {
            return Ok(());
        }
        let mut order = same_file
            .into_iter()
            .chain((0..file_count).filter(|&i| Some(i) != same_file));
        let mut batch = Vec::with_capacity(BATCH_SIZE);
        let mut missing_syms = Vec::new();
        loop {
            batch.clear();
            let batch_limit = self.remaining_nodes().clamp(1, BATCH_SIZE);
            for file_idx in order.by_ref().take(batch_limit) {
                batch.push(file_idx);
            }
            if batch.is_empty() {
                break;
            }
            self.prefetch_caller_sites(name_id, &batch)?;

            missing_syms.clear();
            let sym_budget = self.remaining_nodes().saturating_add(1);
            if let Some(files) = self.callers_by_name_id.get(&name_id) {
                'collect: for &file_idx in &batch {
                    if let Some(sites) = &files[file_idx].sites {
                        for site in sites.iter() {
                            if let Some(sym_id) = site.enclosing
                                && !self.symbol_ids.contains_key(&sym_id)
                                && !self.symbol_meta.contains_key(&sym_id)
                            {
                                missing_syms.push(sym_id);
                                if missing_syms.len() >= sym_budget {
                                    break 'collect;
                                }
                            }
                        }
                    }
                }
            }
            if !missing_syms.is_empty() {
                dedup_i64(&mut missing_syms);
                self.prefetch_symbol_meta(&missing_syms)?;
            }

            for &file_idx in &batch {
                let (path, blob_id, test, sites) = {
                    let file = &self.callers_by_name_id[&name_id][file_idx];
                    let Some(sites) = &file.sites else {
                        continue;
                    };
                    (
                        Rc::clone(&file.path),
                        file.blob_id,
                        file.test,
                        Rc::clone(sites),
                    )
                };
                for site in sites.iter() {
                    let from = match site.enclosing {
                        Some(symbol_id) => {
                            if let Some(&id) = self.symbol_ids.get(&symbol_id) {
                                id
                            } else {
                                if !self.symbol_meta.contains_key(&symbol_id) {
                                    self.prefetch_symbol_meta(&[symbol_id])?;
                                }
                                if let Some(Some(meta)) = self.symbol_meta.get(&symbol_id).cloned()
                                {
                                    let enclosing = Definition {
                                        id: symbol_id,
                                        blob_id,
                                        name_id: meta.name_id,
                                        name: meta.name,
                                        container: meta.container,
                                        kind: meta.kind,
                                        path: Rc::clone(&path),
                                        line: meta.line,
                                        test,
                                    };
                                    let Some(id) = self.symbol_node(&enclosing) else {
                                        return Ok(());
                                    };
                                    id
                                } else {
                                    let Some(id) = self.file_node(&path) else {
                                        return Ok(());
                                    };
                                    id
                                }
                            }
                        }
                        None => {
                            let Some(id) = self.file_node(&path) else {
                                return Ok(());
                            };
                            id
                        }
                    };
                    self.edge(from, target, site.kind, site.line);
                    if let Some(next) = next.as_deref_mut() {
                        next.push(from);
                    }
                }
            }
        }
        Ok(())
    }

    /// Calls and value uses whose innermost definition is this one, resolved by name, with
    /// targets in the same file first; code outside tests never resolves to a definition in a
    /// test file.
    fn callees(
        &mut self,
        source: usize,
        definition: &Definition,
        mut next: Option<&mut Vec<usize>>,
    ) -> Result<()> {
        if !self.blob_edges.contains_key(&definition.blob_id) {
            self.prefetch_blob_edges(&[definition.blob_id])?;
        }
        let all_edges = Rc::clone(&self.blob_edges[&definition.blob_id]);
        let start = all_edges.partition_point(|edge| edge.enclosing < definition.id);
        let end =
            all_edges[start..].partition_point(|edge| edge.enclosing == definition.id) + start;
        let calls = &all_edges[start..end];
        if calls.is_empty() {
            return Ok(());
        }
        let mut missing_names = Vec::new();
        for call in calls {
            if !self.defs_by_name_id.contains_key(&call.name_id) {
                missing_names.push(call.name_id);
            }
        }
        dedup_i64(&mut missing_names);
        self.prefetch_defs_by_name_id(&missing_names, None)?;

        let mut seen_small = Vec::new();
        let mut seen_large = HashSet::new();
        for call in calls {
            let key = (call.name_id, call.kind);
            if calls.len() <= 16 {
                if seen_small.contains(&key) {
                    continue;
                }
                seen_small.push(key);
            } else if !seen_large.insert(key) {
                continue;
            }
            let Some(targets) = self.defs_by_name_id.get(&call.name_id).cloned() else {
                continue;
            };
            let target_count = if definition.test {
                targets.defs.len()
            } else {
                targets.non_test_count
            };
            if target_count == 0 {
                self.unresolved.insert(targets.name);
                continue;
            }
            self.note_shared(&targets.name, target_count);
            let defs = &targets.defs;
            let same_start = defs.partition_point(|target| target.path < definition.path);
            let same_end = defs[same_start..]
                .partition_point(|target| target.path == definition.path)
                + same_start;
            let ordered = defs[same_start..same_end]
                .iter()
                .chain(&defs[..same_start])
                .chain(&defs[same_end..]);
            for target in ordered {
                if !definition.test && target.test {
                    continue;
                }
                let Some(to) = self.symbol_node(target) else {
                    return Ok(());
                };
                self.edge(source, to, call.kind, call.line);
                if let Some(next) = next.as_deref_mut() {
                    next.push(to);
                }
            }
        }
        Ok(())
    }

    /// Keeps one edge per pair and kind, at its first site.
    fn edge(&mut self, from: usize, to: usize, kind: RefKind, line: u32) {
        let key = ((from as u64) << 33) | ((to as u64) << 3) | (kind as u64);
        if self.edge_keys.insert(key) {
            self.edges.push(Edge {
                from,
                to,
                kind,
                line,
            });
        }
    }
}

/// Only the first reference per `(enclosing, kind)` within a file can add a node or edge.
fn dedup_caller_sites(calls: &[refs::Ref]) -> Vec<CallerSite> {
    let mut sites = Vec::with_capacity(calls.len().min(16));
    if calls.len() <= 16 {
        for call in calls {
            if sites
                .iter()
                .any(|s: &CallerSite| s.enclosing == call.enclosing && s.kind == call.kind)
            {
                continue;
            }
            sites.push(CallerSite {
                enclosing: call.enclosing,
                kind: call.kind,
                line: call.line,
            });
        }
    } else {
        let mut seen = HashSet::with_capacity(calls.len());
        for call in calls {
            if seen.insert((call.enclosing, call.kind)) {
                sites.push(CallerSite {
                    enclosing: call.enclosing,
                    kind: call.kind,
                    line: call.line,
                });
            }
        }
    }
    sites
}
