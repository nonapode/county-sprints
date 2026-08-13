use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    env,
    sync::{Arc, Mutex},
};
use tokio::sync::Semaphore;

const MAX_ACTIVE_REQUESTS_PER_TOKEN: usize = 5;

#[derive(Clone, Debug)]
pub struct TokenRequestLimiters {
    inner: Arc<Mutex<HashMap<[u8; 32], Arc<Semaphore>>>>,
}

impl Default for TokenRequestLimiters {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl TokenRequestLimiters {
    pub fn semaphore(&self, token: &str) -> Arc<Semaphore> {
        let digest = Sha256::digest(token.as_bytes());
        let key: [u8; 32] = digest.into();

        let mut limiters = self
            .inner
            .lock()
            .expect("token request limiter mutex poisoned");

        limiters
            .entry(key)
            .or_insert_with(|| {
                Arc::new(Semaphore::new(
                    MAX_ACTIVE_REQUESTS_PER_TOKEN,
                ))
            })
            .clone()
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub database_url: String,
    pub bind_address: String,

    pub intervals_base_url: String,
    pub intervals_api_key: Option<String>,
    pub intervals_athlete_id: String,

    pub intervals_client_id: Option<String>,
    pub intervals_client_secret: Option<String>,
    pub intervals_redirect_uri: Option<String>,
    pub intervals_webhook_secret: Option<String>,

    pub cookie_secure: bool,

    /// Shared per-credential concurrency limit for Intervals.icu requests.
    /// Each API/OAuth credential is limited to five active requests.
    pub intervals_request_limiters: TokenRequestLimiters,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        dotenvy::dotenv().ok();

        let database_url = required("DATABASE_URL")?;

        let bind_address =
            env::var("BIND_ADDRESS").unwrap_or_else(|_| "127.0.0.1:8080".to_string());

        let intervals_base_url =
            env::var("INTERVALS_BASE_URL").unwrap_or_else(|_| "https://intervals.icu".to_string());

        let intervals_api_key = optional("INTERVALS_API_KEY");

        let intervals_athlete_id =
            env::var("INTERVALS_ATHLETE_ID").unwrap_or_else(|_| "0".to_string());

        let intervals_client_id = optional("INTERVALS_CLIENT_ID");

        let intervals_client_secret = optional("INTERVALS_CLIENT_SECRET");

        let intervals_redirect_uri = optional("INTERVALS_REDIRECT_URI");

        let intervals_webhook_secret = optional("INTERVALS_WEBHOOK_SECRET");

        let cookie_secure = env::var("COOKIE_SECURE")
            .unwrap_or_else(|_| "false".to_string())
            .parse::<bool>()
            .context("COOKIE_SECURE must be true or false")?;

        Ok(Self {
            database_url,
            bind_address,

            intervals_base_url,
            intervals_api_key,
            intervals_athlete_id,

            intervals_client_id,
            intervals_client_secret,
            intervals_redirect_uri,
            intervals_webhook_secret,

            cookie_secure,

            intervals_request_limiters: TokenRequestLimiters::default(),
        })
    }
}

fn required(name: &str) -> Result<String> {
    let value = env::var(name).with_context(|| format!("{name} is not configured"))?;

    if value.trim().is_empty() {
        anyhow::bail!("{name} is empty");
    }

    Ok(value)
}

fn optional(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::TokenRequestLimiters;
    use std::sync::Arc;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn allows_at_most_five_active_requests_per_token() {
        let limiters = TokenRequestLimiters::default();
        let semaphore = limiters.semaphore("same-token");

        let mut permits = Vec::new();
        for _ in 0..5 {
            permits.push(
                semaphore
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("semaphore should be open"),
            );
        }

        let sixth = timeout(
            Duration::from_millis(20),
            semaphore.clone().acquire_owned(),
        )
        .await;

        assert!(sixth.is_err(), "sixth request must wait");

        drop(permits.pop());

        let sixth = timeout(
            Duration::from_millis(100),
            semaphore.acquire_owned(),
        )
        .await
        .expect("a freed permit should become available")
        .expect("semaphore should be open");

        drop(sixth);
    }

    #[test]
    fn different_tokens_get_independent_limiters() {
        let limiters = TokenRequestLimiters::default();
        let first = limiters.semaphore("token-a");
        let second = limiters.semaphore("token-b");

        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(first.available_permits(), 5);
        assert_eq!(second.available_permits(), 5);
    }
}
