#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell
# SPDX-License-Identifier: MPL-2.0
# Run from BerryWiki with the sibling Ddraig checkout and pins in guide.yml.
set -euo pipefail
export LC_ALL=C
fail() { printf 'guide: %s\n' "$*" >&2; exit 1; }
engine=$(realpath "${1:?expected Ddraig checkout}")
[[ ${DDRAIG_SHA:?} =~ ^[0-9a-f]{40}$ && $(git -C "$engine" rev-parse HEAD) == "$DDRAIG_SHA" ]] || fail "wrong Ddraig revision"
[[ ${IDRIS_IMAGE:?} =~ @sha256:[0-9a-f]{64}$ ]] || fail "unlocked compiler"
status=$(git -C "$engine" status --porcelain --untracked-files=all)
[[ -z $status ]] || fail "use a clean Ddraig checkout"
repo=${GITHUB_REPOSITORY:-metadatastician/berrywiki}
[[ $repo =~ ^[a-zA-Z0-9-]+/[A-Za-z0-9_][A-Za-z0-9_.-]*$ ]] || fail "invalid repository"
project=${repo#*/}
base="https://${repo%%/*}.github.io/$project"
work=$(mktemp -d "${RUNNER_TEMP:-/tmp}/berry-guide.XXXXXXXX")
mkdir "$work/input" "$work/render"
[[ ! -L wiki && ! -L wiki/guide && ! -L .github ]] || fail "linked input directory"
for src in wiki/guide/index.md wiki/guide/publish.md .github/ddraig.toml; do
  [[ -f $src && -s $src && ! -L $src ]] || fail "missing or linked input: $src"
  cp "$src" "$work/input/"
done

# Keep GitHub source links usable. Adapt only the two staged pages.
grep -Fq '](publish.md)' wiki/guide/index.md
grep -Fq '](index.md)' wiki/guide/publish.md
sed -i 's/](publish\.md)/](publish.html)/g' "$work/input/index.md"
sed -i 's/](index\.md)/](index.html)/g' "$work/input/publish.md"
printf '\n[Read the guide feed](feed.xml) or [inspect the accessibility report](.well-known/accessibility-attestation.json).\n' >> "$work/input/publish.md"

epoch=$(git log -1 --format=%ct)
# shellcheck disable=SC2016
docker run --rm --network none --entrypoint /bin/sh -e SOURCE_DATE_EPOCH="$epoch" \
  -v "$engine:/engine:ro" -v "$work/input:/input:ro" -v "$work/render:/render" \
  "$IDRIS_IMAGE" -ec '
    cp -R /engine /tmp/ddraig
    cd /tmp/ddraig
    sh .github/scripts/check-idris-version.sh 0.8.0
    idris2 Ddraig.idr -o ddraig
    ./build/exec/ddraig validate-config /input/ddraig.toml
    ./build/exec/ddraig build /input /render "$1"
  ' guide "$base"

report=.well-known/accessibility-attestation.json
files=("$report" assets/style.css feed.xml index.html publish.html sitemap.xml)
out=$work/render
stage=$work/www/$project
# No extra entries, links, devices or old files in the uploaded tree.
printf '%s\0' .well-known assets "${files[@]}" | sort -z > "$work/expected"
find "$out" -mindepth 1 -printf '%P\0' | sort -z > "$work/actual"
cmp "$work/expected" "$work/actual" || fail "unexpected output tree"
for dir in assets .well-known; do
  [[ -d $out/$dir && ! -L $out/$dir ]] || fail "invalid directory: $dir"
done
mkdir -p "$stage/assets" "$stage/.well-known"
for file in "${files[@]}"; do
  [[ -f $out/$file && -s $out/$file && ! -L $out/$file ]] || fail "invalid file: $file"
  install -m 0644 "$out/$file" "$stage/$file"
done

cd "$stage"
# shellcheck disable=SC2016
jq -e --arg base "$base" '
  ([.pages[].page] | sort) == [$base+"/index.html", $base+"/publish.html"] and
  all(.pages[]; .certified == true and .unchecked_raw_html_blocks == 0 and .violations == [])
' "$report" >/dev/null
grep -Fq "<link rel=\"self\" href=\"$base/feed.xml\"" feed.xml
for page in index.html publish.html; do
  grep -Fq "rel=\"canonical\" href=\"$base/$page\"" "$page"
  grep -Fq "rel=\"stylesheet\" href=\"/$project/assets/style.css\"" "$page"
  grep -Fq 'href="#main"' "$page"
  grep -Fq '<main id="main"' "$page"
  grep -Fq "href=\"/$project/\"" "$page"
  grep -Fq "href=\"/$project/index.html\"" "$page"
  grep -Fq "href=\"/$project/publish.html\"" "$page"
  grep -Fq "<loc>$base/$page</loc>" sitemap.xml
  grep -Fq "<id>$base/$page</id>" feed.xml
  grep -Fq "<link href=\"$base/$page\"" feed.xml
  if grep -Eiq '<script|[[:space:]]on[a-z]+[[:space:]]*=|javascript:' "$page"; then
    fail "script in $page"
  fi
done
grep -Fq 'href="publish.html"' index.html
grep -Fq 'href="index.html"' publish.html
grep -Fq "href=\"$report\"" publish.html
grep -Fq 'href="feed.xml"' publish.html

# Parse the actual discovery files. A matching URL alone cannot prove valid XML.
# shellcheck disable=SC2016
php -r '
  foreach (["feed.xml" => "entry", "sitemap.xml" => "url"] as $file => $tag) {
      $doc = new DOMDocument();
      if (!$doc->load($file, LIBXML_NONET) || $doc->getElementsByTagName($tag)->length !== 2) {
          fwrite(STDERR, "Invalid document or wrong item count in $file\n");
          exit(1);
      }
  }
'
grep -Fq 'cargo build --locked -p berrywiki-cli &amp;&amp;' index.html
grep -Fq './target/debug/berrywiki serve' index.html
grep -Fq './target/debug/berrywiki sidebar' publish.html
if grep -Fq '.md"' index.html publish.html; then fail "unconverted Markdown link"; fi

# Serve this exact six-file tree at its project path, loopback only.
php -S 127.0.0.1:18179 -t "$work/www" >"$work/server.log" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true' EXIT
for file in '' "${files[@]}"; do
  curl --noproxy '*' -fsS --retry 4 --retry-connrefused --max-time 5 \
    "http://127.0.0.1:18179/$project/$file" -o "$work/fetched"
  kill -0 "$pid"
  cmp "$work/fetched" "${file:-index.html}"
done
printf 'Guide checked at %s\n' "$stage"
if [[ -n ${GITHUB_OUTPUT:-} ]]; then printf 'path=%s\n' "$stage" >> "$GITHUB_OUTPUT"; fi
