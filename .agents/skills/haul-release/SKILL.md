---
name: haul-release
description: Cut a Haul release — write the release notes, then `mise run release` bumps the version and pushes it with an annotated tag that the release workflow publishes. Use when asked to release, tag or publish a new Haul version.
---

# Releasing Haul

Release notes live only in GitHub releases. They are written once, in the annotated tag's message, and the release workflow copies them into the release.

1. Choose the version. Before 1.0, raise the patch number when nothing breaks and the minor number when something does (config keys, state files or the API), so 0.12.11 goes to 0.12.12 or 0.13.0.
2. Write the notes to a file outside the repository: first line `Haul vX.Y.Z`, a blank line, then Markdown with `### Added`, `### Changed`, `### Fixed` as needed, written for users. While the version is `0.x`, name every break in config keys, state files or the API.
3. Run `mise run release X.Y.Z <notes file>` on a clean `main` that matches `origin/main`. It waits for CI on that commit (and stops if it failed), bumps `Cargo.toml` and `Cargo.lock`, commits `Bump version to X.Y.Z`, creates the annotated tag with `--cleanup=verbatim` (so the `#` headings survive), and pushes both at once.
4. The tag's run of `release.yml` checks the tag against `Cargo.toml`, builds the Windows installers and the `haul` server archives, and publishes them with build provenance. The bump commit needs no CI run of its own before tagging: it changes only the version.

`release.yml` also runs without publishing on pull requests and pushes to `main` that change it, `crates/haul-desktop/` or `Cargo.lock`, so a break in the release build shows up there rather than on the tag. If a tag's run fails anyway, fix the workflow on `main` and run it again for the same tag: `gh workflow run release.yml --ref main -f tag=vX.Y.Z`.
