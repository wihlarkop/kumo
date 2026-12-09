# Security Policy

## Supported Versions

Before the first public release, security fixes are applied on `main`.

After `kumo` is published to crates.io, security fixes will target the latest
released minor version unless a release note says otherwise.

## Reporting a Vulnerability

Please do not open a public issue for a security vulnerability.

Report security issues by emailing the maintainer or by opening a private GitHub
security advisory if the repository has advisories enabled. Include:

- affected crate and version
- a minimal reproduction, if available
- impact and any known workaround

The maintainer will acknowledge confirmed reports and coordinate a fix and
release before public disclosure.

## Scope

Security-sensitive areas include request handling, redirects, proxy support,
cache path generation, database stores, cloud storage, browser execution, and
LLM-provider integrations.

## MySQL Authentication and RSA Advisory Status

Kumo's optional `mysql` feature uses `sqlx 0.9.1` with `sqlx/mysql` (without
upstream's opt-in `sqlx/mysql-rsa` feature), so the `rsa` crate and RustSec
advisory `RUSTSEC-2023-0071` are not present in `Cargo.lock`.

- `mysql_native_password`, `mysql_clear_password`, `caching_sha2_password`
  over TLS or fast-auth, and `sha256_password` over TLS work without `rsa`.
- Non-TLS plaintext full-authentication handshakes for `caching_sha2_password`
  and `sha256_password` require TLS (recommended) or upstream `sqlx/mysql-rsa`.
