# AGENTS.md

This file provides guidance to AI coding agents when working with code in this repository.

`jluszcz_rust_utils` is shared by the sibling Rust repos (CLIs, services and Lambdas), which consume it as an
unpinned git dependency: a break on `main` fans out to all of them on their next `cargo update`. Features are
additive and default-off, so `main` must keep building for repos that haven't opted into a new feature.

## Commands

- `cargo clippy --all-targets --all-features -- -D warnings` - lint as CI does

CI builds against `aarch64-unknown-linux-musl` (the Lambda runtime) with `--all-features`, via the shared
`jluszcz/github-utils` workflow. Nothing in this repo declares that target: run `rustup target add
aarch64-unknown-linux-musl` first, then pass `--target aarch64-unknown-linux-musl --all-features` to `cargo build`,
`test` and `clippy` to reproduce a CI failure.

## Documentation

- `#![warn(missing_docs)]` plus `-D warnings` means **every new public item needs a doc comment or the build
  fails**. This is deliberate: the sibling repos' authors read rustdoc rather than the source.
- Document the *why* a caller can't infer: `set_up_logger` caps dependencies at `Warn` so verbosity doesn't bury the
  application's own output; `lambda::init` is `async` and fallible for future headroom rather than present need.
  `cache.rs` and `query.rs` are the template.

## Dependency Versioning

- Pin 0.x dependencies to their **minor** version (`chrono = "0.4"`, not `chrono = "0"`). For 0.x crates the minor
  version is the breaking axis, so a bare `"0"` resolves to `<1.0.0` and lets breaking releases through silently.
- AWS SDK crates' `default` feature set includes `rustls`, the legacy hyper-0.14 client stack — unmaintained and a
  standing source of Dependabot alerts. Take `default-features = false` and name `default-https-client` (plus
  `behavior-version-latest` and `rt-tokio`) explicitly when adding or bumping an `aws-sdk-*` dependency.

## Testing

- `query.rs` tests `send` against a `TcpListener` bound to an ephemeral port rather than mocking `reqwest`, which is
  what makes the retry *count* observable.
- Prefer extracting a pure function over testing through an AWS or network client.
