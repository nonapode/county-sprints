use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    env,
    sync::{Arc, Mutex},
};
use tokio::time::{Duration, Instant, sleep_until};

/// Intervals.icu currently enforces an additional limit of ten calls per
/// second per source IP address. We pace request starts at 100 ms intervals
/// so this application never intentionally exceeds that limit.
const IP_REQUEST_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug)]
pub struct IntervalsRateLimiters {
    inner: Arc<RateLimiterState>,
}

#[derive(Debug)]
struct RateLimiterState {
    /// One global pacing gate because all credentials used by this process
    /// originate from the same source IP.
    ip: Mutex<Option<Instant>>,

    /// Per-caller backoff. A 429 response supplies Retry-After; all
    /// subsequent requests using that credential wait until the server says
    /// the call may succeed again.
    caller_blocked_until: Mutex<HashMap<[u8; 32], Instant>>,
}

impl Default for IntervalsRateLimiters {
    fn default() -> Self {
        Self {
            inner: Arc::new(RateLimiterState {
                ip: Mutex::new(None),
                caller_blocked_until: Mutex::new(HashMap::new()),
            }),
        }
    }
}

impl IntervalsRateLimiters {
    /// Pace the next request for this process so request starts do not exceed
    /// ten per second from the application's source IP.
    pub async fn wait_for_ip_slot(&self) {
        let now = Instant::now();

        let wait_until = {
            let mut last = self
                .inner
                .ip
                .lock()
                .expect("Intervals IP limiter mutex poisoned");

            let next = match *last {
                Some(previous) => {
                    std::cmp::max(now, previous + IP_REQUEST_INTERVAL)
                }
                None => now,
            };

            *last = Some(next);
            next
        };

        sleep_until(wait_until).await;
    }

    /// Wait for a Retry-After backoff associated with this credential.
    pub async fn wait_for_caller(&self, caller: &str) {
        let key = caller_key(caller);
        let blocked_until = {
            let blocked = self
                .inner
                .caller_blocked_until
                .lock()
                .expect("Intervals credential limiter mutex poisoned");

            blocked.get(&key).copied()
        };

        if let Some(blocked_until) = blocked_until {
            let now = Instant::now();

            if blocked_until > now {
                sleep_until(blocked_until).await;
            }
        }
    }

    /// Block this credential for the supplied duration after a 429 response.
    /// Multiple concurrent 429s extend the block to the latest deadline.
    pub fn block_caller(&self, caller: &str, duration: Duration) {
        let key = caller_key(caller);
        let blocked_until = Instant::now() + duration;

        let mut blocked = self
            .inner
            .caller_blocked_until
            .lock()
            .expect("Intervals credential limiter mutex poisoned");

        blocked
            .entry(key)
            .and_modify(|current| {
                if blocked_until > *current {
                    *current = blocked_until;
                }
            })
            .or_insert(blocked_until);
    }
}

fn caller_key(caller: &str) -> [u8; 32] {
    let digest = Sha256::digest(caller.as_bytes());
    digest.into()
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

    /// Shared Intervals.icu rate-limit state. It applies to all clients
    /// created from this Config, including API-key and OAuth callers.
    pub intervals_rate_limiters: IntervalsRateLimiters,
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

            intervals_rate_limiters:
                IntervalsRateLimiters::default(),
        })
    }
}

fn required(name: &str) -> Result<String> {
    let value = env::var(name)
        .with_context(|| format!("{name} is not configured"))?;

    if value.trim().is_empty() {
        anyhow::bail!("{name} is empty");
    }

    Ok(value)
}

fn optional(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::IntervalsRateLimiters;
    use tokio::time::{Duration, Instant};

    #[tokio::test]
    async fn different_credentials_share_the_ip_limit() {
        let limiters = IntervalsRateLimiters::default();

        let start = Instant::now();

        for _ in 0..3 {
            limiters.wait_for_ip_slot().await;
        }

        assert!(
            Instant::now().duration_since(start) >= Duration::from_millis(190)
        );
    }

    #[tokio::test]
    async fn caller_backoff_is_independent() {
        let limiters = IntervalsRateLimiters::default();

        limiters.block_caller("caller-a", Duration::from_millis(80));

        let start = Instant::now();
        limiters.wait_for_caller("caller-a").await;
        assert!(
            Instant::now().duration_since(start) >= Duration::from_millis(70)
        );

        let start = Instant::now();
        limiters.wait_for_caller("caller-b").await;
        assert!(
            Instant::now().duration_since(start) < Duration::from_millis(40)
        );
    }
}
