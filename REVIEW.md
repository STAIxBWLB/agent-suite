# Review

- Compare the complete diff with the active phase spec issue. Name each acceptance criterion the PR claims and the test that proves it.
- Important: a host config, plugin manifest or service unit write that runs without `--apply`, changes a foreign entry or formatting, follows a symlinked config path, or leaves no receipt that restores the before image.
- Important: a path that stops, restarts or re-points a running process during install, update or rollback, or that deletes a version directory while process inspection is incomplete or a live process uses it.
- Important: a host MCP entry that names a versioned path.
- Important: a socket path that skips the `0700` / `0600` permission checks or the peer user id check.
- Important: a new dependency in `suite-shim`, or a change that moves its startup time or peak RSS past the phase budget.
- Important: a vendored contract file that differs from its recorded tag digest, a site-specific hostname, address, account or person name, or an error message that omits the cause or the next step.
- Important: a user-visible change without an entry under `## Unreleased` in `CHANGELOG.md`, or a version bump that leaves entries there or edits the section of a published release.
- Check that tests run offline against temporary directories and that every claimed criterion has a deterministic test.
- Do not report: formatting `rustfmt` enforces, naming preferences, `ponytail:` comments that state their ceiling and upgrade path, generated `Cargo.lock`. At most five nits.
