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

Use the normalized core package to verify the exact registry derive dependency. Check package contents, dry-run results and actual candidate identity for both crates. An existing-version check provides registry state only.

## Publication workflow and approval gates

[`publish.yml`](workflows/publish.yml) runs on release tag pushes and supports manual verification. A tag must exactly match the selected package and its manifest version (`kumo-vX.Y.Z` or `kumo-derive-vX.Y.Z`). Preflight checks out the event commit and verifies that it is reachable from live `main`, that manifest and lockfile package identities agree, and that the workspace resolves the intended derive dependency. Record the reviewed candidate SHA, lockfile digest and toolchain identity. For publication, the remote annotated tag must peel to that exact SHA. The publish job revalidates these facts after approval and checks the remote tag again immediately before publishing.

The registry lookup treats an HTTP 404 from the exact version endpoint as absence. Redirects, transport errors, unexpected status codes, malformed responses and mismatched identities stop the workflow. An existing version blocks actual publication and requires review if the registry state changes during the attempt.

Manual `dry_run_only: true` runs on `main` or on an exact matching release tag. Preflight runs locked workspace tests, package listing and verification, and `cargo publish --dry-run` without the crates.io publication credential. Actual publication can start from a release tag push or a manual run on the matching tag with `dry_run_only: false`. The publish job uses the `crates-io` GitHub environment. Before publication, independently verify its required reviewers, allowed refs and release-tag protections, and confirm that bypass is disabled. Verify the scope of `CARGO_REGISTRY_TOKEN_RELEASE` and keep it only in that environment.

For core, preflight inspects the normalized package archive. It checks that the derive requirement matches the reviewed manifest and resolves through crates.io to the intended exact derive version, without a local path override. Actual core publication requires that registry derive version to exist and be unyanked. A secret-free dry-run may report that the current candidate is outside the compatible derive line. Review that disposition before treating it as release evidence.

Only a tag push can create a GitHub Release. This job runs after the publish job verifies the exact non-yanked registry candidate, and it rechecks the candidate, lockfile, toolchain, tag and registry before creating the Release. A manual dry-run publishes neither the crate nor a GitHub Release. Manual tagged publication does not create a GitHub Release.

The workflow checks package and publication identity. Maintainers still own changelog, example and migration consistency, downstream compatibility, security and licensing, and explicit owner approval for each release action. Review the workflow at the actual release commit.

## Coordinated release procedure

1. Obtain explicit owner approval for the exact versions, tags, publication order, and workflow changes (if any).
2. Prepare a reviewed release change with matching manifests, lockfile, changelog, dependency requirement, and installation documentation. Complete integrated and path-based downstream QA before the first publication.
3. Merge through the normal reviewed process. Verify the standalone derive package and dry-run. After explicit owner approval for that candidate, publish derive 0.2.0 from the exact `kumo-derive-v0.2.0` tag. Verify the registry serves the exact non-yanked version.
4. Verify that the core 0.6.0 candidate requires the compatible derive 0.2.0 line and that its normalized package resolves to the exact registry derive 0.2.0. Complete core package verification and dry-run. Publish core from `kumo-v0.6.0` only after separate owner approval.
5. Verify the publication workflow, GitHub Release for the tag push, exact crates.io metadata and published docs.rs pages. Run fresh external consumers against the exact registry core version and record deferred checks.

Never manually publish, create/delete/recreate tags, rerun a publication, alter workflow configuration, or perform destructive recovery without explicit owner approval. Do not treat an existing-version response or successful workflow run alone as proof that the coordinated release is correct.
