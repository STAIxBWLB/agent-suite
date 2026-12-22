#!/usr/bin/env bash
# CHANGELOG.md must open with "## Unreleased", then a non-empty section for the workspace version.
set -euo pipefail
cd "$(dirname "$0")/.."

check() { # <changelog> <version>
  awk -v version="$2" '
    /^## / { n++; if (n <= 2) heading[n] = $0; next }
    n == 2 && /^- / { entries++ }
    END {
      if (heading[1] != "## Unreleased") {
        print "CHANGELOG.md: the first section must be \"## Unreleased\"."
        exit 1
      }
      if (heading[2] != "## " version) {
        print "CHANGELOG.md: the section after \"## Unreleased\" must be \"## " version "\", the workspace version. Move the unreleased entries into it."
        exit 1
      }
      if (!entries) {
        print "CHANGELOG.md: \"## " version "\" has no entries. List what the release changes."
        exit 1
      }
    }' "$1" >&2
}

if [ "${1:-}" = "--self-check" ]; then
  scratch="$(mktemp -d)"
  trap 'rm -rf "$scratch"' EXIT
  refuses() { # <case> <expected message part> <changelog>
    printf '%b' "$3" > "$scratch/changelog"
    if check "$scratch/changelog" 1.2.0 2> "$scratch/error"; then
      echo "check-changelog self-check: accepted $1" >&2
      exit 1
    fi
    grep -qF -- "$2" "$scratch/error" || {
      echo "check-changelog self-check: wrong refusal for $1" >&2
      exit 1
    }
  }
  printf '# Changelog\n\n## Unreleased\n\n- Next.\n\n## 1.2.0\n\n- New.\n\n## 1.1.0\n\n- Old.\n' > "$scratch/changelog"
  check "$scratch/changelog" 1.2.0
  refuses "a missing Unreleased section" 'first section' '## 1.2.0\n\n- New.\n'
  refuses "a missing version section" 'must be "## 1.2.0"' '## Unreleased\n\n- New.\n\n## 1.1.0\n\n- Old.\n'
  refuses "a version section out of order" 'must be "## 1.2.0"' '## Unreleased\n\n## 1.1.0\n\n- Old.\n\n## 1.2.0\n\n- New.\n'
  refuses "an empty version section" 'has no entries' '## Unreleased\n\n- New.\n\n## 1.2.0\n\n## 1.1.0\n\n- Old.\n'
fi

version="$(awk -F '"' '/^\[/ { p = ($0 == "[workspace.package]") } p && /^version *=/ { print $2; exit }' Cargo.toml)"
[ -n "$version" ] || { echo "Cargo.toml: no version under [workspace.package]." >&2; exit 1; }
check CHANGELOG.md "$version"
