---
name: haul-release
description: Cut a Haul release — bump the version, write the release notes into an annotated tag, and let the release workflow publish the installers. Use when asked to release, tag or publish a new Haul version.
---

# Releasing Haul

Release notes live only in GitHub releases. They are written once, in the annotated tag's message, and the release workflow copies them into the release.

1. Bump `version` in the workspace `Cargo.toml` and refresh `Cargo.lock` offline (`mise run bump X.Y.Z`, or edit `Cargo.toml` and run `cargo update --workspace --offline`). Commit and push. Before 1.0, raise the patch number when nothing breaks and the minor number when something does (config keys, state files or the API), so 0.12.11 goes to 0.12.12 or 0.13.0.
2. Wait for CI to pass on that commit (`gh run list --commit <sha>` finds the run).
3. Write the notes: first line `Haul vX.Y.Z`, a blank line, then Markdown with `### Added`, `### Changed`, `### Fixed` as needed, written for users. While the version is `0.x`, name every break in config keys, state files or the API.
4. Tag with an unsigned annotated tag and `--cleanup=verbatim`, otherwise Git drops the `#` headings as comments: `git tag -a --no-sign --cleanup=verbatim -F notes.md vX.Y.Z <commit>`, then `git push origin vX.Y.Z`.
5. The release workflow checks that the tag matches `Cargo.toml`, builds the Windows installers and the `haul` server archives, and publishes them with build provenance.
