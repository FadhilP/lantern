//! The entry point of every command: one data directory and its settings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::changes::{self, ChangedFile, ChangesQuery, Move};
use crate::error::{Error, ErrorKind, Result};
use crate::home::{Home, default_home};
use crate::limits::MAX_MAX_FILE_SIZE;
use crate::paths;
use crate::query::code::{CodeFound, CodeQuery};
use crate::query::graph::{Graph, GraphQuery};
use crate::query::outline::Outline;
use crate::query::refs::{RefHit, RefsQuery};
use crate::query::symbols::{SymbolQuery, SymbolsFound};
use crate::query::{self, Freshness, Opened, Page, PageRequest};
use crate::refresh::{self, Mode, RefreshCounts, Settings, Target};
use crate::source::SourceKind;
use crate::store::shard::{self, Counts};
use crate::store::{is_newer, remove_database, schema_version};
use crate::trace;
use crate::workspace::{self, Resolved};

/// Settings that every command shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// The data directory; `None` uses [`default_home`].
    pub home: Option<PathBuf>,
    /// The warm refresh timeout; `None` waits without a limit.
    pub timeout: Option<Duration>,
    pub max_file_size: u64,
}

/// What `index` reports.
#[derive(Debug, Clone, Serialize)]
pub struct IndexReport {
    pub root: String,
    pub source: SourceKind,
    #[serde(flatten)]
    pub counts: Counts,
    pub indexed_at: Option<i64>,
    #[serde(flatten)]
    pub refresh: RefreshCounts,
    pub elapsed_ms: u128,
}

/// What `status` reports. It never refreshes.
#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub root: String,
    pub source: SourceKind,
    pub indexed: bool,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub indexed_at: Option<i64>,
    pub generation: Option<i64>,
    #[serde(flatten)]
    pub counts: Counts,
}

/// What `prune` removed.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PruneReport {
    pub removed_roots: Vec<String>,
    pub removed_files: usize,
}

#[derive(Debug, Clone)]
pub struct Lantern {
    home: Home,
    settings: Settings,
}

impl Lantern {
    /// Validates `options` and opens (or creates) the data directory.
    pub fn open(options: &Options) -> Result<Self> {
        if options.max_file_size == 0 || options.max_file_size > MAX_MAX_FILE_SIZE {
            return Err(Error::usage(format!(
                "--max-file-size must be between 1 and {MAX_MAX_FILE_SIZE} bytes"
            )));
        }
        let dir =
            options.home.clone().or_else(default_home).ok_or_else(|| {
                Error::usage("no data directory; pass --home or set LANTERN_HOME")
            })?;
        Ok(Self {
            home: Home::open(&dir)?,
            settings: Settings {
                max_file_size: options.max_file_size,
                timeout: options.timeout,
            },
        })
    }

    /// Refreshes the root at `path` and reports its totals. `force` allows the first index of
    /// the home folder or a drive root.
    pub fn index(&self, path: &Path, mode: Mode, force: bool) -> Result<IndexReport> {
        let started = Instant::now();
        let target = workspace::resolve(path, &self.home)?.target;
        self.refuse_first_index(&target, false, force)?;
        let refreshed = refresh::refresh(&self.home, &target, &self.settings, mode)?;
        // Only `index` reports this; a query must not fail because another query was reading.
        if refreshed.checkpoint_pending {
            return Err(Error::temporary(
                "the index was updated, but a query held it open, so removed content can still be in the write-ahead log; run `lantern index` again",
            ));
        }
        let conn = match refreshed.conn {
            Some(conn) => conn,
            None => shard::open_existing(&self.home.shard_path(&target.root_key))?
                .ok_or_else(|| Error::failure("the index was not written"))?,
        };
        Ok(IndexReport {
            root: target.root.to_string_lossy().into_owned(),
            source: target.source,
            counts: shard::counts(&conn)?,
            indexed_at: shard::meta(&conn)?.and_then(|meta| meta.indexed_at),
            refresh: refreshed.counts,
            elapsed_ms: started.elapsed().as_millis(),
        })
    }

    /// Reports the committed state of the root at `path` without refreshing.
    pub fn status(&self, path: &Path) -> Result<Status> {
        let target = workspace::resolve(path, &self.home)?.target;
        let mut status = Status {
            root: target.root.to_string_lossy().into_owned(),
            source: target.source,
            indexed: false,
            head: None,
            branch: None,
            indexed_at: None,
            generation: None,
            counts: Counts::default(),
        };
        let Some(conn) = shard::open_existing(&self.home.shard_path(&target.root_key))? else {
            return Ok(status);
        };
        let Some(meta) = shard::meta(&conn)? else {
            return Ok(status);
        };
        status.indexed = true;
        status.head = meta.head;
        status.branch = meta.branch;
        status.indexed_at = meta.indexed_at;
        status.generation = Some(meta.generation);
        status.counts = shard::counts(&conn)?;
        Ok(status)
    }

    /// Removes shards of roots that no longer exist, and stray files in the shard directory.
    pub fn prune(&self) -> Result<PruneReport> {
        let roots_dir = self.home.roots_dir();
        let entries =
            std::fs::read_dir(&roots_dir).map_err(|error| Error::io(&roots_dir, &error))?;
        let mut files_of: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for entry in entries {
            let entry = entry.map_err(|error| Error::io(&roots_dir, &error))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            files_of
                .entry(Home::shard_hash(&name).to_owned())
                .or_default()
                .push(entry.path());
        }

        let mut report = PruneReport::default();
        for (hash, files) in files_of {
            // A refresh holds this lock, so its root exists and its files are in use.
            let _lock = match self.home.lock_hash(&hash, Some(Duration::ZERO)) {
                Ok(lock) => lock,
                Err(error) if error.kind() == ErrorKind::Temporary => continue,
                Err(error) => return Err(error),
            };
            let shard_path = roots_dir.join(format!("{hash}.sqlite"));
            let newer = match is_newer(&shard_path) {
                Err(error) if error.kind() == ErrorKind::Damaged => false,
                newer => newer?,
            };
            if newer {
                continue;
            }
            let root = match shard::stored_meta(&shard_path) {
                // An unreadable shard is a cache that cannot be used; its root needs a new index.
                Err(error) if error.kind() == ErrorKind::Damaged => {
                    report.removed_files += 1;
                    None
                }
                meta => meta?.map(|meta| meta.root),
            };
            let live = root.as_ref().is_some_and(|root| Path::new(root).is_dir());
            if !live {
                remove_database(&shard_path)?;
                report.removed_roots.extend(root);
            }
            for file in files {
                if is_shard_file(&file, &shard_path) {
                    continue;
                }
                if std::fs::remove_file(&file).is_ok() {
                    report.removed_files += 1;
                }
            }
        }
        Ok(report)
    }

    /// Only a Git repository is indexed for the first time by a query. A plain folder needs
    /// `lantern index`, and a broad root also needs `--force`, so an agent that started in the
    /// wrong folder does not index a whole disk.
    fn refuse_first_index(&self, target: &Target, by_query: bool, force: bool) -> Result<()> {
        let broad = workspace::is_broad_root(&target.root);
        let plain_folder = target.source == SourceKind::Folder;
        if (!broad || force) && !(by_query && plain_folder) {
            return Ok(());
        }
        if was_indexed(&self.home.shard_path(&target.root_key))? {
            return Ok(());
        }
        let root = target.root.display();
        if broad && !force {
            return Err(Error::usage(format!(
                "{root} is the home folder, holds it, or is a drive root, so Lantern does not index it: that can take long and use much disk. Run the command inside a project folder. Index this folder only if the user asked for it: lantern index \"{root}\" --force"
            )));
        }
        if by_query && plain_folder {
            return Err(Error::usage(format!(
                "{root} is not in a Git repository and has no index; Lantern indexes a plain folder only on request. If the user asked to search this folder, run: lantern index \"{root}\". Otherwise ask the user first, or run the command inside a Git repository"
            )));
        }
        Ok(())
    }

    /// Resolves the root at `cwd`, refreshes it unless `freshness` is stale, and opens it.
    fn open_root(&self, cwd: &Path, freshness: Freshness) -> Result<(Opened, Resolved)> {
        let resolved = trace::time("resolve", || workspace::resolve(cwd, &self.home))?;
        self.open_resolved(resolved, freshness)
    }

    fn open_resolved(
        &self,
        resolved: Resolved,
        freshness: Freshness,
    ) -> Result<(Opened, Resolved)> {
        // Agents send their first queries in parallel, all with `--stale-ok`; without an index
        // yet, each would fail. Open once directly on the fast path instead of probing first.
        if freshness == Freshness::Stale {
            match trace::time("open shard", || {
                query::try_open(&self.home, &resolved, Freshness::Stale)
            })? {
                Some(opened) if opened.indexed_at.is_some() => return Ok((opened, resolved)),
                Some(_) => {}
                None if was_indexed(&self.home.shard_path(&resolved.target.root_key))? => {
                    return Err(Error::failure(format!(
                        "{} is not indexed; run `lantern index` first",
                        resolved.target.root.display()
                    )));
                }
                None => {}
            }
        }
        self.refuse_first_index(&resolved.target, true, false)?;
        let refreshed = refresh::refresh(
            &self.home,
            &resolved.target,
            &self.settings,
            Mode::Incremental,
        )?;
        let opened = match refreshed.conn {
            Some(conn) => query::from_conn(conn, &resolved, Freshness::Walk)?.ok_or_else(|| {
                Error::failure(format!(
                    "{} is not indexed; run `lantern index` first",
                    resolved.target.root.display()
                ))
            })?,
            None => query::open(&self.home, &resolved, Freshness::Walk)?,
        };
        Ok((opened, resolved))
    }

    pub fn symbols(
        &self,
        cwd: &Path,
        query: &SymbolQuery,
        freshness: Freshness,
        page: &PageRequest,
    ) -> Result<SymbolsFound> {
        let (opened, resolved) = self.open_root(cwd, freshness)?;
        let mut found = trace::time("query", || query::symbols::run(&opened, query, page))?;
        rebase(
            &resolved.scope,
            found.page.rows.iter_mut().map(|hit| &mut hit.path),
        );
        Ok(found)
    }

    pub fn code(
        &self,
        cwd: &Path,
        query: &CodeQuery,
        freshness: Freshness,
        page: &PageRequest,
    ) -> Result<CodeFound> {
        let (opened, resolved) = self.open_root(cwd, freshness)?;
        let mut found = trace::time("query", || query::code::run(&opened, query, page))?;
        rebase(
            &resolved.scope,
            found.page.rows.iter_mut().map(|hit| &mut hit.path),
        );
        Ok(found)
    }

    pub fn refs(
        &self,
        cwd: &Path,
        query: &RefsQuery,
        freshness: Freshness,
        page: &PageRequest,
    ) -> Result<Page<RefHit>> {
        let (opened, resolved) = self.open_root(cwd, freshness)?;
        let mut found = trace::time("query", || query::refs::run(&opened, query, page))?;
        rebase(
            &resolved.scope,
            found.rows.iter_mut().map(|hit| &mut hit.path),
        );
        Ok(found)
    }

    pub fn graph(&self, cwd: &Path, query: &GraphQuery, freshness: Freshness) -> Result<Graph> {
        let (opened, resolved) = self.open_root(cwd, freshness)?;
        let mut graph = query::graph::run(&opened, query)?;
        rebase(
            &resolved.scope,
            graph.nodes.iter_mut().map(|node| &mut node.path),
        );
        Ok(graph)
    }

    /// Reads git's diff and parses the changed files; it neither needs nor refreshes an index.
    pub fn changes(
        &self,
        cwd: &Path,
        query: &ChangesQuery,
        page: &PageRequest,
    ) -> Result<Page<ChangedFile>> {
        let (root, scope) = workspace::repository(cwd)?.ok_or_else(|| {
            Error::usage(format!(
                "{} is not inside a Git repository, and `changes` reads git's diff",
                cwd.display()
            ))
        })?;
        let mut found = changes::run(&root, &scope, query, page, self.settings.max_file_size)?;
        rebase(
            &scope,
            found.rows.iter_mut().flat_map(|file| {
                let moves = file
                    .symbols
                    .iter_mut()
                    .filter_map(|symbol| match &mut symbol.moved {
                        Some(Move::From(place) | Move::To(place)) => Some(&mut place.path),
                        None => None,
                    });
                std::iter::once(&mut file.path)
                    .chain(&mut file.old_path)
                    .chain(moves)
            }),
        );
        Ok(found)
    }

    /// Lists the symbols of one file, which can be outside the start directory.
    pub fn outline(
        &self,
        cwd: &Path,
        file: &str,
        freshness: Freshness,
        page: &PageRequest,
    ) -> Result<Outline> {
        let resolved = workspace::resolve(cwd, &self.home)?;
        let max_file_size = self.settings.max_file_size;
        if let Some(path) = self.unindexed_file(cwd, file, &resolved)? {
            let shown = match paths::relative(&resolved.target.root, &path) {
                Some(relative) => paths::from_dir(&resolved.scope, &relative),
                None => file.replace('\\', "/"),
            };
            return query::outline::from_disk(&path, &shown, max_file_size, page);
        }
        let (opened, resolved) = self.open_resolved(resolved, freshness)?;
        let mut outline = if Path::new(file).is_absolute() {
            let absolute =
                paths::canonical(Path::new(file)).map_err(|error| match error.kind() {
                    std::io::ErrorKind::NotFound => Error::usage(format!("{file} does not exist")),
                    _ => Error::io(Path::new(file), &error),
                })?;
            let relative = paths::relative(&resolved.target.root, &absolute)
                .ok_or_else(|| Error::usage(format!("{file} is outside the workspace")))?;
            query::outline::run(&opened, "", &relative, max_file_size, page)?
        } else {
            trace::time("query", || {
                query::outline::run(&opened, &resolved.scope, file, max_file_size, page)
            })?
        };
        rebase(&resolved.scope, std::iter::once(&mut outline.path));
        Ok(outline)
    }

    /// A file on the disk that no index here holds: outside the root, or under a root that a
    /// query does not index. Under such a root, any other path is an error, not a refused index.
    fn unindexed_file(
        &self,
        cwd: &Path,
        file: &str,
        resolved: &Resolved,
    ) -> Result<Option<PathBuf>> {
        let path = paths::canonical(&cwd.join(file))
            .ok()
            .filter(|path| path.is_file());
        let indexable = self.query_may_index(&resolved.target)?;
        match path {
            Some(path) if !indexable => Ok(Some(path)),
            Some(path) if paths::relative(&resolved.target.root, &path).is_none() => Ok(Some(path)),
            None if !indexable && cwd.join(file).is_dir() => Err(Error::usage(format!(
                "{file} is a folder; outline takes one file"
            ))),
            None if !indexable => Err(Error::failure(format!("{file} does not exist"))),
            _ => Ok(None),
        }
    }

    /// Mirrors `refuse_first_index` for a query.
    fn query_may_index(&self, target: &Target) -> Result<bool> {
        if target.source != SourceKind::Folder && !workspace::is_broad_root(&target.root) {
            return Ok(true);
        }
        was_indexed(&self.home.shard_path(&target.root_key))
    }
}

/// A failed first index leaves a shard without `indexed_at`; an older schema was indexed once.
fn was_indexed(path: &Path) -> Result<bool> {
    match read_was_indexed(path) {
        // Only a written file can be damaged; `index --rebuild` replaces it.
        Err(error) if error.kind() == ErrorKind::Damaged => Ok(true),
        indexed => indexed,
    }
}

fn read_was_indexed(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let Some(conn) = shard::open_existing(path)? else {
        return Ok(schema_version(path)? > 0);
    };
    Ok(shard::meta(&conn)?.is_some_and(|meta| meta.indexed_at.is_some()))
}

/// True for the shard itself and its WAL and shared-memory files.
fn is_shard_file(file: &Path, shard_path: &Path) -> bool {
    ["", "-wal", "-shm"].iter().any(|suffix| {
        let mut name = shard_path.as_os_str().to_owned();
        name.push(suffix);
        file.as_os_str() == name
    })
}

/// Rewrites workspace-relative paths relative to the start directory, so a printed path works as
/// a `--path` or `outline` argument from the same directory.
fn rebase<'path>(scope: &str, targets: impl Iterator<Item = &'path mut String>) {
    for path in targets {
        *path = paths::from_dir(scope, path);
    }
}
