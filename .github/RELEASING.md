# Kumo Release Process

This is the authoritative maintainer guide. `RELEASE.md` points here. Release work is owner-gated: obtain explicit owner approval before version bumps, release tags, publication, workflow changes, or destructive recovery. Authorization for stabilization work does not itself authorize release actions.

## Current versions and next coordinated release

The pinned source declares `kumo` 0.5.0 (Rust 1.94) and `kumo-derive` 0.1.3 (standalone Rust 1.85). The coordinator verified tags kumo-v0.5.0 and kumo-derive-v0.1.3; tags alone do not prove registry publication. Verify current registry metadata before release. The planned coordinated versions are core 0.6.0 and derive 0.2.0; they are plans, not published versions.

When the core release adopts derive 0.2.0, publish `kumo-derive` 0.2.0 first and wait until crates.io serves it. Then publish `kumo` 0.6.0 with its derive dependency requirement updated to 0.2.0. Never publish a new derive expansion that the old core dependency requirement (0.1.3) can resolve: downstream users of core 0.5.0 must not silently receive incompatible macro expansions. The derive 0.1.x line must never contain expansions requiring hidden exports unavailable in published core 0.5.0. The incompatible expansion belongs in the separately versioned derive 0.2.0 line.

## Release consistency gates

Before requesting release approval, review the complete source diff and verify all of the following agree exactly: package versions in manifests, lockfile package records, changelog headings and notes, annotated release/tag names (`kumo-vX.Y.Z`, `kumo-derive-vX.Y.Z`), workflow tag selection, and installation/version examples in documentation. Verify the crate dependency requirement and release order. Do not copy stale tag or version examples.

Validate fresh downstream dependency resolution, default and optional feature compatibility, semver/API impact, security advisories, license compatibility, migration and storage compatibility, and packaged crate contents (package listing, package verification and publish dry-run). Check docs.rs and published crate metadata after an authorized publication. Current core MSRV is Rust 1.94; optional `stealth` has a Rust 1.98 target, pending actual validation. Standalone derive declares Rust 1.85; actual MSRV validation remains deferred. Do not claim any of these validations passed without evidence. During source-first stabilization, builds and tests are deferred. Run the following checks only in the separately authorized final QA phase on a capacity-safe host.

## Final QA checklist

Record commands, toolchain versions, results, and candidate commit for each gate.

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
cargo test --features derive --test derive_macro
cargo check --example production_crawler --features persistence
cargo check --workspace --all-targets --features "postgres sqlite mysql llm claude openai gemini ollama jsonpath xpath browser persistence redis-frontier derive otel cloud cloud-s3 cloud-gcs cloud-azure"
cargo audit
cargo check --features stealth
cargo check --features stealth,browser
cargo package -p kumo-derive --list
cargo package -p kumo-derive
cargo publish -p kumo-derive --dry-run
```

The derive integration command includes the existing trybuild cases. The optional `stealth` feature uses wreq and BoringSSL and requires CMake and NASM; its Rust 1.98 boundary must be validated. Verify actual minimum toolchains separately: core Rust 1.94, standalone derive Rust 1.85, and stealth Rust 1.98. Verify fresh downstream resolution and consumer builds, semver, security, licenses, and migration and storage behavior. Before derive publication use integrated and path-based downstream QA; after derive 0.2.0 is available in the registry, verify the core candidate with:

```sh
cargo package -p kumo --list
cargo package -p kumo
cargo publish -p kumo --dry-run
```

Run registry-backed core consumer validation at that point. An existing-version CI package skip is not evidence that the candidate package was verified. Confirm package contents and both crates' dry-runs for the actual candidate.

## Publication workflow: current behavior and limitations

`.github/workflows/publish.yml` is tag-driven and accepts manual workflow dispatch for a selected crate and dry-run mode. It derives the version from a tag or manifest but does not compare a tag version with the manifest. It checks crates.io for an existing version, runs workspace tests and a selected package dry-run when needed, and may publish the selected crate. GitHub releases are created on tag pushes only. A failed registry lookup is treated as absence, including network errors. These are the current workflow behaviors; they do not constitute the full consistency, downstream-resolution, feature, semver, security, license, migration, or owner-approval gates above. In particular, workflow dispatch can publish and tag-driven publication is not a substitute for explicit release authorization. Inspect the workflow at the release commit before use.

A separate, owner-approved workflow repair should add fail-closed preflight validation for coordinated core/derive versions and order, changelog/tag/install consistency, dependency compatibility, package verification, and explicit protected approval before publication. Those gates are proposed future work and are not implemented by this guide. Do not modify workflows as part of documentation-only work.

## Coordinated release procedure

1. Obtain explicit owner approval for the exact versions, tags, publication order, and workflow changes (if any).
2. Prepare a reviewed release change with matching manifests, lockfile, changelog, dependency requirement, and installation documentation. Complete integrated and path-based downstream QA before the first publication.
3. Merge through the normal reviewed process. After owner approval, package, dry-run and publish `kumo-derive-v0.2.0`; verify registry availability and metadata.
4. Confirm core 0.6.0 requires derive 0.2.0. Perform registry-backed core packaging, dry-run and consumer validation, then publish core only after owner approval.
5. Verify workflow run, GitHub release, crates.io metadata, docs.rs, and fresh downstream resolution. Record any deferred checks explicitly.

Never manually publish, create/delete/recreate tags, rerun a publication, alter workflow configuration, or perform destructive recovery without explicit owner approval. Do not treat an existing-version response or successful workflow run alone as proof that the coordinated release is correct.
