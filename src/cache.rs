//! An on-disk cache for query responses, keyed by date.
//!
//! Intended for data that changes at most daily and is expensive or rate-limited
//! to fetch — the cache file lives in the system temp directory, so it survives
//! repeated runs on one machine but nothing more.

use anyhow::{Context, Result};
use chrono::Utc;
use log::{debug, warn};
use serde::de::DeserializeOwned;
use std::env;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::fs;

/// Distinguishes concurrent writes within one process, which share a PID.
static PARTIAL_WRITE_ID: AtomicU64 = AtomicU64::new(0);

/// Whether [`try_cached_query`] should consult and populate the on-disk cache.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum CacheMode {
    /// Read from the cache when it holds today's data, and write to it after a
    /// successful query.
    Enabled,
    /// Always query, and leave the cache untouched.
    Disabled,
}

impl CacheMode {
    fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

impl From<bool> for CacheMode {
    fn from(value: bool) -> Self {
        if value { Self::Enabled } else { Self::Disabled }
    }
}

/// Returns a date-stamped cache path in the system temp directory.
///
/// The path has the form `$TMPDIR/<name>.YYYYMMDD.json`, where the date
/// is today's UTC date. A new path is returned each calendar day, which
/// naturally expires the previous day's cache.
pub fn dated_cache_path(name: &str) -> PathBuf {
    let mut path = env::temp_dir();
    path.push(format!(
        "{}.{}.json",
        name,
        Utc::now().date_naive().format("%Y%m%d")
    ));
    path
}

/// Cache-aside helper: returns cached content if present, otherwise calls `query`,
/// writes the result to `cache_path`, and returns it.
///
/// When `mode` is [`CacheMode::Disabled`] the cache is bypassed entirely — no read or write occurs.
///
/// A failed cache write is logged and the response still returned: the caller has
/// the data it asked for, and the only cost is that the next call queries again.
pub async fn try_cached_query<F>(
    mode: CacheMode,
    cache_path: &Path,
    query: impl FnOnce() -> F,
) -> Result<String>
where
    F: Future<Output = Result<String>>,
{
    match try_cached(mode, cache_path).await? {
        Some(cached) => Ok(cached),
        None => {
            let response = query().await?;
            write_cache_or_warn(mode, cache_path, &response).await;
            Ok(response)
        }
    }
}

/// [`try_cached_query`] followed by JSON deserialization into `T`.
///
/// The cache still holds the raw response text, not `T` — so a change to `T`
/// doesn't invalidate cache files, and the cached bytes stay readable.
///
/// A response is parsed before it is cached, so one that isn't valid JSON for `T`
/// is an error for this call only and the next call queries again.
///
/// A cache file containing malformed JSON produces an error rather than a fresh
/// query. Delete the file to recover; the date-stamped paths from
/// [`dated_cache_path`] clear themselves the following day.
pub async fn try_cached_query_json<T, F>(
    mode: CacheMode,
    cache_path: &Path,
    query: impl FnOnce() -> F,
) -> Result<T>
where
    T: DeserializeOwned,
    F: Future<Output = Result<String>>,
{
    if let Some(cached) = try_cached(mode, cache_path).await? {
        return serde_json::from_str(&cached)
            .with_context(|| format!("Failed to parse JSON for cache entry: {cache_path:?}"));
    }

    let response = query().await?;
    let parsed = serde_json::from_str(&response).with_context(|| {
        format!("Failed to parse JSON response, not caching it as: {cache_path:?}")
    })?;
    write_cache_or_warn(mode, cache_path, &response).await;

    Ok(parsed)
}

async fn try_cached(mode: CacheMode, cache_path: &Path) -> Result<Option<String>> {
    if !mode.is_enabled() {
        return Ok(None);
    }

    match fs::read_to_string(cache_path).await {
        Ok(cached) => {
            debug!("Read cache file: {cache_path:?}");
            Ok(Some(cached))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("Failed to read cache file: {cache_path:?}")),
    }
}

async fn write_cache_or_warn(mode: CacheMode, cache_path: &Path, response: &str) {
    if let Err(e) = try_write_cache(mode, cache_path, response).await {
        warn!("Continuing without caching the response: {e:#}");
    }
}

async fn try_write_cache(mode: CacheMode, cache_path: &Path, response: &str) -> Result<()> {
    if mode.is_enabled() {
        debug!("Writing response to cache file: {cache_path:?}");

        // Written beside the target and renamed into place: a reader, or a
        // process killed mid-write, never sees a truncated file, which would
        // otherwise fail to parse until the date rolls over.
        let mut partial = cache_path.as_os_str().to_owned();
        partial.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            PARTIAL_WRITE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let partial = PathBuf::from(partial);

        let written = match fs::write(&partial, response).await {
            Ok(()) => fs::rename(&partial, cache_path)
                .await
                .with_context(|| format!("Failed to move cache file into place: {cache_path:?}")),
            Err(e) => Err(e).with_context(|| format!("Failed to write cache file: {partial:?}")),
        };

        if written.is_err() {
            let _ = fs::remove_file(&partial).await;
        }
        written?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, serde::Deserialize)]
    struct Holder {
        value: u32,
    }

    fn test_cache_path(name: &str) -> PathBuf {
        env::temp_dir().join(format!("jluszcz_rust_utils_test_{name}.json"))
    }

    #[test]
    fn test_dated_cache_path_is_in_temp_dir() {
        let path = dated_cache_path("app");
        assert_eq!(path.parent().unwrap(), env::temp_dir());
    }

    #[test]
    fn test_dated_cache_path_filename_format() {
        let path = dated_cache_path("myapp");
        let expected_date = Utc::now().date_naive().format("%Y%m%d").to_string();
        assert_eq!(
            path.file_name().unwrap().to_str().unwrap(),
            format!("myapp.{expected_date}.json")
        );
    }

    #[tokio::test]
    async fn test_try_cached_query_cache_disabled_does_not_write_file() {
        let path = test_cache_path("disabled");
        let _ = std::fs::remove_file(&path);

        let result = try_cached_query(CacheMode::Disabled, &path, || async {
            Ok("data".to_string())
        })
        .await
        .unwrap();

        assert_eq!(result, "data");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn test_try_cached_query_miss_calls_query_and_writes_cache() {
        let path = test_cache_path("miss");
        let _ = std::fs::remove_file(&path);

        let result = try_cached_query(CacheMode::Enabled, &path, || async {
            Ok("fresh".to_string())
        })
        .await
        .unwrap();

        assert_eq!(result, "fresh");

        // Verify the cache was populated: a second call should be a hit and
        // not invoke the query function.
        let cached = try_cached_query(CacheMode::Enabled, &path, || async {
            Err(anyhow::anyhow!("query should not be called on cache hit"))
        })
        .await
        .unwrap();

        assert_eq!(cached, "fresh");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_try_cached_query_leaves_no_partial_file_behind() {
        let path = test_cache_path("partial");
        let _ = std::fs::remove_file(&path);

        try_cached_query(CacheMode::Enabled, &path, || async {
            Ok("data".to_string())
        })
        .await
        .unwrap();

        let stem = path.file_name().unwrap().to_str().unwrap().to_owned();
        let leftovers: Vec<_> = std::fs::read_dir(env::temp_dir())
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|name| name.starts_with(&stem) && name.ends_with(".tmp"))
            .collect();

        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_try_cached_query_accepts_a_closure_that_moves_its_capture() {
        let path = test_cache_path("fn_once");
        let owned = "moved".to_string();

        // Consuming `owned` makes this closure FnOnce only.
        let result = try_cached_query(CacheMode::Disabled, &path, move || async move { Ok(owned) })
            .await
            .unwrap();

        assert_eq!(result, "moved");
    }

    #[tokio::test]
    async fn test_try_cached_query_json_hit_deserializes_cached_content() {
        let path = test_cache_path("json_hit");
        std::fs::write(&path, r#"{"value":7}"#).unwrap();

        let result: Holder = try_cached_query_json(CacheMode::Enabled, &path, || async {
            Err(anyhow::anyhow!("should not be called"))
        })
        .await
        .unwrap();

        assert_eq!(result.value, 7);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_try_cached_query_json_miss_deserializes_query_result() {
        let path = test_cache_path("json_miss");
        let _ = std::fs::remove_file(&path);

        let result: Holder = try_cached_query_json(CacheMode::Disabled, &path, || async {
            Ok(r#"{"value":42}"#.to_string())
        })
        .await
        .unwrap();

        assert_eq!(result.value, 42);
    }

    #[tokio::test]
    async fn test_try_cached_query_json_reports_malformed_content() {
        let path = test_cache_path("json_malformed");
        std::fs::write(&path, "not json").unwrap();

        let result = try_cached_query_json::<Holder, _>(CacheMode::Enabled, &path, || async {
            Ok(String::new())
        })
        .await;

        assert!(result.is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_try_cached_query_returns_the_response_when_the_cache_write_fails() {
        let path = test_cache_path("missing_dir").join("entry.json");

        let result = try_cached_query(CacheMode::Enabled, &path, || async {
            Ok("fresh".to_string())
        })
        .await
        .unwrap();

        assert_eq!(result, "fresh");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn test_try_cached_query_json_does_not_cache_a_malformed_response() {
        let path = test_cache_path("json_malformed_response");
        let _ = std::fs::remove_file(&path);

        let malformed = try_cached_query_json::<Holder, _>(CacheMode::Enabled, &path, || async {
            Ok("<html>".to_string())
        })
        .await;
        assert!(malformed.is_err());

        let recovered: Holder = try_cached_query_json(CacheMode::Enabled, &path, || async {
            Ok(r#"{"value":7}"#.to_string())
        })
        .await
        .unwrap();

        assert_eq!(recovered.value, 7);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_try_cached_query_hit_returns_cached_content() {
        let path = test_cache_path("hit");
        std::fs::write(&path, "cached").unwrap();

        let result = try_cached_query(CacheMode::Enabled, &path, || async {
            Err(anyhow::anyhow!("should not be called"))
        })
        .await
        .unwrap();

        assert_eq!(result, "cached");
        let _ = std::fs::remove_file(&path);
    }
}
