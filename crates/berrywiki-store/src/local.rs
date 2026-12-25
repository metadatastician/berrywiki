// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell
// SPDX-License-Identifier: MPL-2.0

//! `LocalFolderStore` — the plain-directory adapter.
//!
//! This is the first `WikiStore`: it lets the engine, tests and (soon) the
//! read-only UI operate on any folder of Markdown pages — including a local
//! clone of a GitHub `.wiki.git` — without git or network access. Git-aware
//! adapters compose on top of it later.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use berrywiki_appstate::journal::RenameEntry;
use berrywiki_appstate::{AppState, MoveJournal};
use berrywiki_core::{
    generate_sidebar, sanitises_field, serialize_source, Diagnostic, PageGraph, PageMetadata,
    SidebarOptions, WikiPage,
};

/// (mtime-nanos, length) fingerprint used to detect external modification.
type Fingerprint = (u128, u64);

fn fingerprint_of(abs: &Path) -> Option<Fingerprint> {
    let m = fs::metadata(abs).ok()?;
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((mtime, m.len()))
}

/// Refuse a tag that would not survive a metadata serialise/parse round trip.
///
/// The block-list form writes `  - <tag>` and the parser reads it back with
/// `trim()`, so a tag is storable exactly when it is non-empty, already
/// trimmed, and needs no sanitising. This is validation, never normalisation:
/// a bad tag is rejected rather than quietly rewritten into something the
/// caller did not ask for.
fn validate_tag(tag: &str) -> Result<()> {
    let reject = |reason: &str| {
        Err(StoreError::InvalidTag {
            tag: tag.to_string(),
            reason: reason.to_string(),
        })
    };
    if tag.is_empty() {
        return reject("a tag cannot be empty");
    }
    if tag != tag.trim() {
        return reject("a tag cannot start or end with whitespace");
    }
    if sanitises_field(tag) {
        return reject("a tag cannot contain a newline, a control character or `-->`");
    }
    Ok(())
}

use crate::error::StoreError;
use crate::paths::{page_filename, validate_component, with_id_suffix};
use crate::{
    Attachment, CreatePageInput, MovePageInput, MovePlan, PageSummary, PlannedRename,
    PlannedRewrite, Result, WikiStore,
};

/// The generated navigation file. It is derived output, never authored, so
/// the sync layer may regenerate it rather than ask a person to reconcile it.
pub const SIDEBAR_FILE: &str = "_Sidebar.md";
const FOOTER_FILE: &str = "_Footer.md";
const ASSETS_DIR: &str = "assets";

pub struct LocalFolderStore {
    root: PathBuf,
    graph: PageGraph,
    sidebar_options: SidebarOptions,
    /// Non-fatal problems encountered while loading (e.g. an unreadable or
    /// non-UTF-8 file that was skipped). Surfaced to the UI, never fatal.
    load_diagnostics: Vec<Diagnostic>,
    /// Out-of-clone app state (journal, lock, drafts). `None` if it could not
    /// be resolved; the store still works, just without journalled recovery.
    appstate: Option<AppState>,
    /// Per-page-path fingerprint captured at the last load, for stale-write
    /// detection (external editor / concurrent terminal git).
    fingerprints: HashMap<String, Fingerprint>,
}

impl LocalFolderStore {
    /// Open a wiki folder and build the initial graph. Recovers any operation
    /// interrupted by a crash before loading (roll-forward/targeted-rollback,
    /// never a blanket working-tree reset).
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root: PathBuf = root.into();
        let root = root
            .canonicalize()
            .map_err(|_| StoreError::RootNotFound(root.display().to_string()))?;
        if !root.is_dir() {
            return Err(StoreError::RootNotFound(root.display().to_string()));
        }
        let appstate = AppState::for_wiki(&root).ok();
        let mut store = LocalFolderStore {
            root,
            graph: PageGraph::build(Vec::new()),
            sidebar_options: SidebarOptions::default(),
            load_diagnostics: Vec::new(),
            appstate,
            fingerprints: HashMap::new(),
        };
        // Complete or roll back an operation interrupted by a crash, BEFORE the
        // first load, so the graph is built from a consistent tree.
        store.recover_interrupted_move()?;
        store.reload()?;
        Ok(store)
    }

    /// The canonical store root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Out-of-clone app state (drafts dir, lock path, …), if resolved.
    pub fn appstate(&self) -> Option<&AppState> {
        self.appstate.as_ref()
    }

    /// Non-fatal diagnostics from the last load (skipped/unreadable files).
    pub fn load_diagnostics(&self) -> &[Diagnostic] {
        &self.load_diagnostics
    }

    /// Recover a subtree move interrupted by a crash (called on open, before
    /// the first load). Content-safe by construction:
    /// * all new files present → roll forward: delete each old file **only if
    ///   it is unchanged** since the operation began (matches the journalled
    ///   fingerprint); a changed old file is a post-crash "wiki without the
    ///   app" edit and is kept, not destroyed. Then finish the inbound-link
    ///   rewrites.
    /// * some new files missing → roll back: remove the partial new files (the
    ///   old files are all intact) and heal any links already rewritten to the
    ///   new stems back to the old ones.
    ///
    /// Recovery only ever touches the operation's own recorded files and the
    /// links referencing them — never a working-tree reset.
    fn recover_interrupted_move(&self) -> Result<()> {
        let Some(app) = &self.appstate else {
            return Ok(());
        };
        let jp = app.journal_path();
        let Some(j) = MoveJournal::read(&jp)
            .map_err(|e| StoreError::io("reading the operation journal", e))?
        else {
            return Ok(());
        };

        let all_new_present = j
            .entries
            .iter()
            .all(|e| self.root.join(&e.new_path).exists());
        let mut forward: HashMap<String, String> = HashMap::new();
        let mut reverse: HashMap<String, String> = HashMap::new();
        for e in &j.entries {
            forward.insert(stem(&e.old_path), stem(&e.new_path));
            reverse.insert(stem(&e.new_path), stem(&e.old_path));
        }

        if all_new_present {
            let new_paths: HashSet<&str> = j.entries.iter().map(|e| e.new_path.as_str()).collect();
            for e in &j.entries {
                if new_paths.contains(e.old_path.as_str()) {
                    continue;
                }
                let old_abs = self.root.join(&e.old_path);
                if let Some((mt, len)) = fingerprint_of(&old_abs) {
                    if mt == e.old_mtime && len == e.old_len {
                        let _ = fs::remove_file(&old_abs); // unchanged stale copy
                    }
                    // else: edited after the crash — keep it (duplicate-id surfaces).
                }
            }
            self.rewrite_folder_links(&forward)?;
        } else {
            for e in &j.entries {
                let reused_as_old = j.entries.iter().any(|o| o.old_path == e.new_path);
                if !reused_as_old && self.root.join(&e.new_path).exists() {
                    let _ = fs::remove_file(self.root.join(&e.new_path));
                }
            }
            self.rewrite_folder_links(&reverse)?;
        }

        MoveJournal::clear(&jp).map_err(|e| StoreError::io("clearing the operation journal", e))?;
        Ok(())
    }

    /// Rewrite stem references across every page file (used by recovery to
    /// complete or undo the inbound-link rewrites). Idempotent.
    fn rewrite_folder_links(&self, map: &HashMap<String, String>) -> Result<()> {
        if map.is_empty() {
            return Ok(());
        }
        let entries = fs::read_dir(&self.root)
            .map_err(|e| StoreError::io("listing the wiki folder for link repair", e))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| StoreError::io("listing the wiki folder for link repair", e))?;
            if entry.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
                continue;
            }
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !name.ends_with(".md") || name == SIDEBAR_FILE || name == FOOTER_FILE {
                continue;
            }
            let Ok(source) = fs::read_to_string(&path) else {
                continue;
            };
            let rewritten = rewrite_links(&source, map);
            if rewritten != source {
                self.safe_write(&name, rewritten.as_bytes())?;
            }
        }
        Ok(())
    }

    /// Refuse to write/delete a file that changed on disk since it was loaded.
    /// A path with no recorded fingerprint (e.g. a brand-new page) is allowed.
    pub(crate) fn check_not_stale(&self, relpath: &str) -> Result<()> {
        if let Some(stored) = self.fingerprints.get(relpath) {
            let current = fingerprint_of(&self.root.join(relpath));
            if current.as_ref() != Some(stored) {
                return Err(StoreError::StaleWrite {
                    path: relpath.to_string(),
                });
            }
        }
        Ok(())
    }

    /// Validate a prospective parent: it must exist and be *managed* (have
    /// metadata), because an unmanaged page's id is its filename — a volatile
    /// value that would break every child the moment the parent is renamed.
    fn check_parent(&self, parent_id: Option<&str>) -> Result<()> {
        if let Some(parent) = parent_id {
            let page = self
                .graph
                .get(parent)
                .ok_or_else(|| StoreError::ParentNotFound(parent.to_string()))?;
            if page.metadata.is_none() {
                return Err(StoreError::UnmanagedParent(parent.to_string()));
            }
        }
        Ok(())
    }

    /// True if a mutation on `id` is unsafe because two files share that id.
    fn ensure_unambiguous(&self, id: &str) -> Result<()> {
        let ambiguous = self
            .graph
            .diagnostics()
            .iter()
            .any(|d| d.code == "graph.duplicate-id" && d.page.as_deref() == Some(id));
        if ambiguous {
            return Err(StoreError::AmbiguousId(id.to_string()));
        }
        Ok(())
    }

    /// True if some existing top-level entry matches `name` case-insensitively.
    /// Excludes `except` (a page's own current filename) so a rename-in-place
    /// does not collide with itself.
    pub(crate) fn filename_taken_ci(&self, name: &str, except: Option<&str>) -> bool {
        let lower = name.to_lowercase();
        let Ok(entries) = fs::read_dir(&self.root) else {
            return self.root.join(name).exists();
        };
        for entry in entries.flatten() {
            if let Some(existing) = entry.file_name().to_str() {
                if Some(existing) == except {
                    continue;
                }
                if existing.to_lowercase() == lower {
                    return true;
                }
            }
        }
        false
    }

    /// Resolve a validated, root-relative file path. The single gate through
    /// which every write goes; guarantees the result stays under the root.
    fn resolve(&self, relative: &str) -> Result<PathBuf> {
        for component in relative.split(['/', '\\']) {
            validate_component(component).map_err(|_| StoreError::InvalidName {
                name: relative.to_string(),
                reason: "invalid path component".to_string(),
            })?;
        }
        let joined = self.root.join(relative);
        // Belt and braces: the parent that exists must still be under root.
        let mut probe = joined.clone();
        while !probe.exists() {
            match probe.parent() {
                Some(p) => probe = p.to_path_buf(),
                None => break,
            }
        }
        let canonical = probe
            .canonicalize()
            .map_err(|e| StoreError::io(format!("resolving {relative:?}"), e))?;
        if !canonical.starts_with(&self.root) {
            return Err(StoreError::InvalidName {
                name: relative.to_string(),
                reason: "escapes the wiki root".to_string(),
            });
        }
        Ok(joined)
    }

    /// Atomic write: temp file in the same directory, then rename over.
    ///
    /// The temp file is opened with `create_new` (O_CREAT|O_EXCL), which
    /// refuses to follow a pre-existing entry — including a dangling symlink
    /// planted at the temp path by hostile repo content. Any such leftover is
    /// removed (the symlink itself, never its target) and creation retried
    /// once. The final `rename` replaces the target *entry*, so a symlink at
    /// the target is replaced, not followed.
    pub(crate) fn safe_write(&self, relative: &str, content: &[u8]) -> Result<()> {
        use std::io::Write;

        let target = self.resolve(relative)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| StoreError::io(format!("creating directory for {relative:?}"), e))?;
        }
        let tmp_name = format!(
            "{}.tmp-{}",
            target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            std::process::id()
        );
        let tmp = target.with_file_name(&tmp_name);

        let open = |p: &Path| fs::OpenOptions::new().write(true).create_new(true).open(p);
        let mut file = match open(&tmp) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Stale temp or planted symlink: remove the entry, retry once.
                fs::remove_file(&tmp).map_err(|e| {
                    StoreError::io(format!("clearing stale temp for {relative:?}"), e)
                })?;
                open(&tmp).map_err(|e| {
                    StoreError::io(format!("creating temp file for {relative:?}"), e)
                })?
            }
            Err(e) => {
                return Err(StoreError::io(
                    format!("creating temp file for {relative:?}"),
                    e,
                ))
            }
        };
        file.write_all(content)
            .map_err(|e| StoreError::io(format!("writing temp file for {relative:?}"), e))?;
        // Flush the file's contents to disk BEFORE the rename, so the "both
        // files, never neither" move guarantee holds across a power loss: the
        // renamed entry can never point at partially-written data.
        file.sync_all()
            .map_err(|e| StoreError::io(format!("syncing temp file for {relative:?}"), e))?;
        drop(file);
        fs::rename(&tmp, &target).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            StoreError::io(format!("renaming temp file into {relative:?}"), e)
        })?;
        // Best-effort: persist the rename itself by syncing the directory.
        // Unsupported on some platforms/filesystems — a failure here does not
        // undo a successful rename, so it is intentionally not fatal.
        if let Some(parent) = target.parent() {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }

    fn page(&self, id: &str) -> Result<&WikiPage> {
        self.graph
            .get(id)
            .ok_or_else(|| StoreError::PageNotFound(id.to_string()))
    }

    /// Titles of the ancestor chain (root-first) for filename generation.
    ///
    /// Root pages (parent: null) contribute **no** segment: `Home.md` sits
    /// beside `Teaching.md` in a GitHub wiki, so a page under Home is
    /// `Teaching--Course-A.md`, not `Home--Teaching--Course-A.md`. Provisional
    /// under ADR-0001; revisit with the live-spike evidence.
    fn ancestor_titles(&self, parent_id: Option<&str>) -> Result<Vec<String>> {
        let mut chain = Vec::new();
        let mut cursor = parent_id.map(|s| s.to_string());
        let mut hops = 0;
        while let Some(pid) = cursor {
            let parent = self
                .graph
                .get(&pid)
                .ok_or_else(|| StoreError::ParentNotFound(pid.clone()))?;
            if parent.parent_id().is_some() {
                chain.push(parent.title.clone());
            }
            cursor = parent.parent_id().map(|s| s.to_string());
            hops += 1;
            if hops > 64 {
                // Cycle in stored metadata; the graph flags it, we refuse here.
                return Err(StoreError::CycleDetected {
                    page: pid,
                    parent: parent_id.unwrap_or_default().to_string(),
                });
            }
        }
        chain.reverse();
        Ok(chain)
    }

    /// True if `candidate_ancestor` appears in the ancestry of `page_id`.
    fn is_ancestor(&self, page_id: &str, candidate_ancestor: &str) -> bool {
        let mut cursor = Some(page_id.to_string());
        let mut hops = 0;
        while let Some(pid) = cursor {
            if pid == candidate_ancestor {
                return true;
            }
            cursor = self
                .graph
                .get(&pid)
                .and_then(|p| p.parent_id())
                .map(|s| s.to_string());
            hops += 1;
            if hops > 64 {
                return true; // treat runaway ancestry as a cycle: refuse
            }
        }
        false
    }

    /// Choose a collision-free filename, falling back to an id suffix.
    ///
    /// Collision detection is **case-insensitive** (a wiki cloned onto Windows
    /// or macOS cannot hold `Plan.md` and `plan.md` at once, and GitHub link
    /// resolution would be ambiguous). `own_path` is the moving page's current
    /// filename, excluded from the check so a same-place rename or a reposition
    /// of a suffix-named page does not collide with itself.
    fn unique_filename(
        &self,
        ancestors: &[String],
        title: &str,
        id: &str,
        own_path: Option<&str>,
    ) -> Result<String> {
        let name = page_filename(ancestors, title)?;
        if !self.filename_taken_ci(&name, own_path) {
            return Ok(name);
        }
        let suffixed = with_id_suffix(&name, id);
        // The suffix embeds caller-supplied id characters: re-validate the
        // final name rather than trusting the pre-suffix validation.
        validate_component(&suffixed)?;
        if self.filename_taken_ci(&suffixed, own_path) {
            return Err(StoreError::InvalidName {
                name: suffixed,
                reason: "filename collision even with id suffix".to_string(),
            });
        }
        Ok(suffixed)
    }

    /// The moved page's id plus all descendant ids (pre-order), from the
    /// current graph. Subtree membership is by parent metadata, so a move does
    /// not change *which* pages are in the subtree — only their filenames.
    fn subtree_ids(&self, root_id: &str) -> Vec<String> {
        let mut out = vec![root_id.to_string()];
        let mut i = 0;
        while i < out.len() {
            let id = out[i].clone();
            for child in self.graph.children_of(&id) {
                out.push(child.id.clone());
            }
            i += 1;
        }
        out
    }

    /// Regenerate the sidebar, writing only when the content changed.
    fn write_sidebar_if_changed(&mut self) -> Result<bool> {
        let content = generate_sidebar(&self.graph, &self.sidebar_options);
        let existing = fs::read_to_string(self.root.join(SIDEBAR_FILE)).ok();
        if existing.as_deref() == Some(content.as_str()) {
            return Ok(false);
        }
        self.safe_write(SIDEBAR_FILE, content.as_bytes())?;
        Ok(true)
    }
}

impl LocalFolderStore {
    /// Plan a move without touching the wiki folder.
    ///
    /// Runs every decision [`WikiStore::move_page`] makes — validation, the
    /// new filename of every page in the moved subtree, the inbound-link
    /// rewrites elsewhere, the stale checks against the files it would
    /// overwrite or delete — and returns them as a [`MovePlan`]. It reads the
    /// graph, one directory listing and file metadata; it writes nothing, so
    /// it is safe to call as a preview. A refusal here (cycle, unmanaged
    /// page, stale file, filename collision) is the refusal the move would
    /// give.
    pub fn plan_move(&self, input: &MovePageInput) -> Result<MovePlan> {
        self.ensure_unambiguous(&input.id)?;
        let page = self.page(&input.id)?;
        if page.metadata.is_none() {
            return Err(StoreError::UnmanagedPage(input.id.clone()));
        }

        self.check_parent(input.new_parent_id.as_deref())?;
        if let Some(parent) = &input.new_parent_id {
            if parent == &input.id || self.is_ancestor(parent, &input.id) {
                return Err(StoreError::CycleDetected {
                    page: input.id.clone(),
                    parent: parent.clone(),
                });
            }
        }

        // Intended structure = current parents, with the moved page re-parented.
        let mut parent_of: HashMap<String, Option<String>> = HashMap::new();
        let mut title_of: HashMap<String, String> = HashMap::new();
        for p in self.graph.pages() {
            parent_of.insert(p.id.clone(), p.parent_id().map(|s| s.to_string()));
            title_of.insert(p.id.clone(), p.title.clone());
        }
        parent_of.insert(input.id.clone(), input.new_parent_id.clone());

        // Affected = the moved page + all descendants (subtree membership is
        // unchanged by the move; only filenames of the subtree change, and only
        // the moved page's parent metadata changes).
        let affected = self.subtree_ids(&input.id);
        let affected_set: HashSet<&str> = affected.iter().map(String::as_str).collect();

        let mut old_path_of: HashMap<String, String> = HashMap::new();
        for id in &affected {
            old_path_of.insert(id.clone(), self.graph.get(id).unwrap().path.clone());
        }

        // ALL filenames currently on disk (case-insensitive). read_dir failure
        // is fatal here — proceeding with an empty set would disable collision
        // detection and let a recomputed name overwrite an unrelated page.
        let mut on_disk: HashSet<String> = HashSet::new();
        for e in fs::read_dir(&self.root)
            .map_err(|e| StoreError::io("listing the wiki folder for the move", e))?
        {
            let e = e.map_err(|e| StoreError::io("listing the wiki folder for the move", e))?;
            if let Some(name) = e.file_name().to_str() {
                on_disk.insert(name.to_lowercase());
            }
        }

        // Assign new filenames deterministically (sorted by id). A page may
        // reuse ONLY its own current filename; it can never take another page's
        // (a name stays "taken" even after its owner is reassigned). This keeps
        // subtree names stable, so siblings never rotate names — which is what
        // caused link double-rewrites and a crash-window that could lose a
        // page's only copy.
        let mut ordered = affected.clone();
        ordered.sort();
        let mut new_path_of: HashMap<String, String> = HashMap::new();
        let mut assigned: HashSet<String> = HashSet::new();
        for id in &ordered {
            let own_old = old_path_of[id].to_lowercase();
            let taken = |name_lc: &str| {
                (on_disk.contains(name_lc) && name_lc != own_old) || assigned.contains(name_lc)
            };
            let ancestors = intended_ancestor_titles(id, &parent_of, &title_of);
            let base = page_filename(&ancestors, &title_of[id])?;
            let name = if taken(&base.to_lowercase()) {
                let suffixed = with_id_suffix(&base, id);
                validate_component(&suffixed)?;
                if taken(&suffixed.to_lowercase()) {
                    return Err(StoreError::InvalidName {
                        name: suffixed,
                        reason: "filename collision during subtree move".to_string(),
                    });
                }
                suffixed
            } else {
                base
            };
            assigned.insert(name.to_lowercase());
            new_path_of.insert(id.clone(), name);
        }

        // old stem -> new stem for every page whose filename actually changes.
        // A map (not a chained replace list): each link target is rewritten by
        // exactly one lookup, so no rename can chain into another.
        let rename_map: HashMap<String, String> = affected
            .iter()
            .filter(|id| old_path_of[*id] != new_path_of[*id])
            .map(|id| (stem(&old_path_of[id]), stem(&new_path_of[id])))
            .collect();

        // Stage every file write; `apply_move` writes them (new files first).
        let mut writes: Vec<(String, Vec<u8>)> = Vec::new();

        for id in &affected {
            let page = self.graph.get(id).unwrap();
            let meta = if id == &input.id {
                let mut m = page.metadata.clone().unwrap();
                m.parent_id = input.new_parent_id.clone();
                m.position = input.new_position;
                m
            } else {
                page.metadata.clone().unwrap()
            };
            let body = rewrite_links(&page.body, &rename_map);
            let source = serialize_source(Some(&meta), &body);
            writes.push((new_path_of[id].clone(), source.into_bytes()));
        }

        // Unaffected pages that link to a renamed page: rewrite in place.
        let mut link_rewrites: Vec<PlannedRewrite> = Vec::new();
        for page in self.graph.pages() {
            if affected_set.contains(page.id.as_str()) {
                continue;
            }
            let rewritten = rewrite_links(&page.source, &rename_map);
            if rewritten != page.source {
                link_rewrites.push(PlannedRewrite {
                    id: page.id.clone(),
                    title: page.title.clone(),
                    path: page.path.clone(),
                });
                writes.push((page.path.clone(), rewritten.into_bytes()));
            }
        }

        // Old files to delete: affected paths that changed and are not reused
        // as some page's new path (so a just-written file is never removed).
        let new_paths: HashSet<&str> = new_path_of.values().map(String::as_str).collect();
        let deletes: Vec<String> = affected
            .iter()
            .filter(|id| old_path_of[*id] != new_path_of[*id])
            .map(|id| old_path_of[id].clone())
            .filter(|old| !new_paths.contains(old.as_str()))
            .collect();

        // Fail fast if any file we would overwrite or delete changed on disk
        // since load (external editor / concurrent terminal git). Done BEFORE
        // any mutation, so a stale file aborts with nothing written.
        for (path, _) in &writes {
            self.check_not_stale(path)?;
        }
        for old in &deletes {
            self.check_not_stale(old)?;
        }

        // The rename set the journal records before any write, so a crash is
        // recoverable. Each entry carries the old file's current fingerprint,
        // so recovery can distinguish a stale leftover from a post-crash user
        // edit and never deletes the latter. (Affected old files were just
        // stale-checked via `deletes`, so these fingerprints are current.)
        let mut renames: Vec<PlannedRename> = Vec::new();
        let mut journal: Vec<RenameEntry> = Vec::new();
        for id in &affected {
            if old_path_of[id] == new_path_of[id] {
                continue;
            }
            let old_path = old_path_of[id].clone();
            let (old_mtime, old_len) = self
                .fingerprints
                .get(&old_path)
                .copied()
                .or_else(|| fingerprint_of(&self.root.join(&old_path)))
                .unwrap_or((0, 0));
            renames.push(PlannedRename {
                id: id.clone(),
                title: title_of[id].clone(),
                old_path: old_path.clone(),
                new_path: new_path_of[id].clone(),
            });
            journal.push(RenameEntry {
                old_path,
                new_path: new_path_of[id].clone(),
                old_mtime,
                old_len,
            });
        }

        Ok(MovePlan {
            id: input.id.clone(),
            new_parent_id: input.new_parent_id.clone(),
            new_position: input.new_position,
            renames,
            link_rewrites,
            writes,
            deletes,
            journal,
        })
    }

    /// Execute a plan: journal, write every new file, delete the old ones,
    /// retire the journal, reload, regenerate the sidebar. The only mutating
    /// half of a move; never called with a plan from another store state
    /// (`move_page` plans and applies in one call).
    fn apply_move(&mut self, plan: MovePlan) -> Result<()> {
        let journal_path = self.appstate.as_ref().map(|a| a.journal_path());
        if let Some(jp) = &journal_path {
            if !plan.journal.is_empty() {
                MoveJournal {
                    entries: plan.journal,
                }
                .write(jp)
                .map_err(|e| StoreError::io("writing the move journal", e))?;
            }
        }

        // Apply: all writes (new content) first, then deletes.
        for (path, bytes) in &plan.writes {
            self.safe_write(path, bytes)?;
        }
        for old in &plan.deletes {
            let abs = self.resolve(old)?;
            fs::remove_file(&abs)
                .map_err(|e| StoreError::io(format!("removing old file {old:?}"), e))?;
        }

        // Operation complete — retire the journal.
        if let Some(jp) = &journal_path {
            let _ = MoveJournal::clear(jp);
        }

        self.reload()?;
        self.write_sidebar_if_changed()?;
        Ok(())
    }

    /// The one write path behind both body-updating store methods.
    ///
    /// `tags: None` leaves the page's existing tag list untouched, which is
    /// what makes [`WikiStore::update_page`]'s byte-stable-metadata guarantee
    /// true; `Some(t)` replaces it. Everything else — the stale guard, the
    /// atomic write, the reload and the conditional sidebar rewrite — is
    /// identical either way, so the two entry points cannot drift apart.
    fn write_body(&mut self, id: &str, new_body: &str, tags: Option<&[String]>) -> Result<()> {
        self.ensure_unambiguous(id)?;
        let page = self.page(id)?;
        let path = page.path.clone();
        self.check_not_stale(&path)?;
        let mut meta = page.metadata.clone();
        if let Some(tags) = tags {
            match &mut meta {
                Some(m) => m.tags = tags.to_vec(),
                // No metadata block, so nowhere to put a tag list. Refusing is
                // the honest answer: minting a block here would silently take
                // ownership of a page the user has not asked us to manage.
                None => return Err(StoreError::UnmanagedPage(id.to_string())),
            }
        }
        let source = serialize_source(meta.as_ref(), new_body);
        self.safe_write(&path, source.as_bytes())?;
        self.reload()?;
        // Title may have changed with the body's H1 → sidebar may change.
        self.write_sidebar_if_changed()?;
        Ok(())
    }
}

impl WikiStore for LocalFolderStore {
    fn reload(&mut self) -> Result<()> {
        let mut load_diagnostics = Vec::new();

        // Collect eligible page filenames, then sort: read_dir order is
        // OS-dependent, and the graph's tie-breaking must be deterministic
        // (so a crash-mid-move duplicate-id state resolves the same way every
        // load).
        let read =
            fs::read_dir(&self.root).map_err(|e| StoreError::io("listing the wiki folder", e))?;
        let mut names: Vec<String> = Vec::new();
        for entry in read {
            let entry = entry.map_err(|e| StoreError::io("listing the wiki folder", e))?;
            // Symlinks are never managed content: `is_file()` follows links
            // (so a link to an outside file would be silently ingested) and
            // dangling links would otherwise linger invisibly.
            let file_type = entry
                .file_type()
                .map_err(|e| StoreError::io("inspecting a wiki folder entry", e))?;
            if file_type.is_symlink() || !entry.path().is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !name.ends_with(".md") || name == SIDEBAR_FILE || name == FOOTER_FILE {
                continue;
            }
            names.push(name);
        }
        names.sort();

        let mut pages = Vec::with_capacity(names.len());
        let mut fingerprints = HashMap::with_capacity(names.len());
        for name in names {
            match fs::read_to_string(self.root.join(&name)) {
                Ok(source) => {
                    if let Some(fp) = fingerprint_of(&self.root.join(&name)) {
                        fingerprints.insert(name.clone(), fp);
                    }
                    pages.push(WikiPage::parse(name, source));
                }
                // A single unreadable/non-UTF-8 file must not make the whole
                // wiki unopenable — skip it with a diagnostic (non-negotiable
                // "malformed input degrades, never crashes").
                Err(e) => load_diagnostics.push(
                    Diagnostic::warning(
                        "store.unreadable-file",
                        format!("Skipped {name:?}: {e}. Fix or remove the file to include it."),
                    )
                    .with_page(name),
                ),
            }
        }
        self.graph = PageGraph::build(pages);
        self.load_diagnostics = load_diagnostics;
        self.fingerprints = fingerprints;
        Ok(())
    }

    fn graph(&self) -> &PageGraph {
        &self.graph
    }

    fn list_pages(&self) -> Vec<PageSummary> {
        self.graph
            .walk()
            .into_iter()
            .map(|(_, p)| PageSummary {
                id: p.id.clone(),
                title: p.title.clone(),
                path: p.path.clone(),
                archived: p.is_archived(),
            })
            .collect()
    }

    fn read_page(&self, id: &str) -> Result<&WikiPage> {
        self.page(id)
    }

    fn create_page(&mut self, input: CreatePageInput) -> Result<String> {
        // Ids flow into filenames, attachment directories and metadata:
        // reject anything but BerryWiki's own id alphabet up front.
        crate::paths::validate_page_id(&input.id)?;
        // Tags must not be able to corrupt the metadata block, and must still
        // mean the same thing after a save and reload. One rule, shared with
        // `update_page_with_tags`, so create and edit cannot disagree about
        // what a valid tag is.
        for tag in &input.tags {
            validate_tag(tag)?;
        }
        if self.graph.get(&input.id).is_some() {
            return Err(StoreError::DuplicateId(input.id));
        }
        self.check_parent(input.parent_id.as_deref())?;

        let ancestors = self.ancestor_titles(input.parent_id.as_deref())?;
        let filename = self.unique_filename(&ancestors, &input.title, &input.id, None)?;

        let mut meta = PageMetadata::new(input.id.clone());
        meta.parent_id = input.parent_id.clone();
        meta.position = input.position;
        meta.kind = input.kind.clone();
        meta.tags = input.tags.clone();
        meta.extra = input.extra.clone();

        // Prepend the title only when the body does not already open with an
        // H1. A leading `##`/`###` is NOT a title, so we must still prepend —
        // testing for a bare `#` would drop the caller's title.
        let body = if body_has_leading_h1(&input.body) {
            input.body.clone()
        } else if input.body.trim().is_empty() {
            format!("# {}\n", input.title)
        } else {
            format!("# {}\n\n{}", input.title, input.body)
        };
        let source = serialize_source(Some(&meta), &body);

        self.safe_write(&filename, source.as_bytes())?;
        self.reload()?;
        self.write_sidebar_if_changed()?;
        Ok(input.id)
    }

    fn update_page(&mut self, id: &str, new_body: &str) -> Result<()> {
        self.write_body(id, new_body, None)
    }

    fn update_page_with_tags(&mut self, id: &str, new_body: &str, tags: &[String]) -> Result<()> {
        // Validate every tag BEFORE touching the file: a rejected tag must
        // leave the page exactly as it was, body included.
        for tag in tags {
            validate_tag(tag)?;
        }
        self.write_body(id, new_body, Some(tags))
    }

    /// Re-parent/reposition a page. Because filenames encode the ancestry path
    /// (ADR-0001), moving a **non-leaf** page renames every descendant too;
    /// this is a single transactional operation that recomputes the whole
    /// affected subtree's filenames, rewrites inbound links across the wiki,
    /// writes-then-deletes (a crash leaves both files, never neither), and
    /// regenerates the sidebar.
    ///
    /// Exactly [`LocalFolderStore::plan_move`] followed by `apply_move`, so
    /// a dry run and the real move can never disagree.
    fn move_page(&mut self, input: MovePageInput) -> Result<()> {
        let plan = self.plan_move(&input)?;
        self.apply_move(plan)
    }

    fn delete_page(&mut self, id: &str) -> Result<()> {
        self.ensure_unambiguous(id)?;
        let page = self.page(id)?;
        let path = page.path.clone();
        let children = self.graph.children_of(id);
        if !children.is_empty() {
            return Err(StoreError::HasChildren {
                page: id.to_string(),
                child_count: children.len(),
            });
        }
        self.check_not_stale(&path)?;
        let abs = self.resolve(&path)?;
        fs::remove_file(&abs)
            .map_err(|e| StoreError::io(format!("deleting page file {path:?}"), e))?;
        self.reload()?;
        self.write_sidebar_if_changed()?;
        Ok(())
    }

    fn add_attachment(
        &mut self,
        page_id: &str,
        filename: &str,
        bytes: &[u8],
    ) -> Result<Attachment> {
        self.ensure_unambiguous(page_id)?;
        let page = self.page(page_id)?; // page must exist…
        if page.metadata.is_none() {
            // …and be managed: an unmanaged page's id is its filename, so an
            // assets/<id>/ directory keyed on it would break the instant the
            // page is renamed. Require a stable id first.
            return Err(StoreError::UnmanagedParent(page_id.to_string()));
        }
        validate_component(filename)?;
        // Attachment directories are keyed by page id (stable across renames).
        // Page ids come from metadata; validate them as a path component too.
        validate_component(page_id).map_err(|_| StoreError::InvalidName {
            name: page_id.to_string(),
            reason: "page id is not usable as a directory name".to_string(),
        })?;
        let relative = format!("{ASSETS_DIR}/{page_id}/{filename}");
        let abs = self.root.join(&relative);
        if abs.exists() {
            return Err(StoreError::DuplicateAttachment {
                page: page_id.to_string(),
                filename: filename.to_string(),
            });
        }
        self.safe_write(&relative, bytes)?;
        Ok(Attachment {
            page_id: page_id.to_string(),
            filename: filename.to_string(),
            path: relative,
        })
    }

    fn attachments(&self, page_id: &str) -> Result<Vec<Attachment>> {
        validate_component(page_id).map_err(|_| StoreError::InvalidName {
            name: page_id.to_string(),
            reason: "page id is not usable as a directory name".to_string(),
        })?;
        let dir = self.root.join(ASSETS_DIR).join(page_id);
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            // No directory means no attachments. Every other I/O failure is
            // reported: silently returning an empty list would render a page
            // that quietly claims to have lost its files.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(StoreError::io(
                    format!("listing attachments for {page_id:?}"),
                    e,
                ))
            }
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry
                .map_err(|e| StoreError::io(format!("reading attachment entry in {dir:?}"), e))?;
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let filename = entry.file_name().to_string_lossy().into_owned();
            // A name that would not have been accepted on the way in is not
            // served on the way out. This is the only defence against a file
            // planted directly in the clone by hand or by a pull.
            if validate_component(&filename).is_err() {
                continue;
            }
            out.push(Attachment {
                page_id: page_id.to_string(),
                filename: filename.clone(),
                path: format!("{ASSETS_DIR}/{page_id}/{filename}"),
            });
        }
        // Directory order is filesystem-dependent; the listing is sorted so a
        // rendered page is byte-deterministic.
        out.sort_by(|a, b| a.filename.cmp(&b.filename));
        Ok(out)
    }

    fn read_attachment(&self, page_id: &str, filename: &str) -> Result<Vec<u8>> {
        // Both halves are single components, checked with the same rule that
        // `add_attachment` applies on the way in. `resolve` alone is not
        // enough: it validates each `/`-separated component, so a filename of
        // `a/b.pdf` would pass it as two valid components and read a file that
        // BerryWiki could never have written. A name that would have been
        // refused on the way in is refused on the way out.
        for part in [page_id, filename] {
            validate_component(part).map_err(|_| StoreError::InvalidName {
                name: part.to_string(),
                reason: "not usable as an attachment path component".to_string(),
            })?;
        }
        // `resolve` then re-validates and proves containment under the root.
        let relative = format!("{ASSETS_DIR}/{page_id}/{filename}");
        let path = self.resolve(&relative)?;
        match fs::read(&path) {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(StoreError::AttachmentNotFound {
                    page: page_id.to_string(),
                    filename: filename.to_string(),
                })
            }
            Err(e) => Err(StoreError::io(
                format!("reading attachment {relative:?}"),
                e,
            )),
        }
    }
    fn regenerate_sidebar(&mut self) -> Result<bool> {
        self.write_sidebar_if_changed()
    }
}

/// A page's filename stem (path without the `.md` suffix).
fn stem(path: &str) -> String {
    path.strip_suffix(".md").unwrap_or(path).to_string()
}

/// Ancestor titles (root-first) for `id` under an *intended* parent map, using
/// the same rule as [`LocalFolderStore::ancestor_titles`]: root pages (parent
/// `None`) contribute no segment. Bounded so a cycle cannot loop forever.
fn intended_ancestor_titles(
    id: &str,
    parent_of: &HashMap<String, Option<String>>,
    title_of: &HashMap<String, String>,
) -> Vec<String> {
    let mut chain = Vec::new();
    let mut cursor = parent_of.get(id).cloned().flatten();
    let mut hops = 0;
    while let Some(pid) = cursor {
        let pid_parent = parent_of.get(&pid).cloned().flatten();
        // Skip root pages' titles (a page directly under a root has no prefix).
        if pid_parent.is_some() {
            if let Some(t) = title_of.get(&pid) {
                chain.push(t.clone());
            }
        }
        cursor = pid_parent;
        hops += 1;
        if hops > 64 {
            break;
        }
    }
    chain.reverse();
    chain
}

/// Rewrite inbound links that point at a renamed page's old filename stem to
/// its new stem, for both GitHub-native `[label](stem)` links and friendly
/// `[[stem]]` wiki links. Title-based `[[Title]]` links are untouched — titles
/// do not change on a move.
///
/// This is a single left-to-right pass that rewrites each link target by a
/// single map lookup, so:
/// * no rewrite can chain into another (a rename map, not sequential replaces);
/// * targets are matched exactly (after trimming whitespace and an optional
///   `.md`), matching what the link parser accepts — including
///   `[x]( stem )` / `[[ stem ]]` with surrounding whitespace — while a stem
///   that is a prefix of another can never match by accident.
fn rewrite_links(source: &str, rename: &HashMap<String, String>) -> String {
    if rename.is_empty() {
        return source.to_string();
    }
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while !rest.is_empty() {
        if let Some(inner_len) = rest.strip_prefix("[[").and_then(|r| r.find("]]")) {
            let inner = &rest[2..2 + inner_len];
            out.push_str("[[");
            out.push_str(&rewrite_wiki_target(inner, rename));
            out.push_str("]]");
            rest = &rest[2 + inner_len + 2..];
            continue;
        }
        if let Some(inner_len) = rest.strip_prefix("](").and_then(|r| r.find(')')) {
            let inner = &rest[2..2 + inner_len];
            out.push_str("](");
            out.push_str(&rewrite_md_target(inner, rename));
            out.push(')');
            rest = &rest[2 + inner_len + 1..];
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// Rewrite the inside of a `[[…]]` wiki link. Form: `Target[#anchor][|label]`.
fn rewrite_wiki_target(inner: &str, rename: &HashMap<String, String>) -> String {
    let (tpart, label) = match inner.split_once('|') {
        Some((t, l)) => (t, Some(l)),
        None => (inner, None),
    };
    let (target, anchor) = match tpart.split_once('#') {
        Some((t, a)) => (t, Some(a)),
        None => (tpart, None),
    };
    let key = target.trim();
    let key = key.strip_suffix(".md").unwrap_or(key);
    match rename.get(key) {
        Some(new) => {
            let mut s = new.clone();
            if let Some(a) = anchor {
                s.push('#');
                s.push_str(a);
            }
            if let Some(l) = label {
                s.push('|');
                s.push_str(l);
            }
            s
        }
        None => inner.to_string(),
    }
}

/// Rewrite the inside of a `](…)` Markdown link. Form:
/// `dest[#anchor][ "title"]`, with optional surrounding whitespace.
fn rewrite_md_target(inner: &str, rename: &HashMap<String, String>) -> String {
    let trimmed = inner.trim();
    // CommonMark separates the destination from an optional title by whitespace.
    let (dest, title) = match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
        None => (trimmed, ""),
    };
    let (target, anchor) = match dest.split_once('#') {
        Some((t, a)) => (t, Some(a)),
        None => (dest, None),
    };
    let key = target.strip_suffix(".md").unwrap_or(target);
    match rename.get(key) {
        Some(new) => {
            let mut s = new.clone();
            if let Some(a) = anchor {
                s.push('#');
                s.push_str(a);
            }
            s.push_str(title);
            s
        }
        None => inner.to_string(),
    }
}

/// True when the body's first non-empty line is a level-1 ATX heading (`# …`).
/// A `##`/`###` opener is deliberately *not* treated as a title.
fn body_has_leading_h1(body: &str) -> bool {
    match body.lines().find(|l| !l.trim().is_empty()) {
        Some(line) => {
            let t = line.trim_start();
            t.starts_with("# ") || t == "#"
        }
        None => false,
    }
}
