#!/usr/bin/env bash
# AC1 tamper test: check-vendor.sh must fail on a changed, a removed and an
# added vendored file.
set -euo pipefail
cd "$(dirname "$0")/.."
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
fresh() {
  rm -rf "$scratch/copy"
  cp -R vendor/agent-hosts "$scratch/copy"
}
expect_failure() {
  if scripts/check-vendor.sh "$scratch/copy" > "$scratch/out" 2>&1; then
    echo "check-vendor.sh accepted a tampered tree: $1" >&2
    exit 1
  fi
  if ! grep -q "$2" "$scratch/out"; then
    echo "check-vendor.sh failed for another reason ($1):" >&2
    cat "$scratch/out" >&2
    exit 1
  fi
}
fresh
scripts/check-vendor.sh "$scratch/copy" > /dev/null
file="$(cd "$scratch/copy" && find fixtures -type f ! -name MANIFEST.sha256 | LC_ALL=C sort | sed -n '1p')"
printf 'x' >> "$scratch/copy/$file"
expect_failure "changed $file" "digest mismatch"
fresh
rm "$scratch/copy/$file"
expect_failure "removed $file" "inventory mismatch"
fresh
printf '{}\n' > "$scratch/copy/extra.json"
expect_failure "added extra.json at the root" "root inventory mismatch"
echo "agent-hosts tamper test: changed, removed and added files all refused"
