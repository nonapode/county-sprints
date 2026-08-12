use anyhow::{Context, Result};
use std::env;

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

    pub dev_sync_days: i64,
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

        let dev_sync_days = env::var("DEV_SYNC_DAYS")
            .unwrap_or_else(|_| "30".to_string())
            .parse::<i64>()
            .context("DEV_SYNC_DAYS must be an integer")?;

        if dev_sync_days <= 0 {
            anyhow::bail!("DEV_SYNC_DAYS must be greater than zero");
        }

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

            dev_sync_days,
        })
    }

    pub fn require_api_key(&self) -> Result<&str> {
        self.intervals_api_key
            .as_deref()
            .context("INTERVALS_API_KEY is not configured")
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
