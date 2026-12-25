// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell
// SPDX-License-Identifier: MPL-2.0

//! `berrywiki adopt` against a real git working tree.
//!
//! The claim under test is that adopting a wiki loses nothing. So the checks
//! compare bytes with the commit before the adoption, read through git, rather
//! than asking BerryWiki's own parser whether it kept them.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Once;

use berrywiki_git_compat::GitSandbox;
use berrywiki_store::{LocalFolderStore, StoreError, KEPT_SIDEBAR_FILE};

// One temp XDG_STATE_HOME for the whole binary, set before any store opens, so
// threaded tests never race on the variable.
static XDG: Once = Once::new();
fn init_xdg() {
    XDG.call_once(|| {
        let dir = std::env::temp_dir().join(format!("bw-cli-adopt-xdg-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        std::env::set_var("XDG_STATE_HOME", &dir);
    });
}

const SIDEBAR: &str = "### My Tool\n\n- **[Home](Home)**\n- [Zebra](Zebra)\n- [[Getting Started]]\n\n---\n[README](https://example.invalid/readme)\n";

/// A wiki nobody wrote with BerryWiki in mind. The bodies hold the shapes a
/// careless writer would change: CRLF endings, no final newline, blank lines
/// at the top, trailing spaces, and an HTML comment that is not ours.
const PAGES: &[(&str, &str)] = &[
    ("Home.md", "Welcome.\n\nSee [[Zebra]].\n"),
    ("Zebra.md", "# Zebra\r\n\r\nWindows line endings.\r\n"),
    (
        "Getting-Started.md",
        "\n\n# Getting Started\n\nNo final newline",
    ),
    (
        "Apple.md",
        "<!-- a note -->\n\n# Apple\n\ntrailing spaces  \n\n\n",
    ),
    ("Empty.md", ""),
    ("_Footer.md", "Footer text\n"),
];

/// A sandbox whose "ours" clone holds exactly `files`, committed.
fn wiki(files: &[(&str, &[u8])]) -> GitSandbox {
    init_xdg();
    let seed = std::env::temp_dir().join(format!(
        "bw-cli-adopt-seed-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&seed);
    fs::create_dir_all(&seed).unwrap();
    for (name, bytes) in files.iter().filter(|(n, _)| !n.contains('/')) {
        fs::write(seed.join(name), bytes).unwrap();
    }
    let sb = GitSandbox::create(&seed);
    fs::remove_dir_all(&seed).unwrap();
    for (name, bytes) in files.iter().filter(|(n, _)| n.contains('/')) {
        let path = sb.ours.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
        sb.git(&sb.ours, &["add", "-A"]).expect_success("add");
        sb.git(&sb.ours, &["commit", "-m", "Add a nested file"])
            .expect_success("commit");
    }
    sb
}

fn plain_wiki(with_sidebar: bool) -> GitSandbox {
    let mut files: Vec<(&str, &[u8])> = PAGES.iter().map(|(n, b)| (*n, b.as_bytes())).collect();
    if with_sidebar {
        files.push(("_Sidebar.md", SIDEBAR.as_bytes()));
    }
    wiki(&files)
}

fn run(args: &[&str]) -> (i32, String) {
    let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let mut buf = Vec::new();
    let code = berrywiki_cli::run(&args, &mut buf).expect("cli ran");
    (code, String::from_utf8(buf).expect("utf-8 output"))
}

fn adopt(dir: &Path, extra: &[&str]) -> (i32, String) {
    let mut args = vec!["adopt", dir.to_str().unwrap()];
    args.extend(extra);
    run(&args)
}

/// Every top-level file and its bytes.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .map(|p| {
            (
                p.file_name().unwrap().to_str().unwrap().to_string(),
                fs::read(&p).unwrap(),
            )
        })
        .collect()
}

fn tree(sb: &GitSandbox) -> String {
    sb.git(&sb.ours, &["rev-parse", "HEAD^{tree}"])
        .expect_success("tree")
        .stdout
}

/// Asserts a refusal that left both the files and the history alone.
fn assert_refused(sb: &GitSandbox, dir: &Path, expected: &str) {
    let (files, head) = (snapshot(dir), sb.head(&sb.ours));
    let (code, out) = adopt(dir, &["--apply"]);
    assert_eq!(code, 2, "must refuse:\n{out}");
    assert!(out.contains(expected), "expected {expected:?} in:\n{out}");
    assert!(out.contains("Nothing has been changed"), "{out}");
    assert_eq!(snapshot(dir), files, "a refusal wrote something");
    assert_eq!(sb.head(&sb.ours), head, "a refusal committed something");
}

// ---------- nothing is lost ----------

#[test]
fn every_original_byte_survives_as_the_tail_of_its_page() {
    let sb = plain_wiki(true);
    let before = snapshot(&sb.ours);
    let (code, out) = adopt(&sb.ours, &["--apply"]);
    assert_eq!(code, 0, "{out}");
    let after = snapshot(&sb.ours);

    for (name, original) in &before {
        let now = match name.as_str() {
            "_Sidebar.md" => &after[KEPT_SIDEBAR_FILE],
            other => &after[other],
        };
        if name == "_Footer.md" {
            assert_eq!(now, original, "the footer is not a page");
            continue;
        }
        assert!(now.ends_with(original), "{name} lost bytes");
        let head = String::from_utf8(now[..now.len() - original.len()].to_vec()).unwrap();
        assert!(head.starts_with("<!-- berrywiki\nid: "), "{name}: {head}");
        let tail = if original.is_empty() {
            "-->\n"
        } else {
            "-->\n\n"
        };
        assert!(head.ends_with(tail), "{name}: {head}");
        assert_eq!(head.matches("-->").count(), 1, "{name}: only a block added");
    }
    // Nothing renamed or removed, and exactly one file added.
    let mut names: Vec<&String> = before.keys().collect();
    let kept = KEPT_SIDEBAR_FILE.to_string();
    names.push(&kept);
    names.sort();
    assert_eq!(after.keys().collect::<Vec<_>>(), names);
}

#[test]
fn an_adoption_is_one_commit_and_reverting_it_gives_the_same_tree() {
    let sb = plain_wiki(true);
    let (head, original_tree) = (sb.head(&sb.ours), tree(&sb));
    let (code, out) = adopt(&sb.ours, &["--apply"]);
    assert_eq!(code, 0, "{out}");
    let parent = sb.git(&sb.ours, &["rev-parse", "HEAD~1"]);
    assert_eq!(parent.stdout.trim(), head, "exactly one commit");
    assert_ne!(tree(&sb), original_tree);
    let status = sb.git(&sb.ours, &["status", "--porcelain"]).stdout;
    assert_eq!(status, "", "the commit holds everything written");

    sb.git(&sb.ours, &["revert", "--no-edit", "HEAD"])
        .expect_success("revert");
    assert_eq!(tree(&sb), original_tree, "undo restores every byte");

    // Doing it again after the undo names the same pages the same way.
    let (_, again) = adopt(&sb.ours, &["--apply"]);
    let listing = |s: &str| {
        s.lines()
            .filter(|l| l.contains(".md  "))
            .map(String::from)
            .collect::<Vec<_>>()
    };
    assert!(!listing(&out).is_empty());
    assert_eq!(listing(&again), listing(&out));
}

#[test]
fn an_adopted_wiki_passes_check_and_its_sidebar_is_the_generated_one() {
    let sb = plain_wiki(true);
    adopt(&sb.ours, &["--apply"]);
    let dir = sb.ours.to_str().unwrap();
    let (code, out) = run(&["check", dir]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("0 error(s), 0 warning(s)"), "{out}");
    let (_, generated) = run(&["sidebar", dir]);
    let on_disk = fs::read_to_string(sb.ours.join("_Sidebar.md")).unwrap();
    assert_eq!(on_disk, generated);
    // Home first, then the order of the old sidebar, then titles, then the
    // old sidebar itself.
    let targets: Vec<&str> = on_disk
        .lines()
        .filter_map(|l| l.strip_prefix("- ")?.rsplit_once("](")?.1.strip_suffix(')'))
        .collect();
    assert_eq!(
        targets,
        [
            "Home",
            "Zebra",
            "Getting-Started",
            "Apple",
            "Empty",
            "Original-Sidebar"
        ]
    );
}

#[test]
fn a_wiki_without_a_sidebar_gains_only_the_generated_one() {
    let sb = plain_wiki(false);
    let (code, out) = adopt(&sb.ours, &["--apply"]);
    assert_eq!(code, 0, "{out}");
    assert!(!sb.ours.join(KEPT_SIDEBAR_FILE).exists());
    assert!(sb.ours.join("_Sidebar.md").exists());
}

#[test]
fn managed_pages_are_not_touched_and_a_second_run_does_nothing() {
    let managed = "<!-- berrywiki\nid: mine\nposition: 70\n-->\n# Mine\n";
    let sb = wiki(&[("Mine.md", managed.as_bytes()), ("New.md", b"# New\n")]);
    let (code, out) = adopt(&sb.ours, &["--apply"]);
    assert_eq!(code, 0, "{out}");
    let after = snapshot(&sb.ours);
    assert_eq!(after["Mine.md"], managed.as_bytes(), "not even normalised");
    let new = String::from_utf8(after["New.md"].clone()).unwrap();
    assert!(new.contains("\nposition: 80\n"), "goes after: {new}");

    let head = sb.head(&sb.ours);
    let (code, out) = adopt(&sb.ours, &["--apply"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("nothing to adopt"), "{out}");
    assert_eq!(sb.head(&sb.ours), head);
    assert_eq!(snapshot(&sb.ours), after);
}

// ---------- it does not write when it should not ----------

#[test]
fn a_dry_run_names_every_page_and_writes_nothing() {
    let sb = plain_wiki(true);
    let (files, head) = (snapshot(&sb.ours), sb.head(&sb.ours));
    let (code, out) = adopt(&sb.ours, &[]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("5 page(s) to adopt"), "{out}");
    assert!(out.contains("Dry run"), "{out}");
    assert!(out.contains(KEPT_SIDEBAR_FILE), "{out}");
    assert_eq!(snapshot(&sb.ours), files);
    assert_eq!(sb.head(&sb.ours), head);

    let (code, out) = adopt(&sb.ours, &["--aply"]);
    assert_eq!(code, 2, "a typing mistake is not a dry run:\n{out}");
}

#[test]
fn a_page_berrywiki_cannot_carry_refuses_the_whole_wiki() {
    let cases: &[(&str, &[u8], &str)] = &[
        ("Guide.adoc", b"= Guide\n", "reads only Markdown"),
        ("Old.MD", b"# Old\n", "reads only Markdown"),
        ("deep/Leaf.md", b"# Leaf\n", "is in a subfolder"),
        ("My Page.md", b"# My Page\n", "cannot link to"),
        ("_Header.md", b"header\n", "underscore"),
        ("Bom.md", b"\xef\xbb\xbf# Bom\n", "byte-order mark"),
        ("Front.md", b"---\ntitle: x\n---\n", "front matter"),
        ("Latin.md", b"caf\xe9\n", "UTF-8"),
        ("Open.md", b"<!-- berrywiki\nid: x\n", "never closed"),
        ("NoId.md", b"<!-- berrywiki\nposition: 1\n-->\n", "no id"),
    ];
    for (name, bytes, expected) in cases {
        let sb = wiki(&[("Home.md", b"# Home\n"), (name, bytes)]);
        assert_refused(&sb, &sb.ours, expected);
    }
}

#[test]
fn all_refusals_are_listed_at_once() {
    let sb = wiki(&[("A.adoc", b"= A\n"), ("B.rst", b"B\n"), ("C.md", b"# C\n")]);
    let (code, out) = adopt(&sb.ours, &[]);
    assert_eq!(code, 2, "a dry run says so too");
    assert!(out.contains("A.adoc") && out.contains("B.rst"), "{out}");
}

#[test]
fn a_taken_name_for_the_old_sidebar_is_refused() {
    let sb = wiki(&[
        ("Home.md", b"# Home\n"),
        ("_Sidebar.md", b"by hand\n"),
        ("original-sidebar.md", b"# Mine\n"),
    ]);
    assert_refused(&sb, &sb.ours, "already exists");
}

#[test]
fn a_folder_that_could_not_be_undone_is_refused() {
    let sb = plain_wiki(true);
    fs::write(sb.ours.join("Zebra.md"), "half an edit").unwrap();
    assert_refused(&sb, &sb.ours, "uncommitted changes");
    sb.git(&sb.ours, &["commit", "-am", "Finish"])
        .expect_success("commit");
    sb.git(&sb.ours, &["checkout", "--detach"])
        .expect_success("detach");
    assert_refused(&sb, &sb.ours, "not on a branch");

    let bare: PathBuf = sb.root.join("not-git");
    fs::create_dir(&bare).unwrap();
    fs::write(bare.join("Home.md"), "# Home\n").unwrap();
    assert_refused(&sb, &bare, "one commit");
}

#[test]
fn a_file_changed_after_the_plan_stops_the_write() {
    for name in ["Zebra.md", "_Sidebar.md"] {
        let sb = plain_wiki(true);
        let mut store = LocalFolderStore::open(&sb.ours).unwrap();
        let plan = store
            .plan_adopt(&|path, _| path.trim_end_matches(".md").to_string())
            .unwrap();
        fs::write(sb.ours.join(name), "somebody else's newer words").unwrap();
        let files = snapshot(&sb.ours);
        let err = store.apply_adopt(&plan).unwrap_err();
        assert!(matches!(err, StoreError::StaleWrite { .. }), "{err}");
        assert_eq!(snapshot(&sb.ours), files, "nothing written after {name}");
    }
}
