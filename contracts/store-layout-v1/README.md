# Agent Suite store layout v1

This is the supported interface for tools that inspect their own Suite install. Vendor this directory from the exact agent-suite release tag that provides the contract. The [receipt schema](schema.json) describes the JSON written in `.suite.json`. Run `shasum -a 256 -c SHA256SUMS` from this directory to verify the vendored files.

## Store paths

- The Suite store is a directory owned by the invoking user with mode `0700`. The store directory itself must be a real directory.
- Each installed version has its own root at `<store>/pkgs/<id>/<version>/` with a `.suite.json` receipt at the root. A tool inspecting its own installation should use its actual version root. Activation can advance the `current` symlink while that process is running.
- For npm installs the root package identified by `source` lives at `node_modules/<package>`, including both scope and package name for scoped sources. The receipt's `resolved_versions` maps version-root-relative package directories to their installed versions.
- An npm tool using compiled release assets keeps its npm package alongside the extracted executables under `compiled/`. An executable can be nested under the archive's directory. Use `binaries[<name>]` for the selected path relative to the version root.
- A compiled replacement overwrites the corresponding entry in `binaries`. The receipt keeps one path per binary. Tools that need the npm entry can find the package using `resolved_versions` and read its declared entry. An npm tool that falls back to its npm entry has no `compiled_sha256` field.
- `bin/.asuite-launcher` is the launcher marker under the store. Suite provisions it as an executable regular file with mode `0755`. The marker is installed during activation.

## PATH launches

The launcher resolves the selected binary to its canonical absolute path within the selected version root. It takes a process lease keyed to its PID for the tool and version, then executes the binary with `exec`. The replacement process retains the PID and the lease descriptor. The launcher inherits the caller's environment and passes no additional install-root variable.

## Fixtures

`fixtures/npm` and `fixtures/compiled` are synthetic stores for the same npm package and version. In the compiled example, `fixture` selects the extracted executable and `fixture-jit` still selects the npm entry. Both examples keep the package files.

The receipts use illustrative registry, timestamp and digest values. The examples omit the generated Bun lockfile, activation pointers and leases. The launcher marker is a stand-in. To use a fixture as a private store, set its root mode to `0700` after copying it. Preserve executable modes and symlinks when vendoring the files.

The staging test compares both trees and the receipt fields with these fixtures. It verifies the generated receipt digests before substituting illustrative values and checks the actual launcher marker and store mode separately. A change to the documented layout requires a new contract version.
