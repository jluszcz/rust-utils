//! Entry-point helper for AWS Lambda binaries.

use crate::{RUSTC_VERSION, Verbosity};
use lambda_runtime::{LambdaEvent, service_fn};
use log::info;
use serde::{Serialize, de::DeserializeOwned};
use std::env;
use std::future::Future;
use tracing_subscriber::EnvFilter;

/// Runs `handler` as a Lambda function until the runtime shuts down.
///
/// Replaces the `main` that each Lambda binary wrote by hand. Before serving,
/// it installs the `rustls` crypto provider (see
/// [`crate::tls::install_default_provider`]) and sets up logging, once at cold
/// start.
///
/// Logging goes through `tracing` rather than [`crate::set_up_logger`], so
/// that each line carries the invocation's `requestId` from the span the
/// runtime opens around it. `log` records — which is what application code
/// emits — are forwarded into it. When the function's log format is JSON
/// (Lambda's advanced logging controls), lines are JSON objects whose top-level
/// `level` lets Lambda filter them; otherwise they are plain text. Either way
/// the level applies to `app_name`, `calling_module`, and this crate, with
/// everything else capped at `Warn`, as with `set_up_logger`. `RUST_LOG`, if
/// set and non-empty, replaces that filter entirely.
///
/// # Errors
///
/// Returns an error if the Lambda runtime does.
pub async fn run<T, R, F, Fut>(
    app_name: &'static str,
    calling_module: &'static str,
    verbosity: impl Into<Verbosity>,
    handler: F,
) -> Result<(), lambda_runtime::Error>
where
    T: DeserializeOwned,
    R: Serialize,
    F: Fn(LambdaEvent<T>) -> Fut,
    Fut: Future<Output = Result<R, lambda_runtime::Error>>,
{
    crate::tls::install_default_provider();
    init_logging(app_name, calling_module, verbosity.into());

    info!("rustc version: {RUSTC_VERSION}");

    lambda_runtime::run(service_fn(handler)).await
}

fn init_logging(app_name: &str, calling_module: &str, verbosity: Verbosity) {
    let filter = env_filter(env::var("RUST_LOG").ok().as_deref())
        .unwrap_or_else(|| EnvFilter::new(filter_directives(app_name, calling_module, verbosity)));

    // CloudWatch stamps every line itself.
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .without_time();

    // `try_init` rather than `init`: a second call (a test, say) is a no-op
    // rather than a panic. It also installs the `log` -> `tracing` bridge.
    let _ = if is_json(env::var("AWS_LAMBDA_LOG_FORMAT").ok().as_deref()) {
        builder.json().flatten_event(true).try_init()
    } else {
        builder.try_init()
    };
}

/// The filter `RUST_LOG` asks for, if it names any directives. An empty value
/// parses to a filter that enables nothing, which would silence the function.
fn env_filter(rust_log: Option<&str>) -> Option<EnvFilter> {
    let rust_log = rust_log.filter(|v| !v.trim().is_empty())?;

    EnvFilter::try_new(rust_log).ok()
}

fn is_json(log_format: Option<&str>) -> bool {
    log_format.is_some_and(|f| f.eq_ignore_ascii_case("json"))
}

fn filter_directives(app_name: &str, calling_module: &str, verbosity: Verbosity) -> String {
    let level = match verbosity {
        Verbosity::Trace => "trace",
        Verbosity::Debug => "debug",
        Verbosity::Info => "info",
    };

    // The runtime opens the span carrying `requestId` at `Info`; under the
    // `warn` cap it would be disabled and no line would carry the request ID.
    format!(
        "warn,lambda_runtime::layers::trace=info,{app_name}={level},{calling_module}={level},{}={level}",
        env!("CARGO_CRATE_NAME")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use lambda_runtime::LambdaEvent;
    use serde_json::{Value, json};

    #[test]
    fn test_run_accepts_a_json_handler() {
        async fn handler(_event: LambdaEvent<Value>) -> Result<Value, lambda_runtime::Error> {
            Ok(json!({}))
        }

        // Constructing the future is the assertion: it proves the generic
        // bounds accept the handler shape every consumer uses. Awaiting it
        // would start polling the Lambda runtime API.
        let _future = run("app", module_path!(), false, handler);
    }

    #[test]
    fn test_run_accepts_a_typed_handler() {
        async fn handler(event: LambdaEvent<String>) -> Result<String, lambda_runtime::Error> {
            Ok(event.payload)
        }

        let _future = run("app", module_path!(), 2, handler);
    }

    #[test]
    fn test_run_accepts_a_closure_over_shared_state() {
        async fn handler(
            state: &str,
            _event: LambdaEvent<Value>,
        ) -> Result<Value, lambda_runtime::Error> {
            Ok(json!({ "state": state }))
        }

        let state = String::from("built once");
        let _future = run("app", module_path!(), false, |event| handler(&state, event));
    }

    #[test]
    fn test_filter_applies_the_level_to_the_app_and_caps_the_rest() {
        assert_eq!(
            filter_directives("app", "lambda", Verbosity::Info),
            "warn,lambda_runtime::layers::trace=info,app=info,lambda=info,jluszcz_rust_utils=info"
        );
    }

    #[test]
    fn test_filter_follows_verbosity() {
        assert!(filter_directives("app", "lambda", Verbosity::Trace).contains("app=trace"));
    }

    #[test]
    fn test_filter_directives_parse() {
        // A malformed directive is dropped silently by EnvFilter::new, which
        // would quietly turn logging off for the app.
        let directives = filter_directives("app", "lambda", Verbosity::Debug);

        assert!(EnvFilter::try_new(&directives).is_ok(), "{directives}");
    }

    #[test]
    fn test_empty_rust_log_falls_back_to_the_default_filter() {
        assert!(env_filter(None).is_none());
        assert!(env_filter(Some("")).is_none());
        assert!(env_filter(Some("  ")).is_none());
        assert!(env_filter(Some("debug")).is_some());
    }

    #[test]
    fn test_json_format_is_case_insensitive() {
        assert!(is_json(Some("JSON")));
        assert!(is_json(Some("json")));
    }

    #[test]
    fn test_text_is_the_default_format() {
        assert!(!is_json(None));
        assert!(!is_json(Some("Text")));
    }
}
