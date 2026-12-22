#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell
# SPDX-License-Identifier: MPL-2.0
# Compare the served project root and each public file to the checked build.
set -euo pipefail
export LC_ALL=C
base=${1%/}
expected=$2
[[ $expected =~ ^[0-9a-f]{64}$ ]] || { echo 'Missing build digest' >&2; exit 1; }
if [[ $base == https://metadatastician.github.io/berrywiki ]]; then
  attempts=24
elif [[ $base =~ ^http://127\.0\.0\.1:18179/[A-Za-z0-9_][A-Za-z0-9_.-]*$ ]]; then
  attempts=4
else
  echo 'Unexpected guide URL' >&2
  exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
mkdir assets .well-known
files=(.well-known/accessibility-attestation.json assets/style.css feed.xml index.html publish.html sitemap.xml)
check_site() {
  local file url result type actual
  for file in '' "${files[@]}"; do
    url="$base/$file"
    result=$(curl --silent --show-error --fail --max-time 12 --connect-timeout 5 \
      --header 'Cache-Control: no-cache' --output "${file:-root}" \
      --write-out '%{http_code} %{content_type}' "$url") || return 1
    printf 'GET %s  %s\n' "$url" "$result"
    [[ $result == '200 '* ]] || return 1
    type=${result#* }
    case "$file:${type%%;*}" in
      :text/html|*.html:text/html|*.css:text/css|*.json:application/json) ;;
      *.xml:application/xml|*.xml:text/xml|*.xml:application/atom+xml) ;;
      *) echo "Unexpected media type for $url" >&2; return 1 ;;
    esac
  done
  cmp root index.html || return 1
  actual=$(sha256sum "${files[@]}" | sha256sum | cut -d' ' -f1) || return 1
  [[ $actual == "$expected" ]] || { echo "Build digest differs at $base" >&2; return 1; }
  printf 'All six files match the checked build (%s).\n' "$actual"
}

for ((i=1; i<=attempts; i++)); do
  if check_site; then exit 0; fi
  if (( i < attempts )); then
    if (( attempts == 4 )); then sleep 1; else sleep 15; fi
  fi
done
echo "Guide verification failed at $base" >&2
exit 1
