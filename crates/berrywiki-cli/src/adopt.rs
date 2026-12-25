// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell
// SPDX-License-Identifier: MPL-2.0

//! `berrywiki adopt <wiki>`: bring a wiki BerryWiki did not create under
//! management, without losing a byte of it (ADR-0017).
//!
//! The rules live in [`berrywiki_store::adopt`]. This half adds what the store
//! cannot know: where ids come from, that the result is one git commit, and
//! that a dry run is the default because an adoption touches every page.
//!
//! An id is derived from the page's filename and its exact bytes, so a dry run
//! names the ids the real run will use, and undoing an adoption and doing it
//! again gives the same ones.

use std::io::{self, Write};
use std::path::Path;

use berrywiki_import::{marker, sha256_hex};
use berrywiki_store::{LocalFolderStore, KEPT_SIDEBAR_FILE, SIDEBAR_FILE};

use crate::{first_path, has_flag, writer_lock, WriterLock};

const USAGE: &str = "usage: berrywiki adopt <wiki-folder> [--apply]";

fn page_id(path: &str, bytes: &[u8]) -> String {
    marker::page_id(&format!("adopt:{path}:{}", sha256_hex(bytes)))
}

pub(crate) fn cmd_adopt(rest: &[String], out: &mut dyn Write) -> io::Result<i32> {
    let Some(path) = first_path(rest) else {
        writeln!(out, "{USAGE}")?;
        return Ok(2);
    };
    // A mistyped `--aply` must not pass for a dry run that found no problem.
    if let Some(unknown) = rest.iter().find(|a| a.starts_with("--") && *a != "--apply") {
        writeln!(out, "error: unknown option {unknown}\n{USAGE}")?;
        return Ok(2);
    }
    let apply = has_flag(rest, "--apply");

    let store = match LocalFolderStore::open(path) {
        Ok(s) => s,
        Err(e) => {
            writeln!(out, "error: {e}")?;
            return Ok(2);
        }
    };
    // Held from planning to commit, so the wiki cannot change in between.
    let _lock = match writer_lock(&store, "adopt", path, out)? {
        WriterLock::Refused => return Ok(2),
        WriterLock::Held(l) => Some(l),
        WriterLock::Unavailable => None,
    };

    let plan = match store.plan_adopt(&page_id) {
        Ok(p) => p,
        Err(e) => {
            writeln!(out, "error: {e}")?;
            return Ok(2);
        }
    };

    if !plan.refusals.is_empty() {
        writeln!(
            out,
            "error: {path} cannot be adopted as it stands. Nothing has been changed."
        )?;
        for r in &plan.refusals {
            writeln!(out, "  {r}")?;
        }
        return Ok(2);
    }
    if plan.is_empty() {
        writeln!(
            out,
            "Every page in {path} ({}) already has metadata; there is nothing to adopt.",
            plan.already_managed
        )?;
        return Ok(0);
    }

    writeln!(
        out,
        "{} page(s) to adopt, {} already managed and left alone:",
        plan.pages.len() - usize::from(plan.keeps_sidebar),
        plan.already_managed
    )?;
    for p in &plan.pages {
        writeln!(
            out,
            "  {:>5}  {}  {}  {}",
            p.position, p.id, p.path, p.title
        )?;
    }
    if plan.keeps_sidebar {
        writeln!(
            out,
            "{SIDEBAR_FILE} was written by hand. Its text is kept as the page \
             {KEPT_SIDEBAR_FILE}, and a generated sidebar takes its place."
        )?;
    }
    if !apply {
        writeln!(
            out,
            "Dry run: nothing has been changed. Run again with --apply to write this."
        )?;
        return Ok(0);
    }

    // ---- preconditions of writing ----

    let git = match berrywiki_git::GitRepo::open(path) {
        Ok(g) => g,
        Err(e) => {
            writeln!(
                out,
                "error: {e}; an adoption touches every page, so it is one commit that one \
                 command can undo. Run `git init` and commit the pages first. Nothing has been \
                 changed."
            )?;
            return Ok(2);
        }
    };
    if let Some(problem) = not_ready(&git) {
        writeln!(out, "error: {problem}. Nothing has been changed.")?;
        return Ok(2);
    }

    // ---- the write ----

    let pages = plan.pages.len();
    let mut sync = berrywiki_sync::SyncedStore::new(store, git);
    if let Err(e) = sync.store_mut().apply_adopt(&plan) {
        writeln!(
            out,
            "error: {e} No commit was made. `git status` in {path} shows any file already \
             written; the last commit still holds every original."
        )?;
        return Ok(2);
    }
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("wiki");
    let message = format!("Adopt {pages} pages of {name} into BerryWiki");
    match sync.commit(&message) {
        Ok(Some(commit)) => writeln!(
            out,
            "Adopted in one commit, {}. `git revert {}` undoes it.",
            commit.short(),
            commit.short()
        )?,
        Ok(None) => {
            writeln!(
                out,
                "error: the pages were written but git found nothing to commit. Is the folder \
                 ignored?"
            )?;
            return Ok(2);
        }
        Err(e) => {
            writeln!(
                out,
                "error: the pages were written but committing them failed: {e}. They are in the \
                 working tree; `git status` shows them."
            )?;
            return Ok(2);
        }
    }
    Ok(0)
}

/// Why this clone cannot take an adoption commit right now, if it cannot.
///
/// The commit stages everything, so a tree that is not clean would put
/// somebody's unfinished work inside a commit meant to be reverted whole.
fn not_ready(git: &berrywiki_git::GitRepo) -> Option<String> {
    let check = || -> Result<Option<String>, berrywiki_git::GitError> {
        if git.merge_in_progress()? {
            return Ok(Some("a merge is in progress; finish it first".into()));
        }
        if git.current_branch()?.is_none() {
            return Ok(Some(
                "HEAD is not on a branch, so the commit could be lost; switch to a branch first"
                    .into(),
            ));
        }
        let status = git.status()?;
        if !status.is_clean() {
            return Ok(Some(format!(
                "there are uncommitted changes ({}); commit them first",
                status.entries.join(", ")
            )));
        }
        Ok(None)
    };
    check().unwrap_or_else(|e| Some(e.to_string()))
}
