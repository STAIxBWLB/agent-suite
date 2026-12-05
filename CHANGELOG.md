# Changelog

## Unreleased

- Hide known home paths in empty-host URLs and redact quoted or escaped host options, including shell line continuations, in `asuite ps`.

- Sync Kiro CLI MCP entries using the agent-hosts v0.7.0 contract.

- Use catalog pins as minimum versions. Implicit install and update follow registry releases, and list shows holds against the resolved target.

- Link manifest-declared vmem skills on the nine supported skill hosts and show aligned suite-owned links in status.
- For a vmem marker copy, show the host-specific owner undo and the suite sync follow-up. The handover requires a vmem release that supports suite-managed skill undo.
