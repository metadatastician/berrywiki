#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell
# SPDX-License-Identifier: MPL-2.0
# Repeat the guide exercise over HTTP on a disposable copy.
set -euo pipefail
work=$(mktemp -d)
book=$work/book
export XDG_STATE_HOME="$work/state"
pid=
cleanup() {
  if [[ -n $pid ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" || true; fi
  rm -rf "$work"
}
trap cleanup EXIT
cli=./target/debug/berrywiki
"$cli" check wiki/guide
mkdir "$book"
cp -R fixtures/test-wiki/. "$book/"
"$cli" check "$book" | tee "$work/before"
grep -Fq '10 page(s)' "$work/before"
grep -Fq 'link.broken' "$work/before"
grep -Fq '0 error(s), 3 warning(s)' "$work/before"

origin=http://127.0.0.1:23779
"$cli" serve "$book" --no-commit >"$work/server.log" 2>&1 &
pid=$!
request() { curl --noproxy '*' -fsS --max-time 10 "$@"; }
request --retry 4 --retry-connrefused -L "$origin/" -o "$work/home"
kill -0 "$pid"
grep -Fq 'Teaching' "$work/home"
grep -Fq 'Research' "$work/home"
id=$(sed -n 's/^id: //p' "$book/Home.md")
edit="$origin/page/$id/edit"
request "$edit" -o "$work/form"
grep -Fq '[[Nonexistent Page]]' "$work/form"
base=$(sed -n 's/.*name="base" value="\([^"]*\)".*/\1/p' "$work/form")
[[ -n $base ]]
sed -n '/^# Home/,$p' "$book/Home.md" | sed 's/\[\[Nonexistent Page\]\]/Nonexistent Page/' >"$work/body"
submit() {
  request -H "Origin: $origin" --data-urlencode "body@$work/body" \
    --data-urlencode "base=$base" --data 'tags=index' --data "action=$1" \
    -o "$work/$1" -w '%{http_code}' "$edit"
}
[[ $(submit preview) == 200 ]]
grep -Fq 'Nonexistent Page' "$work/preview"
cmp fixtures/test-wiki/Home.md "$book/Home.md"
[[ $(submit save) == 303 ]]
request "$origin/page/$id" -o "$work/saved"
grep -Fq 'Nonexistent Page' "$work/saved"
kill "$pid"
wait "$pid" || true
pid=
"$cli" check "$book" | tee "$work/after"
grep -Fq '0 error(s), 2 warning(s)' "$work/after"
if grep -Fq 'link.broken' "$work/after"; then exit 1; fi
"$cli" sidebar "$book" >"$work/sidebar"
cmp "$work/sidebar" "$book/_Sidebar.md"
grep -Fq '[[Nonexistent Page]]' fixtures/test-wiki/Home.md
echo 'Notebook check, preview, save, recheck and sidebar passed'
