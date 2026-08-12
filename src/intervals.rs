use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, NaiveDateTime, Utc};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

use crate::config::Config;

#[derive(Clone)]
pub struct IntervalsClient {
    client: Client,
    config: Config,
}

impl IntervalsClient {
    pub fn new(config: Config) -> Self {
        Self {
            client: Client::new(),
            config,
        }
    }

    fn base_url(&self) -> &str {
        self.config.intervals_base_url.trim_end_matches('/')
    }

    fn api_key(&self) -> Result<&str> {
        self.config.require_api_key()
    }

    fn api_url(&self, path: &str) -> String {
        format!(
            "{}/api/v1/{}",
            self.base_url(),
            path.trim_start_matches('/')
        )
    }

    fn authenticated(&self, request: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder> {
        Ok(request.basic_auth("API_KEY", Some(self.api_key()?)))
    }

    async fn get_json(&self, url: String) -> Result<Value> {
        let response = self
            .authenticated(self.client.get(url))?
            .send()
            .await
            .context("Intervals.icu request failed")?;

        let status = response.status();
        let body = response
            .text()
            .await
            .context("cannot read Intervals.icu response")?;

        if !status.is_success() {
            return Err(anyhow!("Intervals.icu returned HTTP {}: {}", status, body));
        }

        serde_json::from_str(&body)
            .with_context(|| format!("invalid JSON returned by Intervals.icu: {}", body))
    }

    /// Get a single activity.
    ///
    /// Uses:
    /// GET /api/v1/activity/{id}
    pub async fn activity(&self, activity_id: &str) -> Result<Value> {
        let url = self.api_url(&format!("activity/{activity_id}"));

        self.get_json(url).await
    }

    /// Get activity streams.
    ///
    /// Uses:
    /// GET /api/v1/activity/{id}/streams.json
    ///
    /// The response is normally an array of stream objects:
    ///
    /// [
    ///   {"type":"time","data":[...]},
    ///   {"type":"latlng","data":[...]},
    ///   ...
    /// ]
    pub async fn streams(&self, activity_id: &str) -> Result<Value> {
        let url = self.api_url(&format!("activity/{activity_id}/streams.json"));

        self.get_json(url).await
    }

    /// Fetch the athlete's activities.
    ///
    /// `0` means the athlete belonging to the API key.
    pub async fn activities(&self, oldest: &str, newest: &str) -> Result<Value> {
        let athlete_id = &self.config.intervals_athlete_id;

        let url = format!(
            "{}?oldest={}&newest={}",
            self.api_url(&format!("athlete/{athlete_id}/activities")),
            urlencoding::encode(oldest),
            urlencoding::encode(newest),
        );

        self.get_json(url).await
    }

    /// Return a stream's values independent of whether the API
    /// returned an object or an array of stream objects.
    pub fn stream_values<'a>(streams: &'a Value, stream_type: &str) -> Option<&'a Vec<Value>> {
        // Current API format: array of streams.
        if let Some(array) = streams.as_array() {
            for stream in array {
                if stream.get("type").and_then(Value::as_str) == Some(stream_type) {
                    return stream.get("data").and_then(Value::as_array);
                }
            }
        }

        // Also support a dictionary-like response:
        //
        // {
        //   "time": [...],
        //   "latlng": [...]
        // }
        streams.get(stream_type).and_then(Value::as_array)
    }

    /// Extract the activity start timestamp.
    pub fn activity_start(activity: &Value) -> Result<DateTime<Utc>> {
        let value = activity
            .get("start_date")
            .or_else(|| activity.get("start_date_local"))
            .or_else(|| activity.get("start_time"))
            .ok_or_else(|| anyhow!("activity has no start timestamp"))?;

        let string = value
            .as_str()
            .ok_or_else(|| anyhow!("activity start timestamp is not a string"))?;

        parse_datetime(string)
    }

    /// Try to find an Intervals.icu interval corresponding
    /// to a GPS stream index.
    ///
    /// The exact interval representation has changed over
    /// time, so this deliberately supports the common forms.
    pub fn matching_interval(activity: &Value, track_index: usize) -> Option<Value> {
        let intervals = activity.get("icu_intervals")?;

        let array = intervals.as_array()?;

        for interval in array {
            let start = interval
                .get("start_index")
                .or_else(|| interval.get("start"));

            let end = interval.get("end_index").or_else(|| interval.get("end"));

            let start = start.and_then(Value::as_u64)?;
            let end = end.and_then(Value::as_u64)?;

            if (start as usize) <= track_index && track_index <= end as usize {
                return Some(interval.clone());
            }
        }

        None
    }

    /// OAuth methods are intentionally retained so we can
    /// re-enable multi-user OAuth later.
    pub fn oauth_authorize_url(&self, state: &str) -> Result<String> {
        let client_id = self
            .config
            .intervals_client_id
            .as_deref()
            .context("INTERVALS_CLIENT_ID is not configured")?;

        let redirect_uri = self
            .config
            .intervals_redirect_uri
            .as_deref()
            .context("INTERVALS_REDIRECT_URI is not configured")?;

        Ok(format!(
            "{}/oauth/authorize?client_id={}&redirect_uri={}&scope={}&state={}",
            self.base_url(),
            urlencoding::encode(client_id),
            urlencoding::encode(redirect_uri),
            urlencoding::encode("ACTIVITY:READ"),
            urlencoding::encode(state),
        ))
    }

    pub async fn exchange_code(&self, code: &str) -> Result<Value> {
        let client_id = self
            .config
            .intervals_client_id
            .as_deref()
            .context("INTERVALS_CLIENT_ID is not configured")?;

        let client_secret = self
            .config
            .intervals_client_secret
            .as_deref()
            .context("INTERVALS_CLIENT_SECRET is not configured")?;

        let response = self
            .client
            .post(format!("{}/api/oauth/token", self.base_url()))
            .form(&[
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("code", code),
            ])
            .send()
            .await
            .context("OAuth token request failed")?;

        let status = response.status();
        let body = response.text().await?;

        if !status.is_success() {
            return Err(anyhow!(
                "OAuth token exchange returned HTTP {}: {}",
                status,
                body
            ));
        }

        Ok(serde_json::from_str(&body)?)
    }

    pub fn token_data(response: &Value) -> Result<(String, String, String, String)> {
        let access_token = response
            .get("access_token")
            .and_then(Value::as_str)
            .context("OAuth response has no access_token")?
            .to_string();

        let scope = response
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let athlete = response
            .get("athlete")
            .context("OAuth response has no athlete")?;

        let athlete_id = athlete
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| athlete.get("id").and_then(Value::as_i64).map(|_| ""))
            .unwrap_or("")
            .to_string();

        let display_name = athlete
            .get("name")
            .or_else(|| athlete.get("display_name"))
            .and_then(Value::as_str)
            .unwrap_or("Intervals.icu athlete")
            .to_string();

        Ok((access_token, scope, athlete_id, display_name))
    }
}

fn parse_datetime(value: &str) -> Result<DateTime<Utc>> {
    if let Ok(value) = DateTime::parse_from_rfc3339(value) {
        return Ok(value.with_timezone(&Utc));
    }

    if let Ok(value) = DateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%z") {
        return Ok(value.with_timezone(&Utc));
    }

    if let Ok(value) = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S") {
        return Ok(DateTime::<Utc>::from_naive_utc_and_offset(value, Utc));
    }

    Err(anyhow!("cannot parse activity timestamp: {}", value))
}
