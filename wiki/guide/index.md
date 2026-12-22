---
title: Try a BerryWiki notebook
date: 2026-12-22
description: Explore a practice notebook and find a broken link before you share it.
---
# Try a BerryWiki notebook

BerryWiki gives a folder of Markdown pages a tree and a local editor. You can still read each file in a text editor. Try the sample notebook without connecting a GitHub account.

## Make a practice copy

Use a shell with Rust 1.89 or newer and Cargo. From the root of a [BerryWiki checkout](https://github.com/metadatastician/berrywiki), run these commands in the same shell.

```sh
cargo build --locked -p berrywiki-cli &&
  book=$(mktemp -d) &&
  cp -R fixtures/test-wiki/. "$book/" &&
  ./target/debug/berrywiki check "$book" &&
  ./target/debug/berrywiki serve "$book" --no-commit
```

The sample has ten pages and three intentional warnings. Warnings let the server start. An error stops this sequence.

## Follow a link from Home

Open `http://127.0.0.1:23779/` in your browser. Find Teaching in the tree and compare its place with Research. Return to Home and look for the link to Nonexistent Page.

Edit Home to remove the link to Nonexistent Page. Preview your change, then choose Save. This writes to the practice copy even with `--no-commit`. Stop the server with Ctrl+C and keep the shell open.

[Check your changes before sharing](publish.html)
