//! HTTP query helpers: a shared client, retries with exponential backoff, and
//! typed JSON responses.

use anyhow::{Context, Result};
use backon::{ExponentialBuilder, Retryable};
use log::trace;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{Client, Method, RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::sync::OnceLock;
use std::time::Duration;

static HTTP_CLIENT: OnceLock<Client> = OnceLock::new();

/// How much of an error response body to keep in the error message. Enough to
/// carry a typical API error payload, bounded so a server that returns an HTML
/// page doesn't dump it into the logs.
const MAX_ERROR_BODY_LEN: usize = 1024;

/// The most time [`send`] spends waiting, across all its retries, once a server
/// sends `Retry-After`. A server asking for more won't be ready within a
/// request's useful life — a Lambda's timeout, a person at a prompt — so the
/// error is returned rather than slept on.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(10);

/// Returns a shared singleton [`reqwest::Client`] configured for API requests.
///
/// The client is initialized once with a 30s request timeout, 10s connect timeout,
/// 90s pool idle timeout, a per-host connection limit of 10, and gzip decompression.
pub fn http_client() -> Result<&'static Client> {
    if let Some(client) = HTTP_CLIENT.get() {
        return Ok(client);
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(10)
        .gzip(true)
        .build()
        .context("Failed to create HTTP client")?;
    Ok(HTTP_CLIENT.get_or_init(|| client))
}

/// A failed attempt, tagged with whether retrying it could plausibly help.
///
/// `backon`'s retry predicate sees only the error, so the transient/permanent
/// decision has to be made where the status code is still in hand rather than
/// recovered from the error afterwards.
#[derive(Debug)]
enum QueryError {
    Transient {
        error: anyhow::Error,
        /// The server's `Retry-After`, when it sent one in delta-seconds form.
        retry_after: Option<Duration>,
    },
    Permanent(anyhow::Error),
}

impl QueryError {
    fn transient(error: anyhow::Error) -> Self {
        Self::Transient {
            error,
            retry_after: None,
        }
    }

    fn is_transient(&self) -> bool {
        matches!(self, Self::Transient { .. })
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Transient { retry_after, .. } => *retry_after,
            Self::Permanent(_) => None,
        }
    }
}

impl From<QueryError> for anyhow::Error {
    fn from(value: QueryError) -> Self {
        match value {
            QueryError::Transient { error, .. } | QueryError::Permanent(error) => error,
        }
    }
}

/// A non-2xx response, as the error [`send`] returns for it.
///
/// Reach it with `anyhow::Error::downcast_ref::<HttpError>()` to branch on the
/// status — a 409 that means "already created", say — instead of matching on
/// the message text.
#[derive(Debug)]
pub struct HttpError {
    /// The response's status.
    pub status: StatusCode,
    /// The URL the request went to, without its query string, which can hold
    /// an API key.
    pub url: reqwest::Url,
    /// The response body, truncated to a bounded length.
    pub body: String,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {} from {}: {}", self.status, self.url, self.body)
    }
}

impl std::error::Error for HttpError {}

fn is_transient_status(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
}

fn truncate_body(mut body: String) -> String {
    if body.len() <= MAX_ERROR_BODY_LEN {
        return body;
    }

    // Walk back to a char boundary so multi-byte characters aren't split.
    let mut end = MAX_ERROR_BODY_LEN;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }

    body.truncate(end);
    body.push_str("... [truncated]");
    body
}

/// `Retry-After` in its delta-seconds form. The HTTP-date form is ignored, and
/// the ordinary backoff applies instead: the APIs this crate talks to send
/// seconds.
fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let seconds = headers
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;

    Some(Duration::from_secs(seconds))
}

/// The wait before the next attempt: the backoff's, stretched to the server's
/// `Retry-After` when it asked for longer, or `None` to stop — when the backoff
/// is exhausted, or when the wait would take the total already `waited` past
/// [`MAX_RETRY_AFTER`]. The budget is cumulative because each retry can be
/// answered with another `Retry-After`.
fn next_delay(error: &QueryError, backoff: Option<Duration>, waited: Duration) -> Option<Duration> {
    let backoff = backoff?;

    match error.retry_after() {
        None => Some(backoff),
        Some(wait) => {
            let delay = wait.max(backoff);
            (waited + delay <= MAX_RETRY_AFTER).then_some(delay)
        }
    }
}

fn backoff() -> ExponentialBuilder {
    ExponentialBuilder::new()
        .with_min_delay(Duration::from_millis(100))
        .with_max_delay(Duration::from_secs(2))
        .with_max_times(3)
        .with_jitter()
}

/// Turns a non-2xx response into an error carrying the response body.
///
/// `reqwest`'s own `error_for_status` discards the body, which is where APIs
/// put the explanation of *why* the request was rejected.
async fn check_status(response: Response) -> Result<Response, QueryError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }

    let url = redacted(response.url().clone());
    let retry_after = parse_retry_after(response.headers());
    let body = truncate_body(response.text().await.unwrap_or_default());
    let error = anyhow::Error::new(HttpError { status, url, body });

    if is_transient_status(status) {
        Err(QueryError::Transient { error, retry_after })
    } else {
        Err(QueryError::Permanent(error))
    }
}

async fn send_once(request: RequestBuilder) -> Result<Response, QueryError> {
    // A transport error means the request never got a verdict, so it's always
    // worth another attempt.
    let response = request.send().await.map_err(|mut e| {
        if let Some(url) = e.url_mut() {
            url.set_query(None);
        }
        QueryError::transient(e.into())
    })?;

    check_status(response).await
}

/// The URL without its query string. Errors get logged, and some APIs take
/// their key as a query parameter (AccuWeather's `apikey`).
fn redacted(mut url: reqwest::Url) -> reqwest::Url {
    url.set_query(None);
    url
}

/// Whether re-sending a request with this method is safe.
///
/// POST and PATCH are excluded: a 5xx can arrive after the server already
/// committed the write, so a retry would apply it twice.
fn is_idempotent(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET | Method::HEAD | Method::PUT | Method::DELETE | Method::OPTIONS | Method::TRACE
    )
}

/// Sends a request, retrying with exponential backoff when that is safe, using
/// the shared client's connection pool if the request was built from
/// [`http_client`].
///
/// Retries up to 3 times with 100ms base delay, 2s max delay, and jitter, and
/// cover transport errors and transient HTTP responses (5xx, 429). A
/// `Retry-After` in seconds stretches the wait to match, up to 10s across all
/// retries; a server asking for longer gets its error returned instead. Other
/// non-2xx responses are returned immediately. Either way the error carries the response body,
/// truncated to a bounded length.
///
/// A request is sent exactly once, with no retry, when either:
///
/// - its method isn't idempotent (POST, PATCH), because a 5xx can arrive after
///   the write already committed — retrying a create would produce a duplicate;
/// - its body can't be replayed (a stream), because a retry would resume from a
///   partially consumed body.
///
/// A caller whose POST *is* safe to repeat — because the endpoint takes an
/// idempotency key, say — should drive [`http_client`] and this crate's retry
/// policy itself rather than reaching for a blanket opt-out here.
pub async fn send(request: RequestBuilder) -> Result<Response> {
    // Both conditions in one: a replayable body *and* a method that's safe to
    // repeat.
    let retryable = request
        .try_clone()
        .and_then(|attempt| attempt.build().ok())
        .is_some_and(|built| is_idempotent(built.method()));

    if !retryable {
        return Ok(send_once(request).await?);
    }

    let mut waited = Duration::ZERO;
    let response = (|| async {
        let attempt = request
            .try_clone()
            .expect("cloneability was checked before the retry loop");
        send_once(attempt).await
    })
    .retry(backoff())
    .when(QueryError::is_transient)
    .adjust(|error, backoff| {
        let delay = next_delay(error, backoff, waited)?;
        waited += delay;
        Some(delay)
    })
    .await?;

    Ok(response)
}

/// Performs an HTTP GET request with exponential-backoff retry.
///
/// Sets `Accept: application/json` and `Accept-Encoding: gzip` headers and
/// serializes query parameters. See [`send`] for the retry and error behavior.
pub async fn http_get<T>(url: &str, params: &T) -> Result<String>
where
    T: Serialize + ?Sized,
{
    let client = http_client()?;

    // Parse here rather than letting `send` do it: reqwest's builder error
    // names the parse failure but not the URL that caused it, and this is the
    // last point at which we still have it. Errors from `send` already carry
    // the URL, so they need no further context.
    let parsed = reqwest::Url::parse(url).with_context(|| format!("Invalid request URL: {url}"))?;

    let request = client
        .request(Method::GET, parsed)
        .header("Accept", "application/json")
        .header("Accept-Encoding", "gzip")
        .query(params);

    let response = send(request)
        .await?
        .text()
        .await
        .context("Failed to read response body")?;

    trace!("{response}");

    Ok(response)
}

/// [`http_get`] followed by JSON deserialization into `T`.
///
/// Use this when the raw body isn't needed; [`http_get`] remains the right call
/// when the response is cached as text or inspected before parsing.
pub async fn http_get_json<T, P>(url: &str, params: &P) -> Result<T>
where
    T: DeserializeOwned,
    P: Serialize + ?Sized,
{
    let body = http_get(url, params).await?;

    serde_json::from_str(&body).with_context(|| format!("Failed to parse JSON response from {url}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Serves one canned response per connection, counting how many requests
    /// arrived — which is how the retry behavior is actually observable.
    fn serve(status_line: &str, body: &str) -> (String, Arc<AtomicUsize>) {
        serve_with_headers(status_line, "", body)
    }

    /// [`serve`], with `headers` (each ending in `\r\n`) added to the response.
    fn serve_with_headers(
        status_line: &str,
        headers: &str,
        body: &str,
    ) -> (String, Arc<AtomicUsize>) {
        let response = format!(
            "HTTP/1.1 {status_line}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let url = format!("http://{}", listener.local_addr().expect("local addr"));

        let requests = Arc::new(AtomicUsize::new(0));
        let served = Arc::clone(&requests);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                served.fetch_add(1, Ordering::SeqCst);
                let _ = stream.read(&mut [0u8; 1024]);
                let _ = stream.write_all(response.as_bytes());
            }
        });

        (url, requests)
    }

    #[tokio::test]
    async fn test_send_error_carries_response_body() {
        let (url, requests) = serve("404 Not Found", "no such widget");

        let error = send(http_client().unwrap().get(&url))
            .await
            .expect_err("404 should be an error");

        let message = format!("{error}");
        assert!(message.contains("404"), "{message}");
        assert!(message.contains("no such widget"), "{message}");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_send_error_exposes_the_status() {
        let (url, _) = serve("409 Conflict", "already exists");

        let error = send(http_client().unwrap().get(&url))
            .await
            .expect_err("409 should be an error");

        let http = error.downcast_ref::<HttpError>().expect("an HttpError");
        assert_eq!(http.status, StatusCode::CONFLICT);
        assert_eq!(http.body, "already exists");
    }

    #[tokio::test]
    async fn test_send_error_omits_the_query_string() {
        let (url, _) = serve("403 Forbidden", "bad key");

        let error = send(http_client().unwrap().get(format!("{url}?apikey=SECRET")))
            .await
            .expect_err("403 should be an error");

        assert!(!format!("{error:#}").contains("SECRET"), "{error:#}");
    }

    #[tokio::test]
    async fn test_transport_error_omits_the_query_string() {
        // Nothing listens on port 1, so the connection is refused.
        let error = send(
            http_client()
                .unwrap()
                .get("http://127.0.0.1:1/?apikey=SECRET"),
        )
        .await
        .expect_err("nothing should be listening");

        assert!(!format!("{error:#}").contains("SECRET"), "{error:#}");
    }

    #[tokio::test]
    async fn test_send_does_not_retry_client_errors() {
        let (url, requests) = serve("400 Bad Request", "malformed");

        let _ = send(http_client().unwrap().get(&url)).await;

        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_send_retries_server_errors() {
        let (url, requests) = serve("503 Service Unavailable", "try later");

        let error = send(http_client().unwrap().get(&url))
            .await
            .expect_err("503 should exhaust retries and fail");

        assert!(format!("{error}").contains("503"));
        // The initial attempt plus three retries.
        assert_eq!(requests.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn test_send_does_not_retry_a_post() {
        let (url, requests) = serve("503 Service Unavailable", "try later");

        let _ = send(http_client().unwrap().post(&url)).await;

        // A 5xx can arrive after the server committed the write, so retrying a
        // create would produce a duplicate.
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_send_does_not_retry_a_patch() {
        let (url, requests) = serve("503 Service Unavailable", "try later");

        let _ = send(http_client().unwrap().patch(&url)).await;

        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_send_retries_idempotent_mutations() {
        let (put_url, put_requests) = serve("503 Service Unavailable", "try later");
        let (delete_url, delete_requests) = serve("503 Service Unavailable", "try later");

        let _ = send(http_client().unwrap().put(&put_url)).await;
        let _ = send(http_client().unwrap().delete(&delete_url)).await;

        assert_eq!(put_requests.load(Ordering::SeqCst), 4);
        assert_eq!(delete_requests.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn test_send_returns_success_response() {
        let (url, requests) = serve("200 OK", r#"{"ok":true}"#);

        let body = send(http_client().unwrap().get(&url))
            .await
            .expect("200 should succeed")
            .text()
            .await
            .expect("body");

        assert_eq!(body, r#"{"ok":true}"#);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_http_get_names_the_url_only_once() {
        let (url, _) = serve("404 Not Found", "gone");

        let error = http_get(&url, &[("a", "b")])
            .await
            .expect_err("404 should be an error");

        // `send` already names the URL; wrapping it again here produced
        // "HTTP request failed for <url>: HTTP 404 from <url>: ...".
        let message = format!("{error:#}");
        assert_eq!(message.matches("HTTP 404").count(), 1, "{message}");
        assert!(!message.contains("HTTP request failed for"), "{message}");
    }

    #[tokio::test]
    async fn test_http_get_reports_an_unusable_url() {
        let error = http_get("not a url", &[("a", "b")])
            .await
            .expect_err("a malformed URL should be an error");

        // reqwest's own builder error says only "relative URL without a base",
        // which doesn't say *which* URL was wrong.
        let message = format!("{error:#}");
        assert!(message.contains("not a url"), "{message}");
    }

    #[tokio::test]
    async fn test_send_honors_a_short_retry_after() {
        let (url, requests) =
            serve_with_headers("429 Too Many Requests", "Retry-After: 0\r\n", "slow down");

        let _ = send(http_client().unwrap().get(&url)).await;

        assert_eq!(requests.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn test_send_gives_up_on_a_long_retry_after() {
        let (url, requests) =
            serve_with_headers("503 Service Unavailable", "Retry-After: 120\r\n", "down");

        let error = send(http_client().unwrap().get(&url))
            .await
            .expect_err("should give up");

        // Waiting two minutes would outlast any caller here; the error, with
        // the server's explanation, is more useful.
        assert!(format!("{error}").contains("503"));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    fn transient_after(retry_after: Option<Duration>) -> QueryError {
        QueryError::Transient {
            error: anyhow!("HTTP 429"),
            retry_after,
        }
    }

    #[test]
    fn test_next_delay_keeps_the_backoff_without_retry_after() {
        let backoff = Some(Duration::from_millis(100));

        assert_eq!(
            next_delay(&transient_after(None), backoff, Duration::ZERO),
            backoff
        );
    }

    #[test]
    fn test_next_delay_stretches_to_retry_after() {
        let delay = next_delay(
            &transient_after(Some(Duration::from_secs(3))),
            Some(Duration::from_millis(100)),
            Duration::ZERO,
        );

        assert_eq!(delay, Some(Duration::from_secs(3)));
    }

    #[test]
    fn test_next_delay_never_shortens_the_backoff() {
        let backoff = Some(Duration::from_secs(1));

        assert_eq!(
            next_delay(
                &transient_after(Some(Duration::ZERO)),
                backoff,
                Duration::ZERO
            ),
            backoff
        );
    }

    #[test]
    fn test_next_delay_stops_when_the_backoff_is_exhausted() {
        assert_eq!(
            next_delay(
                &transient_after(Some(Duration::from_secs(1))),
                None,
                Duration::ZERO
            ),
            None
        );
    }

    #[test]
    fn test_next_delay_stops_when_retry_after_exceeds_the_budget() {
        assert_eq!(
            next_delay(
                &transient_after(Some(Duration::from_secs(120))),
                Some(Duration::from_millis(100)),
                Duration::ZERO,
            ),
            None
        );
    }

    #[test]
    fn test_next_delay_counts_earlier_waits_against_the_budget() {
        let error = transient_after(Some(Duration::from_secs(6)));
        let backoff = Some(Duration::from_millis(100));

        assert_eq!(
            next_delay(&error, backoff, Duration::ZERO),
            Some(Duration::from_secs(6))
        );
        assert_eq!(next_delay(&error, backoff, Duration::from_secs(6)), None);
    }

    #[test]
    fn test_parse_retry_after_reads_seconds() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "7".parse().unwrap());

        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(7)));
    }

    #[test]
    fn test_parse_retry_after_ignores_an_http_date() {
        let mut headers = HeaderMap::new();
        headers.insert(
            RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );

        assert_eq!(parse_retry_after(&headers), None);
    }

    #[test]
    fn test_http_client_returns_ok() {
        assert!(http_client().is_ok());
    }

    #[test]
    fn test_http_client_is_singleton() {
        let a = http_client().unwrap() as *const Client;
        let b = http_client().unwrap() as *const Client;
        assert_eq!(a, b);
    }

    #[test]
    fn test_idempotent_methods_are_retryable() {
        for method in [
            Method::GET,
            Method::HEAD,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
            Method::TRACE,
        ] {
            assert!(is_idempotent(&method), "{method} should be retryable");
        }
    }

    #[test]
    fn test_write_methods_are_not_retryable() {
        for method in [Method::POST, Method::PATCH] {
            assert!(!is_idempotent(&method), "{method} should not be retryable");
        }
    }

    #[test]
    fn test_server_errors_are_transient() {
        assert!(is_transient_status(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(is_transient_status(StatusCode::BAD_GATEWAY));
        assert!(is_transient_status(StatusCode::SERVICE_UNAVAILABLE));
    }

    #[test]
    fn test_too_many_requests_is_transient() {
        assert!(is_transient_status(StatusCode::TOO_MANY_REQUESTS));
    }

    #[test]
    fn test_client_errors_are_permanent() {
        assert!(!is_transient_status(StatusCode::NOT_FOUND));
        assert!(!is_transient_status(StatusCode::BAD_REQUEST));
        assert!(!is_transient_status(StatusCode::UNAUTHORIZED));
    }

    #[test]
    fn test_short_body_is_not_truncated() {
        assert_eq!(truncate_body("nope".to_string()), "nope");
    }

    #[test]
    fn test_long_body_is_truncated() {
        let truncated = truncate_body("x".repeat(MAX_ERROR_BODY_LEN * 2));

        assert!(truncated.starts_with(&"x".repeat(MAX_ERROR_BODY_LEN)));
        assert!(truncated.ends_with("[truncated]"));
    }

    #[test]
    fn test_truncation_respects_char_boundaries() {
        // A multi-byte character straddling the limit must not be split, which
        // would panic on a naive byte slice.
        let body = "é".repeat(MAX_ERROR_BODY_LEN);

        let truncated = truncate_body(body);

        assert!(truncated.ends_with("[truncated]"));
    }
}
