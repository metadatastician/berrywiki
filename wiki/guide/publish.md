---
title: Check a BerryWiki notebook before sharing
date: 2026-12-22
description: Read the checker results and preview the sidebar before sharing a notebook.
---
# Check a notebook before sharing

Continue in the shell where you [made the practice copy](index.html). After stopping the editor, check the notebook again and print the sidebar without writing it.

```sh
./target/debug/berrywiki check "$book"
./target/debug/berrywiki sidebar "$book"
```

## Read the results

The missing page warning should be gone. If it remains, check that you saved Home in the practice copy. The sample also contains two deliberately malformed metadata values. Read the warnings even when the command succeeds.

The sidebar lists the tree that BerryWiki reads from page metadata. On a real wiki, review changes to the Markdown and the generated sidebar together. Check who can read your repository before adding private notes or attachments.

## Choose what to share

A local save leaves your changes on this computer. For an actual wiki, work in its separate `.wiki.git` clone. Review local changes and any incoming commits before deciding whether to publish. Leave the practice copy out of that clone.

Ddraig builds this guide from dedicated pages. It does not copy your wiki. The [accessibility report](.well-known/accessibility-attestation.json) covers heading structure and image labels in parsed content. It cannot assess whether an image description is useful or how the page works with a screen reader.

[Read the guide feed](feed.xml) or [return to the notebook exercise](index.html).
