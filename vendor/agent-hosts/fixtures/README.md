# Host contract fixtures

Vendor these files from an exact agent-hosts release tag. From inside the vendored fixture directory, verify all files with `sha256sum -c MANIFEST.sha256`. Also compare the inventory to the manifest so extra files fail validation. The manifest covers every file under this directory except itself. Preserve raw bytes on checkout and during vendoring.

- `v1/` contains versioned host behavior cases and fixed vectors for the receipt basename. Cases use the capture shape from `copies/`. Expand `$FIXTURE` in paths to the absolute temporary home. `owner` identifies the caller, `suiteReceipt` references a package receipt to seed in the resolved suite receipt directory, `links` maps config paths to file symlink targets, and `directoryLinks` maps directory symlinks to their targets before resolving host paths. `suiteReceipts`, when present, is the expected resolved directory. Receipt `file` placeholders are expanded while seeding. Config text and modes are fixture expectations.
- `copies/` captures configuration behavior from existing TypeScript consumers.
- `receipts/` holds historical consumer receipts and package v1 receipts.
- `DIVERGENCES.md` records differences between consumer copies and the package.

After adding, removing, or changing a fixture, regenerate the manifest with `bun scripts/fixture-manifest.ts`. Fixture changes ship in a minor release during 0.x.
