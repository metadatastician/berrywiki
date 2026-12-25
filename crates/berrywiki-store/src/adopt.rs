// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell
// SPDX-License-Identifier: MPL-2.0

//! Adopting a wiki BerryWiki did not create (ADR-0017).
//!
//! Adoption puts a metadata block in front of every page that has none, and
//! changes nothing else: no file is renamed, no file is deleted, and the bytes
//! of every page survive as the exact tail of the new file. That is a claim a
//! reader can check with `tail -c` and `cmp`, without trusting this module.
//!
//! The one file whose bytes adoption would otherwise lose is a hand-written
//! `_Sidebar.md`, because BerryWiki generates that name. Its bytes are kept as
//! an ordinary page, [`KEPT_SIDEBAR_FILE`], before the generated one replaces
//! it.
//!
//! Anything that could not be carried is a *refusal*, found before the first
//! write. All refusals are collected, so a person sees the whole list at once.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use berrywiki_core::{
    extract_links, generate_sidebar, parse_source, serialize_source, PageMetadata, Severity,
    SidebarOptions, WikiPage,
};

use crate::error::StoreError;
use crate::local::{LocalFolderStore, SIDEBAR_FILE};
use crate::paths::{validate_component, validate_page_id};
use crate::{Result, WikiStore};

/// Where the bytes of a hand-written `_Sidebar.md` are kept.
pub const KEPT_SIDEBAR_FILE: &str = "Original-Sidebar.md";

const ASSETS_DIR: &str = "assets";

/// Gap between sibling positions, so a page can be slotted in later without
/// renumbering its neighbours.
const POSITION_STEP: i64 = 10;

/// Extensions GitHub renders as wiki pages and BerryWiki does not read. `md`
/// is here too: the store reads only a lower-case `.md` in the top folder, so
/// a `Page.MD`, or a `.md` in a subfolder, is a page it would not see.
const PAGE_EXTENSIONS: &[&str] = &[
    "adoc",
    "asc",
    "asciidoc",
    "creole",
    "markdown",
    "md",
    "mdown",
    "mediawiki",
    "mkd",
    "mkdn",
    "org",
    "pod",
    "rdoc",
    "rest",
    "rst",
    "textile",
    "wiki",
];

/// One page that adoption would give a metadata block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptedPage {
    pub path: String,
    pub title: String,
    pub id: String,
    pub position: i64,
}

/// The dry run of an adoption: what [`LocalFolderStore::plan_adopt`] decided
/// without touching the folder.
#[derive(Debug, Clone)]
pub struct AdoptPlan {
    /// Pages that gain a block, in the order they will appear.
    pub pages: Vec<AdoptedPage>,
    /// Pages that already have a block. They are not touched.
    pub already_managed: usize,
    /// True when `_Sidebar.md` was written by hand and its bytes will be kept
    /// as [`KEPT_SIDEBAR_FILE`].
    pub keeps_sidebar: bool,
    /// Reasons this wiki cannot be adopted as it stands. Empty means it can.
    pub refusals: Vec<String>,
    /// `_Sidebar.md` as it was read, so a change since can be refused.
    sidebar_before: Option<Vec<u8>>,
    writes: Vec<PlannedWrite>,
}

#[derive(Debug, Clone)]
struct PlannedWrite {
    path: String,
    id: String,
    /// The bytes that must survive as the tail of the new file.
    original: String,
    adopted: String,
}

impl AdoptPlan {
    /// True when every page is managed already, so there is nothing to do.
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }
}

impl LocalFolderStore {
    /// Work out an adoption without writing anything.
    ///
    /// `mint` is given a filename and that file's bytes, and returns the page
    /// id: the store does not generate ids (see [`crate::CreatePageInput`]).
    ///
    /// New pages become roots. The order is `Home` first, then the order in
    /// which a hand-written sidebar links to them, then title order. No
    /// hierarchy is guessed, from filenames or from anything else.
    pub fn plan_adopt(&self, mint: &dyn Fn(&str, &[u8]) -> String) -> Result<AdoptPlan> {
        let mut refusals = Vec::new();
        find_unreadable_pages(self.root(), "", &mut refusals)?;
        for d in self.load_diagnostics() {
            refusals.push(d.message.clone());
        }
        for d in self.graph().diagnostics() {
            if d.severity == Severity::Error {
                refusals.push(format!("the wiki already has an error: {d}"));
            }
        }

        let mut unmanaged: Vec<&WikiPage> = Vec::new();
        let mut already_managed = 0usize;
        for page in self.graph().pages() {
            match &page.metadata {
                Some(m) if m.id.is_empty() => refusals.push(format!(
                    "{:?} has a metadata block with no id; give it one, or delete the block",
                    page.path
                )),
                Some(_) => already_managed += 1,
                None => {
                    if let Some(reason) = name_refusal(&page.path) {
                        refusals.push(format!("{:?} {reason}", page.path));
                    }
                    if let Some(reason) = content_refusal(&page.source) {
                        refusals.push(format!("{:?} {reason}", page.path));
                    }
                    unmanaged.push(page);
                }
            }
        }

        let sidebar_before = self.read_sidebar_bytes()?;
        let mut sidebar_text = None;
        if !unmanaged.is_empty() {
            match sidebar_before.clone().map(String::from_utf8) {
                Some(Ok(text)) => sidebar_text = Some(text),
                Some(Err(_)) => refusals.push(format!("{SIDEBAR_FILE:?} is not UTF-8")),
                None => {}
            }
        }
        // Hand-written means: not what BerryWiki would generate for the wiki
        // as it stands, and not blank. A sidebar BerryWiki generated for an
        // older state is kept too; one page too many is the safe mistake.
        let generated = generate_sidebar(self.graph(), &SidebarOptions::default());
        let kept_sidebar = sidebar_text
            .as_deref()
            .filter(|t| !t.trim().is_empty() && *t != generated);
        if let Some(text) = kept_sidebar {
            if let Some(reason) = content_refusal(text) {
                refusals.push(format!("{SIDEBAR_FILE:?} {reason}"));
            }
            if self.filename_taken_ci(KEPT_SIDEBAR_FILE, None) {
                refusals.push(format!(
                    "{SIDEBAR_FILE:?} was written by hand and would be kept as \
                     {KEPT_SIDEBAR_FILE:?}, but a file of that name already exists"
                ));
            }
        }

        let ranks = sidebar_ranks(kept_sidebar.unwrap_or_default());
        unmanaged.sort_by_key(|p| {
            (
                !p.path.eq_ignore_ascii_case("Home.md"),
                ranks
                    .get(&link_key(p.wiki_link_target()))
                    .copied()
                    .unwrap_or(usize::MAX),
                p.title.to_lowercase(),
                p.path.clone(),
            )
        });

        let mut position = self
            .graph()
            .roots()
            .iter()
            .filter(|p| p.metadata.is_some())
            .map(|p| p.position())
            .max()
            .unwrap_or(0);
        let mut pages = Vec::new();
        let mut writes = Vec::new();
        let sources = unmanaged
            .iter()
            .map(|p| (p.path.as_str(), p.source.as_str()))
            .chain(kept_sidebar.map(|text| (KEPT_SIDEBAR_FILE, text)));
        for (path, original) in sources {
            position = position.saturating_add(POSITION_STEP);
            let id = mint(path, original.as_bytes());
            validate_page_id(&id)?;
            let taken = self.graph().get(&id).is_some();
            if taken || writes.iter().any(|w: &PlannedWrite| w.id == id) {
                return Err(StoreError::DuplicateId(id));
            }
            let mut meta = PageMetadata::new(id.clone());
            meta.position = position;
            let adopted = serialize_source(Some(&meta), original);
            // Prove the round trip on the exact text before promising it.
            let back = parse_source(&adopted);
            if back.body != original || back.metadata.as_ref() != Some(&meta) {
                refusals.push(format!(
                    "{path:?} would not read back unchanged with a metadata block"
                ));
            }
            pages.push(AdoptedPage {
                path: path.to_string(),
                title: WikiPage::parse(path, original).title,
                id: id.clone(),
                position,
            });
            writes.push(PlannedWrite {
                path: path.to_string(),
                id,
                original: original.to_string(),
                adopted,
            });
        }

        Ok(AdoptPlan {
            pages,
            already_managed,
            keeps_sidebar: kept_sidebar.is_some(),
            refusals,
            sidebar_before,
            writes,
        })
    }

    /// Carry out a plan made by [`LocalFolderStore::plan_adopt`] on this store.
    ///
    /// Refuses, before writing, a plan with refusals and any file that changed
    /// since the plan was made. The kept sidebar is written before the
    /// generated one replaces it, and every page is read back from disk and
    /// compared before this returns.
    pub fn apply_adopt(&mut self, plan: &AdoptPlan) -> Result<()> {
        if let Some(first) = plan.refusals.first() {
            return Err(StoreError::CannotAdopt(first.clone()));
        }
        if plan.is_empty() {
            return Ok(());
        }
        for w in &plan.writes {
            if w.path == KEPT_SIDEBAR_FILE && plan.keeps_sidebar {
                if self.filename_taken_ci(KEPT_SIDEBAR_FILE, None) {
                    return Err(StoreError::StaleWrite {
                        path: w.path.clone(),
                    });
                }
            } else {
                self.check_not_stale(&w.path)?;
            }
        }
        if self.read_sidebar_bytes()? != plan.sidebar_before {
            return Err(StoreError::StaleWrite {
                path: SIDEBAR_FILE.to_string(),
            });
        }

        for w in &plan.writes {
            self.safe_write(&w.path, w.adopted.as_bytes())?;
        }
        for w in &plan.writes {
            let on_disk = fs::read(self.root().join(&w.path))
                .map_err(|e| StoreError::io(format!("reading back {:?}", w.path), e))?;
            if !on_disk.ends_with(w.original.as_bytes()) || on_disk != w.adopted.as_bytes() {
                return Err(StoreError::CannotAdopt(format!(
                    "{:?} did not read back as it was written",
                    w.path
                )));
            }
        }
        self.reload()?;
        self.regenerate_sidebar()?;
        Ok(())
    }

    fn read_sidebar_bytes(&self) -> Result<Option<Vec<u8>>> {
        match fs::read(self.root().join(SIDEBAR_FILE)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(StoreError::io("reading _Sidebar.md", e)),
        }
    }
}

/// Name every page GitHub would show that this store does not read. Left
/// alone, each would vanish from the generated sidebar without a word.
fn find_unreadable_pages(dir: &Path, prefix: &str, refusals: &mut Vec<String>) -> Result<()> {
    let ctx = "looking for pages BerryWiki cannot read";
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| StoreError::io(ctx, e))? {
        entries.push(entry.map_err(|e| StoreError::io(ctx, e))?);
    }
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || (prefix.is_empty() && name == ASSETS_DIR) {
            continue;
        }
        let shown = format!("{prefix}{name}");
        let kind = entry.file_type().map_err(|e| StoreError::io(ctx, e))?;
        if kind.is_dir() {
            find_unreadable_pages(&entry.path(), &format!("{shown}/"), refusals)?;
            continue;
        }
        let extension = Path::new(&name)
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or_default()
            .to_lowercase();
        if !PAGE_EXTENSIONS.contains(&extension.as_str()) {
            continue;
        }
        let reason = if kind.is_symlink() {
            "is a symbolic link; BerryWiki does not follow links"
        } else if !prefix.is_empty() {
            "is in a subfolder; BerryWiki reads only the top folder"
        } else if entry.file_name().to_str().is_none() {
            "has a name that is not UTF-8"
        } else if !name.ends_with(".md") {
            "is not a .md file; BerryWiki reads only Markdown pages"
        } else {
            continue;
        };
        refusals.push(format!("{shown:?} {reason}"));
    }
    Ok(())
}

/// Why a page of this name cannot be adopted, if it cannot.
fn name_refusal(path: &str) -> Option<String> {
    if path.starts_with('_') {
        return Some("starts with an underscore, which wikis keep for special files".into());
    }
    if let Err(e) = validate_component(path) {
        return Some(match e {
            StoreError::InvalidName { reason, .. } => format!("has an unusable name: {reason}"),
            other => format!("has an unusable name: {other}"),
        });
    }
    // The generated sidebar writes `[Title](stem)` with the stem as it is, so
    // a stem that ends or alters a Markdown link destination gives a dead link.
    let stem = path.strip_suffix(".md").unwrap_or(path);
    stem.chars()
        .find(|c| !c.is_alphanumeric() && !"-_.,+'!&=@~".contains(*c))
        .map(|c| format!("has {c:?} in its name, which the generated sidebar cannot link to"))
}

/// Why text of this shape cannot have a block put in front, if it cannot.
fn content_refusal(source: &str) -> Option<&'static str> {
    if source.starts_with('\u{feff}') {
        return Some("starts with a byte-order mark, which would end up in the middle of the file");
    }
    if source.lines().next().map(str::trim_end) == Some("---") {
        return Some(
            "starts with `---` front matter, which GitHub would show differently after a block",
        );
    }
    if parse_source(source)
        .diagnostics
        .iter()
        .any(|d| d.code == "metadata.unterminated")
    {
        return Some("has a BerryWiki metadata block that is never closed");
    }
    None
}

/// GitHub treats spaces and hyphens in a page name alike, and ignores case.
fn link_key(target: &str) -> String {
    target.trim().replace(' ', "-").to_lowercase()
}

/// Page name to the place of its first link in a hand-written sidebar.
fn sidebar_ranks(sidebar: &str) -> HashMap<String, usize> {
    let mut ranks = HashMap::new();
    for (i, link) in extract_links(sidebar).iter().enumerate() {
        ranks.entry(link_key(&link.target_text)).or_insert(i);
    }
    ranks
}
