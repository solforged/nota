//! Host-local disposable SQLite + FTS5 + directed link graph cache for `notes/`.
//!
//! Markdown files under `<vault>/notes/` remain the canonical source of truth.
//! The SQLite database lives outside the vault under `$XDG_CACHE_HOME/nota/`
//! (never synced over Obsidian Sync) and syncs incrementally by `(mtime_ns, size_bytes)`
//! whenever `nota find` or `nota graph` runs.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::wiki::{self, DocStatus, ENTRY_TYPES, collect_note_files, fnv1a_64, parse_note_text};

const SCHEMA_VERSION: u32 = 1;

const SCHEMA_SQL: &str = r#"
CREATE TABLE notes (
    rel_path    TEXT PRIMARY KEY,
    denote_id   TEXT,
    mtime_ns    INTEGER NOT NULL,
    size_bytes  INTEGER NOT NULL,
    title       TEXT NOT NULL,
    doc_type    TEXT,
    status      TEXT,
    description TEXT,
    parent_rel  TEXT,
    updated_at  TEXT,
    body_hash   TEXT NOT NULL
);
CREATE INDEX idx_notes_type ON notes(doc_type);
CREATE INDEX idx_notes_parent ON notes(parent_rel);
CREATE INDEX idx_notes_denote ON notes(denote_id);

CREATE TABLE note_tags (
    rel_path TEXT NOT NULL REFERENCES notes(rel_path) ON DELETE CASCADE,
    tag      TEXT NOT NULL,
    PRIMARY KEY (rel_path, tag)
);
CREATE INDEX idx_note_tags_tag ON note_tags(tag);

CREATE TABLE links (
    src_rel TEXT NOT NULL REFERENCES notes(rel_path) ON DELETE CASCADE,
    dst_rel TEXT NOT NULL,
    PRIMARY KEY (src_rel, dst_rel)
);
CREATE INDEX idx_links_dst ON links(dst_rel);

CREATE VIRTUAL TABLE notes_fts USING fts5(
    rel_path UNINDEXED,
    title,
    tags,
    description,
    body,
    tokenize = 'unicode61 remove_diacritics 2'
);
"#;

#[derive(Clone, Debug, Default)]
pub struct SearchFilter {
    pub words: Vec<String>,
    pub tags: Vec<String>,
    pub doc_type: Option<String>,
    pub status: Option<DocStatus>,
    pub unmapped_only: bool,
    pub under_map: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub rel_path: String,
    pub title: String,
    pub doc_type: Option<String>,
    pub status: Option<DocStatus>,
    pub tags: Vec<String>,
    pub in_degree: usize,
    pub out_degree: usize,
    pub mapped: bool,
    pub snippet: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SearchResult {
    pub total: usize,
    pub hits: Vec<SearchHit>,
}

#[derive(Clone, Debug)]
pub struct ReindexStats {
    pub db_path: PathBuf,
    pub notes: usize,
    pub links: usize,
    pub elapsed_ms: u128,
}

#[derive(Clone, Debug)]
pub struct MapTreeNode {
    pub rel_path: String,
    pub title: String,
    pub depth: usize,
    pub child_maps: usize,
    pub scoped_notes: usize,
}

#[derive(Clone, Debug)]
pub struct NeighborEntry {
    pub rel_path: String,
    pub title: String,
    pub doc_type: Option<String>,
    pub in_degree: usize,
    pub out_degree: usize,
    pub shared: usize,
}

#[derive(Clone, Debug)]
pub struct NeighborsReport {
    pub target_rel: String,
    pub target_title: String,
    pub target_type: Option<String>,
    pub incoming: Vec<NeighborEntry>,
    pub outgoing: Vec<NeighborEntry>,
    pub second_hop: Vec<NeighborEntry>,
}

#[derive(Clone, Debug)]
pub struct HubEntry {
    pub rel_path: String,
    pub title: String,
    pub doc_type: Option<String>,
    pub in_degree: usize,
    pub out_degree: usize,
    pub tags: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct BridgeEntry {
    pub rel_path: String,
    pub title: String,
    pub doc_type: Option<String>,
    pub domains: Vec<String>,
    pub cross_edges: usize,
    pub in_degree: usize,
}

pub struct WikiIndex {
    vault: PathBuf,
    db_path: PathBuf,
    conn: Connection,
}

#[derive(Clone, Debug)]
struct CachedNote {
    rel_path: String,
    denote_id: Option<String>,
    title: String,
    doc_type: Option<String>,
    status: Option<DocStatus>,
    description: Option<String>,
    parent_rel: Option<String>,
    tags: Vec<String>,
    out_links: BTreeSet<String>,
    in_links: BTreeSet<String>,
    mapped: bool,
}

impl CachedNote {
    fn is_live(&self) -> bool {
        self.status != Some(DocStatus::Deprecated)
    }

    fn is_entry_point(&self) -> bool {
        self.is_live()
            && self
                .doc_type
                .as_deref()
                .is_some_and(|t| ENTRY_TYPES.contains(&t))
    }
}

struct GraphState {
    notes: Vec<CachedNote>,
    idx_by_rel: HashMap<String, usize>,
    children_by_map: BTreeMap<usize, Vec<usize>>,
    root_maps: Vec<usize>,
}

pub fn cache_db_path(home: &Path, vault: &Path) -> PathBuf {
    let cache_root = env::var_os("NOTA_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::var_os("XDG_CACHE_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".cache"))
                .join("nota")
        });
    let canonical = fs::canonicalize(vault).unwrap_or_else(|_| vault.to_path_buf());
    let hash = fnv1a_64(canonical.to_string_lossy().as_bytes());
    cache_root.join(format!("wiki-{hash:016x}.db"))
}

impl WikiIndex {
    /// Opens (or initializes) the host-local SQLite cache and incrementally
    /// syncs changed/added/deleted files in `<vault>/notes/`.
    pub fn open_synced(home: &Path, vault: &Path) -> Result<Self> {
        let mut index = Self::open_raw(home, vault)?;
        index.sync()?;
        Ok(index)
    }

    /// Drops and rebuilds the host-local SQLite cache from scratch.
    pub fn rebuild(home: &Path, vault: &Path) -> Result<ReindexStats> {
        let started = Instant::now();
        let mut index = Self::open_raw(home, vault)?;
        index.recreate_schema()?;
        index.sync()?;
        let notes: i64 = index
            .conn
            .query_row("SELECT COUNT(*) FROM notes", [], |row| row.get(0))?;
        let links: i64 = index
            .conn
            .query_row("SELECT COUNT(*) FROM links", [], |row| row.get(0))?;
        Ok(ReindexStats {
            db_path: index.db_path,
            notes: usize::try_from(notes).unwrap_or(0),
            links: usize::try_from(links).unwrap_or(0),
            elapsed_ms: started.elapsed().as_millis(),
        })
    }

    fn open_raw(home: &Path, vault: &Path) -> Result<Self> {
        let db_path = cache_db_path(home, vault);
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        let conn =
            Connection::open(&db_path).with_context(|| format!("opening {}", db_path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;",
        )?;

        let mut index = Self {
            vault: vault.to_path_buf(),
            db_path,
            conn,
        };
        let version: u32 = index
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            index.recreate_schema()?;
        }
        Ok(index)
    }

    fn recreate_schema(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute_batch(
            "DROP TABLE IF EXISTS notes_fts;
             DROP TABLE IF EXISTS links;
             DROP TABLE IF EXISTS note_tags;
             DROP TABLE IF EXISTS notes;",
        )?;
        tx.execute_batch(SCHEMA_SQL)?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        let mut existing: HashMap<String, (i64, i64)> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT rel_path, mtime_ns, size_bytes FROM notes")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (rel, mtime, size) = row?;
                existing.insert(rel, (mtime, size));
            }
        }

        let mut on_disk: HashMap<String, (PathBuf, i64, i64)> = HashMap::new();
        for rel in collect_note_files(&self.vault) {
            let abs = self.vault.join(&rel);
            let Ok(meta) = fs::metadata(&abs) else {
                continue;
            };
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
                .unwrap_or(0);
            let size_bytes = i64::try_from(meta.len()).unwrap_or(i64::MAX);
            on_disk.insert(
                rel.to_string_lossy().into_owned(),
                (rel, mtime_ns, size_bytes),
            );
        }

        let deleted: Vec<String> = existing
            .keys()
            .filter(|rel| !on_disk.contains_key(rel.as_str()))
            .cloned()
            .collect();

        let mut changed: Vec<(String, PathBuf, i64, i64)> = Vec::new();
        for (rel_str, (rel, mtime_ns, size_bytes)) in on_disk {
            match existing.get(&rel_str) {
                Some(&(old_mtime, old_size)) if old_mtime == mtime_ns && old_size == size_bytes => {
                }
                _ => changed.push((rel_str, rel, mtime_ns, size_bytes)),
            }
        }

        if deleted.is_empty() && changed.is_empty() {
            return Ok(());
        }

        let tx = self.conn.transaction()?;
        for rel_str in &deleted {
            delete_note_rows(&tx, rel_str)?;
        }
        for (rel_str, rel, mtime_ns, size_bytes) in changed {
            let abs = self.vault.join(&rel);
            let text =
                fs::read_to_string(&abs).with_context(|| format!("reading {}", abs.display()))?;
            let parsed = parse_note_text(&rel, &text);
            upsert_note_rows(&tx, &rel_str, mtime_ns, size_bytes, &parsed)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn load_graph(&self) -> Result<GraphState> {
        let mut notes = Vec::new();
        let mut idx_by_rel = HashMap::new();

        {
            let mut stmt = self.conn.prepare(
                "SELECT rel_path, denote_id, title, doc_type, status, description, parent_rel
                 FROM notes
                 ORDER BY rel_path",
            )?;
            let rows = stmt.query_map([], |row| {
                let status_raw: Option<String> = row.get(4)?;
                Ok(CachedNote {
                    rel_path: row.get(0)?,
                    denote_id: row.get(1)?,
                    title: row.get(2)?,
                    doc_type: row.get(3)?,
                    status: status_raw.as_deref().and_then(DocStatus::parse),
                    description: row.get(5)?,
                    parent_rel: row.get(6)?,
                    tags: Vec::new(),
                    out_links: BTreeSet::new(),
                    in_links: BTreeSet::new(),
                    mapped: false,
                })
            })?;
            for row in rows {
                let note = row?;
                let idx = notes.len();
                idx_by_rel.insert(note.rel_path.clone(), idx);
                notes.push(note);
            }
        }

        {
            let mut stmt = self
                .conn
                .prepare("SELECT rel_path, tag FROM note_tags ORDER BY rel_path, tag")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (rel, tag) = row?;
                if let Some(&idx) = idx_by_rel.get(&rel) {
                    notes[idx].tags.push(tag);
                }
            }
        }

        let mut edges: Vec<(usize, usize)> = Vec::new();
        {
            let mut stmt = self.conn.prepare("SELECT src_rel, dst_rel FROM links")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (src, dst) = row?;
                if let (Some(&s_idx), Some(&d_idx)) = (idx_by_rel.get(&src), idx_by_rel.get(&dst))
                    && s_idx != d_idx
                    && notes[s_idx].is_live()
                    && notes[d_idx].is_live()
                {
                    edges.push((s_idx, d_idx));
                }
            }
        }
        for (s_idx, d_idx) in edges {
            let src_rel = notes[s_idx].rel_path.clone();
            let dst_rel = notes[d_idx].rel_path.clone();
            notes[s_idx].out_links.insert(dst_rel);
            notes[d_idx].in_links.insert(src_rel);
        }

        // Global directed BFS reachability from live entry points.
        let mut queue = VecDeque::new();
        for (idx, note) in notes.iter_mut().enumerate() {
            if note.is_entry_point() {
                note.mapped = true;
                queue.push_back(idx);
            }
        }
        while let Some(curr) = queue.pop_front() {
            let targets: Vec<String> = notes[curr].out_links.iter().cloned().collect();
            for target_rel in targets {
                if let Some(&next) = idx_by_rel.get(&target_rel)
                    && !notes[next].mapped
                    && notes[next].is_live()
                {
                    notes[next].mapped = true;
                    queue.push_back(next);
                }
            }
        }

        // Map parent-child forest among live `type: map` notes.
        let mut children_by_map: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        let mut root_maps: Vec<usize> = Vec::new();
        for (idx, note) in notes.iter().enumerate() {
            if !note.is_live() || note.doc_type.as_deref() != Some("map") {
                continue;
            }
            let live_parent = note
                .parent_rel
                .as_ref()
                .and_then(|p| idx_by_rel.get(p).copied())
                .filter(|&p_idx| {
                    p_idx != idx
                        && notes[p_idx].is_live()
                        && notes[p_idx].doc_type.as_deref() == Some("map")
                });
            if let Some(p_idx) = live_parent {
                children_by_map.entry(p_idx).or_default().push(idx);
            } else {
                root_maps.push(idx);
            }
        }
        root_maps.sort_by_key(|&i| notes[i].title.to_lowercase());
        for kids in children_by_map.values_mut() {
            kids.sort_by_key(|&i| notes[i].title.to_lowercase());
        }

        Ok(GraphState {
            notes,
            idx_by_rel,
            children_by_map,
            root_maps,
        })
    }

    /// Resolves a note specifier for `nota open`: accepts exact `rel_path`,
    /// bare filename inside `notes/`, or a unique Denote ID (`YYYYMMDDTHHMMSS`).
    /// Returns `Ok(None)` when `what` does not match any wiki note.
    pub fn resolve_for_open(&self, what: &str) -> Result<Option<String>> {
        let cleaned = what.trim().trim_start_matches("./");
        if cleaned.is_empty() {
            return Ok(None);
        }
        // Try exact rel_path or notes/<cleaned>.
        for candidate in [
            cleaned.to_string(),
            format!("{}/{cleaned}", wiki::NOTES_DIR),
        ] {
            if let Some(found) = self
                .conn
                .query_row(
                    "SELECT rel_path FROM notes WHERE rel_path = ?1",
                    params![candidate],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            {
                return Ok(Some(found));
            }
        }
        // Try Denote ID exact or prefix (only when `what` looks like a Denote timestamp).
        let is_denote_like = cleaned.len() >= 8
            && cleaned.as_bytes()[..8].iter().all(u8::is_ascii_digit)
            && cleaned
                .as_bytes()
                .iter()
                .all(|b| b.is_ascii_digit() || *b == b'T');
        if is_denote_like {
            let pattern = format!("{cleaned}%");
            let mut stmt = self
                .conn
                .prepare("SELECT rel_path FROM notes WHERE denote_id LIKE ?1 ORDER BY rel_path")?;
            let matches: Vec<String> = stmt
                .query_map(params![pattern], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            return match matches.len() {
                0 => Ok(None),
                1 => Ok(Some(matches.into_iter().next().unwrap())),
                _ => bail!(
                    "`{what}` matches multiple notes:\n  {}",
                    matches
                        .iter()
                        .take(5)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n  ")
                ),
            };
        }
        Ok(None)
    }

    fn resolve_note_in_graph(
        &self,
        graph: &GraphState,
        query: &str,
        maps_only: bool,
    ) -> Result<usize> {
        let cleaned = query.trim().trim_start_matches("./");
        if cleaned.is_empty() {
            bail!("note specifier is empty");
        }
        let matches_kind = |n: &CachedNote| !maps_only || n.doc_type.as_deref() == Some("map");

        // 1. Exact path or notes/<cleaned>.
        for candidate in [
            cleaned.to_string(),
            format!("{}/{cleaned}", wiki::NOTES_DIR),
        ] {
            if let Some(&idx) = graph.idx_by_rel.get(&candidate)
                && matches_kind(&graph.notes[idx])
            {
                return Ok(idx);
            }
        }

        // 2. Exact Denote ID or exact case-insensitive title.
        let lower = cleaned.to_lowercase();
        let exact: Vec<usize> = graph
            .notes
            .iter()
            .enumerate()
            .filter(|(_, n)| matches_kind(n))
            .filter(|(_, n)| {
                n.denote_id.as_deref() == Some(cleaned) || n.title.to_lowercase() == lower
            })
            .map(|(i, _)| i)
            .collect();
        if exact.len() == 1 {
            return Ok(exact[0]);
        }

        // 3. Unique substring match on rel_path, denote_id, or title (live notes first).
        let mut partial: Vec<usize> = graph
            .notes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.is_live() && matches_kind(n))
            .filter(|(_, n)| {
                n.rel_path.to_lowercase().contains(&lower)
                    || n.title.to_lowercase().contains(&lower)
            })
            .map(|(i, _)| i)
            .collect();
        if partial.is_empty() {
            partial = graph
                .notes
                .iter()
                .enumerate()
                .filter(|(_, n)| matches_kind(n))
                .filter(|(_, n)| {
                    n.rel_path.to_lowercase().contains(&lower)
                        || n.title.to_lowercase().contains(&lower)
                })
                .map(|(i, _)| i)
                .collect();
        }
        match partial.len() {
            0 => {
                let kind = if maps_only { "map" } else { "note" };
                bail!("no {kind} matches `{query}`")
            }
            1 => Ok(partial[0]),
            n => {
                let preview: Vec<String> = partial
                    .iter()
                    .take(5)
                    .map(|&i| format!("{}  {}", graph.notes[i].rel_path, graph.notes[i].title))
                    .collect();
                bail!(
                    "`{query}` is ambiguous ({n} matches):\n  {}",
                    preview.join("\n  ")
                )
            }
        }
    }

    /// Runs BM25-ranked FTS5 + metadata + graph-scoped search across `notes/`.
    pub fn search(&self, filter: &SearchFilter) -> Result<SearchResult> {
        let graph = self.load_graph()?;
        let include_deprecated = filter.status == Some(DocStatus::Deprecated);

        let scope: Option<BTreeSet<usize>> = match &filter.under_map {
            None => None,
            Some(spec) => {
                let map_idx = self.resolve_note_in_graph(&graph, spec, true)?;
                Some(graph.scope_indices(map_idx, true))
            }
        };

        let fts_query = build_fts_query(&filter.words);
        let mut ranked_rels: Vec<(String, Option<String>)> = Vec::new();
        if let Some(q) = &fts_query {
            let mut stmt = self.conn.prepare(
                "SELECT f.rel_path,
                        snippet(notes_fts, 4, '', '', '…', 18) AS body_snip
                 FROM notes_fts AS f
                 JOIN notes AS n ON n.rel_path = f.rel_path
                 WHERE notes_fts MATCH ?1
                 ORDER BY bm25(notes_fts, 0.0, 10.0, 5.0, 4.0, 1.0) ASC, n.title ASC",
            )?;
            let rows = stmt.query_map(params![q], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            for row in rows {
                ranked_rels.push(row?);
            }
        } else if !filter.words.is_empty() {
            // Query contained only punctuation with no searchable FTS tokens.
            return Ok(SearchResult {
                total: 0,
                hits: Vec::new(),
            });
        } else {
            let mut indices: Vec<usize> = (0..graph.notes.len()).collect();
            indices.sort_by_key(|&i| graph.notes[i].title.to_lowercase());
            for idx in indices {
                ranked_rels.push((graph.notes[idx].rel_path.clone(), None));
            }
        }

        let mut all_hits = Vec::new();
        for (rel_path, body_snip) in ranked_rels {
            let Some(&idx) = graph.idx_by_rel.get(&rel_path) else {
                continue;
            };
            let note = &graph.notes[idx];
            if !include_deprecated && !note.is_live() {
                continue;
            }
            if filter.unmapped_only && note.mapped {
                continue;
            }
            if let Some(want_status) = filter.status
                && note.status != Some(want_status)
            {
                continue;
            }
            if let Some(want_type) = &filter.doc_type
                && !note
                    .doc_type
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(want_type))
            {
                continue;
            }
            if let Some(allowed) = &scope
                && !allowed.contains(&idx)
            {
                continue;
            }
            if !filter
                .tags
                .iter()
                .all(|want| note.tags.iter().any(|t| t.eq_ignore_ascii_case(want)))
            {
                continue;
            }

            let snippet = if fts_query.is_some() {
                clean_snippet(body_snip.as_deref())
                    .or_else(|| clean_snippet(note.description.as_deref()))
            } else {
                None
            };

            all_hits.push(SearchHit {
                rel_path: note.rel_path.clone(),
                title: note.title.clone(),
                doc_type: note.doc_type.clone(),
                status: note.status,
                tags: note.tags.clone(),
                in_degree: note.in_links.len(),
                out_degree: note.out_links.len(),
                mapped: note.mapped,
                snippet,
            });
        }

        let total = all_hits.len();
        if let Some(limit) = filter.limit {
            all_hits.truncate(limit);
        }
        Ok(SearchResult {
            total,
            hits: all_hits,
        })
    }

    pub fn graph_maps(&self, under_map: Option<&str>) -> Result<Vec<MapTreeNode>> {
        let graph = self.load_graph()?;
        let roots: Vec<usize> = match under_map {
            None => graph.root_maps.clone(),
            Some(spec) => vec![self.resolve_note_in_graph(&graph, spec, true)?],
        };
        let mut out = Vec::new();
        let mut visited = BTreeSet::new();
        for root in roots {
            graph.walk_map_tree(root, 0, &mut visited, &mut out);
        }
        Ok(out)
    }

    pub fn graph_backlinks(&self, note_spec: &str) -> Result<(String, String, Vec<NeighborEntry>)> {
        let graph = self.load_graph()?;
        let target_idx = self.resolve_note_in_graph(&graph, note_spec, false)?;
        let target = &graph.notes[target_idx];
        let mut entries: Vec<NeighborEntry> = target
            .in_links
            .iter()
            .filter_map(|rel| graph.idx_by_rel.get(rel).copied())
            .map(|i| {
                let n = &graph.notes[i];
                NeighborEntry {
                    rel_path: n.rel_path.clone(),
                    title: n.title.clone(),
                    doc_type: n.doc_type.clone(),
                    in_degree: n.in_links.len(),
                    out_degree: n.out_links.len(),
                    shared: 0,
                }
            })
            .collect();
        entries.sort_by(|a, b| {
            b.in_degree
                .cmp(&a.in_degree)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });
        Ok((target.rel_path.clone(), target.title.clone(), entries))
    }

    pub fn graph_neighbors(&self, note_spec: &str, depth: usize) -> Result<NeighborsReport> {
        let graph = self.load_graph()?;
        let target_idx = self.resolve_note_in_graph(&graph, note_spec, false)?;
        let target = &graph.notes[target_idx];

        let mut incoming: Vec<NeighborEntry> = target
            .in_links
            .iter()
            .filter_map(|rel| graph.idx_by_rel.get(rel).copied())
            .map(|i| neighbor_entry(&graph.notes[i], 0))
            .collect();
        incoming.sort_by(|a, b| {
            b.in_degree
                .cmp(&a.in_degree)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });

        let mut outgoing: Vec<NeighborEntry> = target
            .out_links
            .iter()
            .filter_map(|rel| graph.idx_by_rel.get(rel).copied())
            .map(|i| neighbor_entry(&graph.notes[i], 0))
            .collect();
        outgoing.sort_by(|a, b| {
            b.in_degree
                .cmp(&a.in_degree)
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });

        let mut second_hop = Vec::new();
        if depth >= 2 {
            let mut hop1: BTreeSet<usize> = BTreeSet::new();
            for rel in target.in_links.iter().chain(target.out_links.iter()) {
                if let Some(&idx) = graph.idx_by_rel.get(rel) {
                    hop1.insert(idx);
                }
            }
            let mut hop2_counts: BTreeMap<usize, usize> = BTreeMap::new();
            for &n1 in &hop1 {
                let node = &graph.notes[n1];
                let mut seen_from_n1 = BTreeSet::new();
                for rel in node.in_links.iter().chain(node.out_links.iter()) {
                    if let Some(&n2) = graph.idx_by_rel.get(rel)
                        && n2 != target_idx
                        && !hop1.contains(&n2)
                        && seen_from_n1.insert(n2)
                    {
                        *hop2_counts.entry(n2).or_default() += 1;
                    }
                }
            }
            second_hop = hop2_counts
                .into_iter()
                .map(|(idx, shared)| neighbor_entry(&graph.notes[idx], shared))
                .collect();
            second_hop.sort_by(|a, b| {
                b.shared
                    .cmp(&a.shared)
                    .then_with(|| b.in_degree.cmp(&a.in_degree))
                    .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
            });
            second_hop.truncate(25);
        }

        Ok(NeighborsReport {
            target_rel: target.rel_path.clone(),
            target_title: target.title.clone(),
            target_type: target.doc_type.clone(),
            incoming,
            outgoing,
            second_hop,
        })
    }

    pub fn graph_hubs(
        &self,
        under_map: Option<&str>,
        tag: Option<&str>,
        doc_type: Option<&str>,
        limit: usize,
    ) -> Result<Vec<HubEntry>> {
        let graph = self.load_graph()?;
        let scope: Option<BTreeSet<usize>> = match under_map {
            None => None,
            Some(spec) => {
                let map_idx = self.resolve_note_in_graph(&graph, spec, true)?;
                Some(graph.scope_indices(map_idx, false))
            }
        };

        let mut hubs: Vec<HubEntry> = graph
            .notes
            .iter()
            .enumerate()
            .filter(|(idx, n)| {
                if !n.is_live() || n.in_links.is_empty() {
                    return false;
                }
                if let Some(allowed) = &scope
                    && !allowed.contains(idx)
                {
                    return false;
                }
                if let Some(want_tag) = tag
                    && !n.tags.iter().any(|t| t.eq_ignore_ascii_case(want_tag))
                {
                    return false;
                }
                if let Some(want_type) = doc_type {
                    if !n
                        .doc_type
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case(want_type))
                    {
                        return false;
                    }
                } else if n.doc_type.as_deref() == Some("map") {
                    return false;
                }
                true
            })
            .map(|(_, n)| HubEntry {
                rel_path: n.rel_path.clone(),
                title: n.title.clone(),
                doc_type: n.doc_type.clone(),
                in_degree: n.in_links.len(),
                out_degree: n.out_links.len(),
                tags: n.tags.clone(),
            })
            .collect();

        hubs.sort_by(|a, b| {
            b.in_degree
                .cmp(&a.in_degree)
                .then_with(|| b.out_degree.cmp(&a.out_degree))
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });
        hubs.truncate(limit);
        Ok(hubs)
    }

    pub fn graph_tags(
        &self,
        under_map: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<(String, usize)>> {
        let graph = self.load_graph()?;
        let scope: Option<BTreeSet<usize>> = match under_map {
            None => None,
            Some(spec) => {
                let map_idx = self.resolve_note_in_graph(&graph, spec, true)?;
                Some(graph.scope_indices(map_idx, true))
            }
        };

        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for (idx, note) in graph.notes.iter().enumerate() {
            if !note.is_live() {
                continue;
            }
            if let Some(allowed) = &scope
                && !allowed.contains(&idx)
            {
                continue;
            }
            let mut seen = BTreeSet::new();
            for tag in &note.tags {
                if seen.insert(tag.as_str()) {
                    *counts.entry(tag.clone()).or_default() += 1;
                }
            }
        }
        let mut sorted: Vec<(String, usize)> = counts.into_iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        if let Some(max) = limit {
            sorted.truncate(max);
        }
        Ok(sorted)
    }

    pub fn graph_bridges(&self, limit: usize) -> Result<Vec<BridgeEntry>> {
        let graph = self.load_graph()?;
        // Map each live non-map note to the set of top-level Domains that own it.
        let mut domains_by_note: HashMap<usize, BTreeSet<usize>> = HashMap::new();
        for &domain_idx in &graph.root_maps {
            for note_idx in graph.scope_indices(domain_idx, false) {
                domains_by_note
                    .entry(note_idx)
                    .or_default()
                    .insert(domain_idx);
            }
        }

        let mut bridges = Vec::new();
        for (idx, note) in graph.notes.iter().enumerate() {
            if !note.is_live() || note.doc_type.as_deref() == Some("map") {
                continue;
            }
            let own_domains = domains_by_note.get(&idx).cloned().unwrap_or_default();
            let mut spanned_domains = own_domains.clone();
            let mut cross_edges = 0usize;

            for rel in note.out_links.iter().chain(note.in_links.iter()) {
                let Some(&nbr) = graph.idx_by_rel.get(rel) else {
                    continue;
                };
                if graph.notes[nbr].doc_type.as_deref() == Some("map") {
                    continue;
                }
                if let Some(nbr_domains) = domains_by_note.get(&nbr) {
                    let crosses = if own_domains.is_empty() {
                        false
                    } else {
                        nbr_domains.iter().any(|d| !own_domains.contains(d))
                    };
                    if crosses {
                        cross_edges += 1;
                        spanned_domains.extend(nbr_domains.iter().copied());
                    }
                }
            }

            if spanned_domains.len() >= 2 {
                let mut domain_titles: Vec<String> = spanned_domains
                    .into_iter()
                    .map(|d| graph.notes[d].title.clone())
                    .collect();
                domain_titles.sort();
                bridges.push(BridgeEntry {
                    rel_path: note.rel_path.clone(),
                    title: note.title.clone(),
                    doc_type: note.doc_type.clone(),
                    domains: domain_titles,
                    cross_edges,
                    in_degree: note.in_links.len(),
                });
            }
        }

        bridges.sort_by(|a, b| {
            b.domains
                .len()
                .cmp(&a.domains.len())
                .then_with(|| b.cross_edges.cmp(&a.cross_edges))
                .then_with(|| b.in_degree.cmp(&a.in_degree))
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });
        bridges.truncate(limit);
        Ok(bridges)
    }
}

impl GraphState {
    fn owned_maps(&self, root_idx: usize) -> Vec<usize> {
        let mut owned = Vec::new();
        let mut seen = BTreeSet::from([root_idx]);
        let mut queue = VecDeque::from([root_idx]);
        while let Some(curr) = queue.pop_front() {
            owned.push(curr);
            if let Some(kids) = self.children_by_map.get(&curr) {
                for &kid in kids {
                    if seen.insert(kid) {
                        queue.push_back(kid);
                    }
                }
            }
        }
        owned
    }

    /// Returns all live notes directly linked from `root_idx` or any of its
    /// `parent:`-descendant maps. When `include_maps` is true, `owned_maps` are
    /// included alongside non-map notes.
    fn scope_indices(&self, root_idx: usize, include_maps: bool) -> BTreeSet<usize> {
        let owned = self.owned_maps(root_idx);
        let mut result = BTreeSet::new();
        if include_maps {
            result.extend(owned.iter().copied());
        }
        for &map_idx in &owned {
            for target_rel in &self.notes[map_idx].out_links {
                if let Some(&dst) = self.idx_by_rel.get(target_rel) {
                    let target = &self.notes[dst];
                    if target.is_live() && target.doc_type.as_deref() != Some("map") {
                        result.insert(dst);
                    }
                }
            }
        }
        result
    }

    fn walk_map_tree(
        &self,
        idx: usize,
        depth: usize,
        visited: &mut BTreeSet<usize>,
        out: &mut Vec<MapTreeNode>,
    ) {
        if !visited.insert(idx) {
            return;
        }
        let owned = self.owned_maps(idx);
        let child_maps = owned.len().saturating_sub(1);
        let scoped_notes = self.scope_indices(idx, false).len();
        out.push(MapTreeNode {
            rel_path: self.notes[idx].rel_path.clone(),
            title: self.notes[idx].title.clone(),
            depth,
            child_maps,
            scoped_notes,
        });
        if let Some(kids) = self.children_by_map.get(&idx) {
            for &kid in kids {
                self.walk_map_tree(kid, depth + 1, visited, out);
            }
        }
    }
}

fn neighbor_entry(note: &CachedNote, shared: usize) -> NeighborEntry {
    NeighborEntry {
        rel_path: note.rel_path.clone(),
        title: note.title.clone(),
        doc_type: note.doc_type.clone(),
        in_degree: note.in_links.len(),
        out_degree: note.out_links.len(),
        shared,
    }
}

fn delete_note_rows(tx: &Transaction<'_>, rel_path: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM notes_fts WHERE rel_path = ?1",
        params![rel_path],
    )?;
    tx.execute("DELETE FROM notes WHERE rel_path = ?1", params![rel_path])?;
    Ok(())
}

fn upsert_note_rows(
    tx: &Transaction<'_>,
    rel_path: &str,
    mtime_ns: i64,
    size_bytes: i64,
    parsed: &wiki::ParsedNote,
) -> Result<()> {
    delete_note_rows(tx, rel_path)?;
    let status_str = parsed.status.map(|s| s.label());
    let parent_str = parsed
        .parent_rel
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    tx.execute(
        "INSERT INTO notes
            (rel_path, denote_id, mtime_ns, size_bytes, title, doc_type, status, description, parent_rel, updated_at, body_hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            rel_path,
            parsed.denote_id.as_deref(),
            mtime_ns,
            size_bytes,
            &parsed.title,
            parsed.doc_type.as_deref(),
            status_str,
            parsed.description.as_deref(),
            parent_str.as_deref(),
            parsed.updated_at.as_deref(),
            &parsed.body_hash,
        ],
    )?;

    {
        let mut tag_stmt =
            tx.prepare("INSERT OR IGNORE INTO note_tags (rel_path, tag) VALUES (?1, ?2)")?;
        for tag in &parsed.tags {
            tag_stmt.execute(params![rel_path, tag])?;
        }
    }

    {
        let mut link_stmt =
            tx.prepare("INSERT OR IGNORE INTO links (src_rel, dst_rel) VALUES (?1, ?2)")?;
        for target in &parsed.out_links {
            link_stmt.execute(params![rel_path, target.to_string_lossy().as_ref()])?;
        }
    }

    let mut fts_tags = parsed.tags.join(" ");
    if !parsed.aliases.is_empty() {
        if !fts_tags.is_empty() {
            fts_tags.push(' ');
        }
        fts_tags.push_str(&parsed.aliases.join(" "));
    }
    tx.execute(
        "INSERT INTO notes_fts (rel_path, title, tags, description, body)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            rel_path,
            &parsed.title,
            &fts_tags,
            parsed.description.as_deref().unwrap_or(""),
            &parsed.body,
        ],
    )?;
    Ok(())
}

/// Builds a hyphen- and punctuation-safe FTS5 AND query from user search words.
/// Wrapping each term in double quotes with a trailing `*` prevents hyphens
/// (`al-Andalus`, `nix-config`) from being parsed as boolean NOT while still
/// supporting prefix and diacritic-folded matches.
fn build_fts_query(words: &[String]) -> Option<String> {
    let mut terms = Vec::new();
    for raw in words {
        let trimmed = raw.trim();
        if !trimmed.chars().any(char::is_alphanumeric) {
            continue;
        }
        let escaped = trimmed.replace('"', "\"\"");
        terms.push(format!("\"{escaped}\"*"));
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}

fn clean_snippet(raw: Option<&str>) -> Option<String> {
    let text = raw?;
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempEnv {
        root: PathBuf,
        home: PathBuf,
        vault: PathBuf,
    }

    impl TempEnv {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("nota-index-test-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let home = root.join("home");
            let vault = root.join("wiki");
            fs::create_dir_all(vault.join("notes")).unwrap();
            fs::create_dir_all(&home).unwrap();
            Self { root, home, vault }
        }

        fn write_note(&self, name: &str, content: &str) {
            fs::write(self.vault.join("notes").join(name), content).unwrap();
        }
    }

    impl Drop for TempEnv {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn fts5_handles_diacritics_hyphens_and_bm25_ranking() {
        let env = TempEnv::new();
        env.write_note(
            "20261231T010001--hunayn.md",
            "---\ntitle: Ḥunayn ibn Isḥāq collation method\ntype: claim\nstatus: draft\ntags: [abbasid, philology]\ndescription: Sense-for-sense Greek medical translation.\n---\n\n# Ḥunayn ibn Isḥāq collation method\n\nWork across al-Andalus and Bayt al-Ḥikma.\n",
        );
        env.write_note(
            "20261231T010002--mention.md",
            "---\ntitle: Unrelated medieval overview\ntype: claim\nstatus: draft\ntags: [medieval]\ndescription: Mentions Hunayn briefly.\n---\n\n# Unrelated medieval overview\n\nOne passing mention of Hunayn in the body.\n",
        );

        let idx = WikiIndex::open_synced(&env.home, &env.vault).unwrap();
        let res = idx
            .search(&SearchFilter {
                words: vec!["Hunayn".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res.total, 2);
        // Title match outranks passing body mention via BM25 weights.
        assert_eq!(res.hits[0].rel_path, "notes/20261231T010001--hunayn.md");

        // Hyphenated queries must not fail FTS5 parsing.
        let hyphen = idx
            .search(&SearchFilter {
                words: vec!["al-Andalus".into(), "Bayt".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hyphen.total, 1);
        assert_eq!(hyphen.hits[0].rel_path, "notes/20261231T010001--hunayn.md");
    }

    #[test]
    fn map_hierarchy_under_filter_neighbors_and_bridges() {
        let env = TempEnv::new();
        env.write_note(
            "20261231T020001--medieval-domain.md",
            "---\ntitle: Medieval Europe\ntype: map\nstatus: draft\ntags: [medieval]\n---\n\n# Medieval Europe\n\n- [Sicily](./20261231T020002--sicily-map.md)\n",
        );
        env.write_note(
            "20261231T020002--sicily-map.md",
            "---\ntitle: Hohenstaufen Sicily\ntype: map\nstatus: draft\nparent: 20261231T020001--medieval-domain.md\ntags: [medieval, sicily]\n---\n\n# Hohenstaufen Sicily\n\n- [Nietzsche on Frederick](./20261231T020003--nietzsche-frederick.md)\n",
        );
        env.write_note(
            "20261231T020003--nietzsche-frederick.md",
            "---\ntitle: Nietzsche on Frederick II\ntype: claim\nstatus: draft\ntags: [nietzsche, sicily]\n---\n\n# Nietzsche on Frederick II\n\nCompare [Hegel](./20261231T020005--hegel.md).\n",
        );
        env.write_note(
            "20261231T020004--philosophy-domain.md",
            "---\ntitle: Philosophy\ntype: map\nstatus: draft\ntags: [philosophy]\n---\n\n# Philosophy\n\n- [Hegel](./20261231T020005--hegel.md)\n",
        );
        env.write_note(
            "20261231T020005--hegel.md",
            "---\ntitle: Hegel\ntype: concept\nstatus: draft\ntags: [philosophy]\n---\n\n# Hegel\n\nDialectics.\n",
        );

        let idx = WikiIndex::open_synced(&env.home, &env.vault).unwrap();
        let tree = idx.graph_maps(None).unwrap();
        assert_eq!(tree.len(), 3);
        assert_eq!(tree[0].title, "Medieval Europe");
        assert_eq!(tree[0].child_maps, 1);
        assert_eq!(tree[0].scoped_notes, 1);
        assert_eq!(tree[1].depth, 1);
        assert_eq!(tree[1].title, "Hohenstaufen Sicily");

        // `--under` scopes strictly to owned maps, not leaking into Hegel via leaf link.
        let scoped = idx
            .search(&SearchFilter {
                under_map: Some("Medieval Europe".into()),
                ..Default::default()
            })
            .unwrap();
        let rels: Vec<&str> = scoped.hits.iter().map(|h| h.rel_path.as_str()).collect();
        assert!(rels.contains(&"notes/20261231T020003--nietzsche-frederick.md"));
        assert!(!rels.contains(&"notes/20261231T020005--hegel.md"));

        // Bridge detection catches the cross-Domain link between Medieval Europe and Philosophy.
        let bridges = idx.graph_bridges(10).unwrap();
        assert_eq!(bridges.len(), 2);
        assert_eq!(bridges[0].domains, vec!["Medieval Europe", "Philosophy"]);

        // Denote ID lookup resolves cleanly for `nota open`.
        assert_eq!(
            idx.resolve_for_open("20261231T020003").unwrap().as_deref(),
            Some("notes/20261231T020003--nietzsche-frederick.md")
        );
    }
}
