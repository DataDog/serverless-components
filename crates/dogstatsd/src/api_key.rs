use std::fmt::Debug;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{future::Future, pin::Pin};
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, warn};

pub type ApiKeyResolverFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<String>> + Send>> + Send + Sync>;

/// Why a resolver could not return an API key. The message is written to the logs, so it must not
/// contain the key or any other secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyResolveError {
    /// The failure may go away on its own (timeout, throttling, 5xx). The factory keeps using the
    /// last key it loaded.
    Transient(String),
    /// The failure will not go away until someone changes something (secret deleted, access
    /// removed, empty secret). The factory stops using the last key it loaded.
    Permanent(String),
}

pub type FallibleApiKeyResolverFn = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<String, ApiKeyResolveError>> + Send>>
        + Send
        + Sync,
>;

#[derive(Default)]
pub struct ApiKeyState {
    api_key: Option<String>,
    last_load_time: Option<Instant>,
}

pub enum ApiKeyFactory {
    Static(String),
    Dynamic {
        resolver_fn: FallibleApiKeyResolverFn,
        // How often to reload the api key. If None, the api key will only be loaded once.
        // Reload checks only happen on reads of the api key.
        reload_interval: Option<Duration>,
        api_key_state: Arc<RwLock<ApiKeyState>>,
        // Held while a caller loads the api key, so only one loads at a time. A cancelled load
        // releases it, so the next caller takes over.
        load_lock: Mutex<()>,
    },
}

impl ApiKeyFactory {
    /// Create a new `ApiKeyFactory` with a static API key.
    pub fn new(api_key: &str) -> Self {
        Self::Static(api_key.to_string())
    }

    /// Create a new `ApiKeyFactory` with a dynamic API key resolver function.
    ///
    /// A `None` from the resolver is treated as a transient failure.
    pub fn new_from_resolver(
        resolver_fn: ApiKeyResolverFn,
        reload_interval: Option<Duration>,
    ) -> Self {
        Self::new_from_fallible_resolver(
            Arc::new(move || {
                let resolve = resolver_fn();
                Box::pin(async move {
                    resolve.await.ok_or_else(|| {
                        ApiKeyResolveError::Transient("the resolver returned no API key".into())
                    })
                })
            }),
            reload_interval,
        )
    }

    /// Create a new `ApiKeyFactory` with a resolver that says why it could not load the key.
    pub fn new_from_fallible_resolver(
        resolver_fn: FallibleApiKeyResolverFn,
        reload_interval: Option<Duration>,
    ) -> Self {
        if let Some(reload_interval) = reload_interval {
            debug!(
                "Creating ApiKeyFactory with reload interval: {:?}",
                reload_interval
            );
        }
        Self::Dynamic {
            resolver_fn,
            reload_interval,
            api_key_state: Arc::new(RwLock::new(ApiKeyState::default())),
            load_lock: Mutex::new(()),
        }
    }

    pub async fn get_api_key(&self) -> Option<String> {
        match self {
            Self::Static(api_key) => Some(api_key.clone()),
            Self::Dynamic {
                resolver_fn,
                api_key_state,
                load_lock,
                ..
            } => {
                if self.should_load_api_key().await {
                    // Before the first attempt there is no key to return, so wait for the load in
                    // progress. After it, return the current key while another caller reloads.
                    let first_load = api_key_state.read().await.last_load_time.is_none();
                    let guard = if first_load {
                        Some(load_lock.lock().await)
                    } else {
                        load_lock.try_lock().ok()
                    };
                    // Check again: the caller that held the lock may have just loaded the key.
                    if guard.is_some() && self.should_load_api_key().await {
                        let result = (resolver_fn)().await;
                        let mut state = api_key_state.write().await;
                        match result {
                            // The reload worked: use the new key.
                            Ok(api_key) => state.api_key = Some(api_key),
                            // The failure may pass (timeout, throttling): keep sending with
                            // the key we already have.
                            Err(ApiKeyResolveError::Transient(reason)) => {
                                if state.api_key.is_some() {
                                    warn!(
                                        "API key reload failed, keeping the previous key: {reason}"
                                    );
                                } else {
                                    warn!("API key load failed: {reason}");
                                }
                            }
                            // The failure will not pass on its own (secret deleted, access
                            // removed): stop using the old key.
                            Err(ApiKeyResolveError::Permanent(reason)) => {
                                if state.api_key.is_some() {
                                    warn!(
                                        "API key reload failed permanently, dropping the previous key: {reason}"
                                    );
                                } else {
                                    warn!("API key load failed permanently: {reason}");
                                }
                                state.api_key = None;
                            }
                        }
                        // Record the attempt even when it failed, so the callers waiting for the
                        // lock do not load again, and the next attempt happens after the reload
                        // interval.
                        state.last_load_time = Some(Instant::now());
                    }
                }

                api_key_state.read().await.api_key.clone()
            }
        }
    }

    async fn should_load_api_key(&self) -> bool {
        match self {
            Self::Static(_) => false,
            Self::Dynamic {
                reload_interval,
                api_key_state,
                ..
            } => {
                match api_key_state.read().await.last_load_time {
                    // Initial load
                    None => true,
                    // Not initial load
                    Some(last_load_time) => {
                        match *reload_interval {
                            // User's configuration says do not reload
                            None => false,
                            // Reload only if it has been longer than reload interval since last load
                            Some(reload_interval) => {
                                Instant::now() > last_load_time + reload_interval
                            }
                        }
                    }
                }
            }
        }
    }
}

impl Debug for ApiKeyFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ApiKeyFactory")
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn test_new() {
        let api_key_factory = ApiKeyFactory::new("mock-api-key");
        assert_eq!(
            api_key_factory.get_api_key().await,
            Some("mock-api-key".to_string())
        );
    }

    #[tokio::test]
    async fn test_resolver_no_reload() {
        let api_key_factory = Arc::new(ApiKeyFactory::new_from_resolver(
            Arc::new(move || {
                let api_key = "mock-api-key".to_string();
                Box::pin(async move { Some(api_key) })
            }),
            None,
        ));
        assert_eq!(
            api_key_factory.get_api_key().await,
            Some("mock-api-key".to_string()),
        );
    }

    #[tokio::test]
    async fn test_resolver_with_reload() {
        let counter = Arc::new(RwLock::new(0));
        let counter_clone = counter.clone();

        // Return different api keys on each call
        let api_key_factory = Arc::new(ApiKeyFactory::new_from_resolver(
            Arc::new(move || {
                let counter = counter_clone.clone();
                Box::pin(async move {
                    let mut count = counter.write().await;
                    *count += 1;
                    Some(format!("mock-api-key-{}", *count))
                })
            }),
            Some(Duration::from_millis(1)),
        ));

        // First call - should return "mock-api-key-1"
        let first_key = api_key_factory.get_api_key().await;
        assert_eq!(first_key, Some("mock-api-key-1".to_string()));

        // Sleep for 1 millisecond to allow reload
        tokio::time::sleep(Duration::from_millis(1)).await;

        // Second call - should return "mock-api-key-2" (after reload)
        let second_key = api_key_factory.get_api_key().await;
        assert_eq!(second_key, Some("mock-api-key-2".to_string()));
    }

    #[tokio::test]
    async fn test_resolver_keeps_last_key_when_reload_fails() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        // The first call returns a key, every later call fails.
        let factory = ApiKeyFactory::new_from_resolver(
            Arc::new(move || {
                let first = calls_clone.fetch_add(1, Ordering::SeqCst) == 0;
                Box::pin(async move { first.then(|| "key-1".to_string()) })
            }),
            Some(Duration::from_millis(1)),
        );

        assert_eq!(factory.get_api_key().await, Some("key-1".to_string()));
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(factory.get_api_key().await, Some("key-1".to_string()));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "the reload should have run"
        );
    }

    #[tokio::test]
    async fn test_callers_wait_for_the_first_load() {
        let calls = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let (calls_clone, release_clone) = (calls.clone(), release.clone());
        let factory = Arc::new(ApiKeyFactory::new_from_resolver(
            Arc::new(move || {
                calls_clone.fetch_add(1, Ordering::SeqCst);
                let release = release_clone.clone();
                Box::pin(async move {
                    release.notified().await;
                    Some("key-1".to_string())
                })
            }),
            None,
        ));

        let callers: Vec<_> = (0..2)
            .map(|_| {
                let factory = factory.clone();
                tokio::spawn(async move { factory.get_api_key().await })
            })
            .collect();
        // Both callers are inside get_api_key before the load finishes.
        tokio::time::sleep(Duration::from_millis(10)).await;
        release.notify_one();

        for caller in callers {
            assert_eq!(caller.await.unwrap(), Some("key-1".to_string()));
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "only one caller should load"
        );
    }

    #[tokio::test]
    async fn test_cancelled_first_load_lets_the_next_call_load() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        // The first load never finishes, the second returns a key.
        let factory = ApiKeyFactory::new_from_resolver(
            Arc::new(move || {
                let first = calls_clone.fetch_add(1, Ordering::SeqCst) == 0;
                Box::pin(async move {
                    if first {
                        std::future::pending::<()>().await;
                    }
                    Some("key-1".to_string())
                })
            }),
            None,
        );

        let cancelled =
            tokio::time::timeout(Duration::from_millis(10), factory.get_api_key()).await;
        assert!(cancelled.is_err(), "the first load should not finish");
        let next = tokio::time::timeout(Duration::from_secs(1), factory.get_api_key()).await;
        assert_eq!(
            next,
            Ok(Some("key-1".to_string())),
            "the next call should load the key, not wait for the cancelled load"
        );
    }

    /// Gives the results to a factory one reload at a time and returns the key after each one.
    async fn keys_after_each_reload(
        results: Vec<Result<&'static str, ApiKeyResolveError>>,
    ) -> Vec<Option<String>> {
        let count = results.len();
        let results = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(
            results,
        )));
        let factory = ApiKeyFactory::new_from_fallible_resolver(
            Arc::new(move || {
                let result = results.lock().unwrap().pop_front().unwrap();
                Box::pin(async move { result.map(String::from) })
            }),
            Some(Duration::from_millis(1)),
        );

        let mut keys = Vec::new();
        for _ in 0..count {
            tokio::time::sleep(Duration::from_millis(5)).await;
            keys.push(factory.get_api_key().await);
        }
        keys
    }

    fn key(value: &str) -> Option<String> {
        Some(value.to_string())
    }

    #[tokio::test]
    async fn test_transient_failures_keep_the_key() {
        let transient = || ApiKeyResolveError::Transient("timeout".into());
        let keys =
            keys_after_each_reload(vec![Ok("key-1"), Err(transient()), Err(transient())]).await;
        assert_eq!(keys, vec![key("key-1"); 3]);
    }

    #[tokio::test]
    async fn test_permanent_failure_drops_the_key() {
        let permanent = ApiKeyResolveError::Permanent("secret not found".into());
        let keys = keys_after_each_reload(vec![Ok("key-1"), Err(permanent), Ok("key-2")]).await;
        // The key is dropped on the permanent failure, and a later success restores it.
        assert_eq!(keys, vec![key("key-1"), None, key("key-2")]);
    }
}
