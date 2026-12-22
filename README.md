# rust-utils

Common utilities shared across Rust projects: CLIs, services, and AWS Lambda functions

## Status

[![Status Badge](https://github.com/jluszcz/rust-utils/actions/workflows/ci.yml/badge.svg)](https://github.com/jluszcz/rust-utils/actions/workflows/ci.yml)

## Utilities

### Logging (`set_up_logger`)

Configures structured logging via `fern` with UTC timestamps in the format `YYYY-MM-DDTHH:MM:SS.mmmZ`. Accepts `impl Into<Verbosity>` (Info / Debug / Trace) and applies it to the app and calling module, while keeping other crates at `Warn`. Logs the rustc version (captured at build time via `build.rs`) at `info` once configured.

`Verbosity` converts from `bool` (false → Info, true → Debug) or `u8` (0 → Info, 1 → Debug, 2+ → Trace).

### Lambda entry point (`lambda::run`) — feature `lambda`

Replaces the `main` each Lambda binary writes by hand: installs the `rustls` crypto provider, sets up logging once at cold start, and serves the handler until the runtime shuts down. The handler is any `Fn(LambdaEvent<T>) -> Future<Output = Result<R, lambda_runtime::Error>>` with `T: DeserializeOwned` and `R: Serialize`. A handler that shares state between invocations wants `lambda::run_with_state`.

Logging goes through `tracing` instead of `set_up_logger`, so each line carries the invocation's `requestId`; `log` records are forwarded into it, so application code keeps using `log`. Lines are JSON (with top-level `level` and `message`, which Lambda's log-level filtering reads) when the function's log format is JSON, and plain text otherwise. Levels follow `set_up_logger`: the app at the given verbosity, dependencies at `Warn`. A non-empty `RUST_LOG` replaces that filter.

```rust,ignore
#[tokio::main]
async fn main() -> Result<(), lambda_runtime::Error> {
    lambda::run(APP_NAME, module_path!(), false, function).await
}
```

### Lambda entry point with shared state (`lambda::run_with_state`) — feature `lambda`

`lambda::run` for a handler that shares state built once per container, such as clients, configuration and secrets. `init` is an async function returning `anyhow::Result<S>`, called with TLS and logging already set up and before the first event is accepted; the handler takes `&S` ahead of the event.

```rust,ignore
#[tokio::main]
async fn main() -> Result<(), lambda_runtime::Error> {
    lambda::run_with_state(APP_NAME, module_path!(), false, State::from_env, handler).await
}

async fn handler(state: &State, event: LambdaEvent<Value>) -> Result<Value, lambda_runtime::Error> { /* ... */ }
```

A failed `init` is logged with its cause chain and ends the process, which fails Lambda's init phase; Lambda starts the process again for the next invocation. So a function that is misconfigured fails every invocation, whatever its event, and any successful invocation, such as the deploy workflow's smoke test, proves the state was built. The init phase is limited to 10 seconds, after which Lambda starts over under the function's own timeout, so keep anything optional or slow behind a `tokio::sync::OnceCell` in the state.

### TLS provider (`tls::install_default_provider`) — feature `tls`

Installs `aws-lc-rs` as the process-wide `rustls` crypto provider, which otherwise fails on the first HTTPS request rather than at build time. Idempotent. The Lambda entry points call it (the `lambda` feature implies `tls`); binaries that aren't Lambdas call it at the top of `main`.

### HTTP client (`query::http_client`) — feature `query`

Returns a shared singleton `reqwest::Client` configured with:
- 30s request timeout, 10s connect timeout
- 90s pool idle timeout, max 10 idle connections per host
- gzip decompression enabled

### Request with retry (`query::send`) — feature `query`

Sends any `reqwest::RequestBuilder`, retrying with exponential backoff where that is safe (up to 3 retries, so 4 attempts, 100ms base delay, 2s max, with jitter). Retries cover transport errors and transient HTTP responses (5xx, 429); other non-2xx responses are returned immediately. A `Retry-After` in seconds stretches the wait, up to 10s across all retries; a server asking for longer gets its error returned instead of waited out. A non-2xx error is a `query::HttpError` (status, URL without its query string, truncated body), so a caller can `downcast_ref` it to branch on the status. Either way the error carries the response body (truncated to 1 KiB), which `reqwest`'s own `error_for_status` discards.

A request is sent exactly once when its method isn't idempotent (POST, PATCH) — a 5xx can arrive after the write committed, so retrying a create would duplicate it — or when its body can't be replayed.

### HTTP GET with retry (`query::http_get`) — feature `query`

`send` for a GET, setting `Accept: application/json` and `Accept-Encoding: gzip` headers and serializing query parameters. `query::http_get_json` adds deserialization into a caller-supplied type.

### File-based cache (`cache`) — feature `query`

Two helpers for a simple cache-aside pattern backed by the filesystem:

- **`dated_cache_path(name)`** — Returns a path in the system temp directory of the form `$TMPDIR/<name>.YYYYMMDD.json`. The date-stamped filename naturally expires the cache each calendar day.
- **`try_cached_query(mode, cache_path, query)`** — Returns cached content if the file exists; otherwise calls the async `query` closure, writes the result to `cache_path`, and returns it. A failed write is logged, not returned as an error. Pass `CacheMode::Disabled` to bypass the cache entirely.
- **`try_cached_query_json(mode, cache_path, query)`** — The same, deserialized into a caller-supplied type. A response that doesn't parse is an error and is not cached. The cache still stores the raw text, so changing the type doesn't invalidate existing cache files.

### Verbosity flag (`cli::VerbosityArgs`) — feature `cli`

A flattenable clap argument providing the repeatable `-v` flag, converting into `Verbosity` (absent → Info, `-v` → Debug, `-vv` or more → Trace). Flatten it into an application's own `Parser` struct with `#[command(flatten)]` so every binary shares one spelling and one help string.

### AWS configuration (`aws::config`) — feature `aws`

Loads the ambient AWS configuration with `BehaviorVersion::latest()` and the standard retry policy fixed at 3 attempts, the SDK's own default (`aws::config_with_max_attempts` raises it for long batch work). Takes an optional region override, for CLIs that accept `--region`; pass `None` to accept the ambient one, as in a Lambda or any other environment with configured credentials. Because the policy is set in code, `AWS_MAX_ATTEMPTS`, `AWS_RETRY_MODE` and the matching profile settings have no effect.

### Bedrock text generation (`bedrock::BedrockClient`) — feature `bedrock`

Sends a single-turn prompt through the Bedrock Converse API and returns the model's reply verbatim. The model is `BEDROCK_MODEL_ID`, which `lambda-utils` sets on every Lambda with Bedrock; when it's unset, as on a developer's machine, the client reads the account's shared model from the `/bedrock/model-id` SSM parameter. If neither is available, every call fails, which callers treat like any other Bedrock failure.

Prompt construction and cleanup of the reply stay with the caller — those are the parts that differ per application. Construct with `from_env`, or `from_env_if_credentialed` to get `None` rather than per-call failures on a machine without AWS credentials. `generate_with_timeout` bounds the call for callers on a deadline of their own.

### Secrets (`ssm::secret`) — feature `ssm`

Reads a secret by environment-variable name: the variable itself when set (a local run), otherwise the SecureString parameter named by `<NAME>_PARAMETER`, which the [`lambda-utils`](https://github.com/jluszcz/lambda-utils) module's `secrets` input provisions and sets. That keeps the value out of the Lambda configuration and Terraform state. Refuses the module's `UNSET:` placeholder, so a parameter that was never set fails at cold start naming itself. One round trip per call: read once per container, not per invocation.

## Features

| Feature | Adds |
|---------|------|
| *(default)* | Logging |
| `query` | HTTP client, HTTP GET with retry, file-based cache |
| `cli` | Shared clap verbosity argument |
| `aws` | Shared AWS SDK configuration |
| `bedrock` | Bedrock Converse client (implies `aws` and `ssm`) |
| `ssm` | SSM Parameter Store secrets (implies `aws`) |
| `tls` | `rustls` crypto provider installation |
| `lambda` | Lambda entry point, with JSON-capable logging (implies `tls`) |
