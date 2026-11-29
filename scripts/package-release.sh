#!/usr/bin/env bash
set -euo pipefail

tag="${1:?release tag is required}"
target="${2:?Rust target is required}"
binary="${3:?path to asuite is required}"
output="${4:?output directory is required}"

[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9]+([.-][A-Za-z0-9]+)*)?$ ]] ||
  { echo "Invalid release tag: $tag" >&2; exit 2; }
case "$target" in
  aarch64-apple-darwin|x86_64-apple-darwin|aarch64-unknown-linux-gnu|x86_64-unknown-linux-gnu) ;;
  *) echo "Unsupported target: $target" >&2; exit 2 ;;
esac
[[ -f "$binary" && -x "$binary" ]] ||
  { echo "Missing executable: $binary" >&2; exit 1; }

project="$(cd "$(dirname "$0")/.." && pwd)"
mkdir -p "$output"
output="$(cd "$output" && pwd)"
staging="$(mktemp -d)"
trap 'rm -rf "$staging"' EXIT
install -m 755 "$binary" "$staging/asuite"
install -m 644 "$project/LICENSE" "$staging/LICENSE"
stem="asuite-$tag-$target"
tar -czf "$output/$stem.tar.gz" -C "$staging" asuite LICENSE
(
  cd "$output"
  shasum -a 256 "$stem.tar.gz" > "$stem.sha256"
  shasum -a 256 -c "$stem.sha256"
)
