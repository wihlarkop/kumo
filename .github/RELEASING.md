# Kumo Release Process

This is the authoritative maintainer guide. `RELEASE.md` points here. Release work is owner-gated: obtain explicit owner approval before version bumps, release tags, publication, workflow changes, or destructive recovery. This documentation task authorizes none of those actions.

## Current versions and next coordinated release

The pinned source declares `kumo` 0.5.0 (Rust 1.94) and `kumo-derive` 0.1.3 (standalone Rust 1.85). The coordinator verified tags kumo-v0.5.0 and kumo-derive-v0.1.3; tags alone do not prove registry publication. Verify current registry metadata before release. The planned coordinated versions are core 0.6.0 and derive 0.2.0; they are plans, not published versions.

When the core release adopts derive 0.2.0, publish `kumo-derive` 0.2.0 first and wait until crates.io serves it. Then publish `kumo` 0.6.0 with its derive dependency requirement updated to 0.2.0. Never publish a new derive expansion that the old core dependency requirement (0.1.3) can resolve: downstream users of core 0.5.0 must not silently receive incompatible macro expansions. Keep derive compatible with the old core requirement until core 0.6.0 is available, or coordinate the breaking expansion with the core release.

## Release consistency gates

Before requesting release approval, review the complete source diff and verify all of the following agree exactly: package versions in manifests, lockfile package records, changelog headings and notes, annotated release/tag names (`kumo-vX.Y.Z`, `kumo-derive-vX.Y.Z`), workflow tag selection, and installation/version examples in documentation. Verify the crate dependency requirement and release order. Do not copy stale tag or version examples.

Validate fresh downstream dependency resolution, default and optional feature compatibility, semver/API impact, security advisories, license compatibility, migration and storage compatibility, and packaged crate contents (package listing, package verification and publish dry-run). Check docs.rs and published crate metadata after an authorized publication. Current core MSRV is Rust 1.94; optional `stealth` has a Rust 1.98 target, pending actual validation. Standalone derive declares Rust 1.85; actual MSRV validation remains deferred. Do not claim any of these validations passed without evidence. Final QA is deferred under the source-first policy; do not build or test during this task.

## Publication workflow: current behavior and limitations

`.github/workflows/publish.yml` is tag-driven and accepts manual workflow dispatch for a selected crate and dry-run mode. It derives the version from a tag or manifest but does not compare a tag version with the manifest. It checks crates.io for an existing version, runs workspace tests and a selected package dry-run when needed, and may publish the selected crate. GitHub releases are created on tag pushes only. A failed registry lookup is treated as absence, including network errors. These are the current workflow behaviors; they do not constitute the full consistency, downstream-resolution, feature, semver, security, license, migration, or owner-approval gates above. In particular, workflow dispatch can publish and tag-driven publication is not a substitute for explicit release authorization. Inspect the workflow at the release commit before use.

A separate, owner-approved workflow repair should add fail-closed preflight validation for coordinated core/derive versions and order, changelog/tag/install consistency, dependency compatibility, package verification, and explicit protected approval before publication. Those gates are proposed future work and are not implemented by this guide. Do not modify workflows as part of documentation-only work.

## Coordinated release procedure

1. Obtain explicit owner approval for the exact versions, tags, publication order, and workflow changes (if any).
2. Prepare one reviewed release change with matching manifests, lockfile, changelog, dependency requirement, and installation documentation. Complete applicable validation gates above.
3. Merge through the repository's normal reviewed process. For the coordinated release, tag and publish `kumo-derive-v0.2.0` first; wait for registry availability and verify its metadata.
4. Confirm core 0.6.0 requires derive 0.2.0, then tag `kumo-v0.6.0` and allow the authorized workflow to publish it.
5. Verify workflow run, GitHub release, crates.io metadata, docs.rs, and fresh downstream resolution. Record any deferred checks explicitly.

Never manually publish, create/delete/recreate tags, rerun a publication, alter workflow configuration, or perform destructive recovery without explicit owner approval. Do not treat an existing-version response or successful workflow run alone as proof that the coordinated release is correct.
