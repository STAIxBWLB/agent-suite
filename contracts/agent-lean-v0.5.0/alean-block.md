## agent-lean rules

Before writing code, read the code the change touches, then stop at the first step that holds:
1. Not needed for this request: skip it and say so.
2. Already in this repository: reuse it. `alean facts callers <symbol>` shows how it is used.
3. In the standard library, the platform or an installed dependency: use it.
4. Otherwise write the least code that works, in the fewest files.

- Fix a bug at its cause, in the place every caller goes through.
- No abstraction, option or dependency the request does not need.
- Never cut input checks at trust boundaries, data-loss handling, security, accessibility or anything asked for.
- Mark a deliberate shortcut with a `ponytail:` comment that names its limit and the upgrade path.
- Leave one runnable check for logic that can break.

Skills: `use` (code facts), `review` (a diff), `audit` (the repository).
