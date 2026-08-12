mod auth;
mod config;
mod db;
mod geo;
mod intervals;
mod leaderboard;
mod model;
mod web;
mod webhook;

use anyhow::{Context, Result, anyhow};
use axum::{
    Router,
    extract::{Path, State},
    routing::{get, post},
};
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sqlx::{PgPool, Row};
use tower_http::trace::TraceLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::{config::Config, intervals::IntervalsClient, model::TrackPoint};

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub config: Config,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::from_default_env())
        .with(tracing_subscriber::fmt::layer())
        .init();

    let config = Config::from_env()?;

    tracing::info!(
        database_url = %redact_database_url(&config.database_url),
        "connecting to PostgreSQL"
    );

    let db = PgPool::connect(&config.database_url)
        .await
        .context("cannot connect to PostgreSQL")?;

    sqlx::migrate!()
        .run(&db)
        .await
        .context("database migration failed")?;

    let state = AppState {
        db,
        config: config.clone(),
    };

    let app = Router::new()
        .route("/", get(web::index))
        .route("/health", get(health))
        .route("/oauth/start", get(auth::start))
        .route("/oauth/callback", get(auth::callback))
        .route("/logout", get(auth::logout))
        .route("/webhooks/intervals", post(webhook::receive))
        .route("/api/leaderboard", get(leaderboard::api))
        /*
         * Development-only endpoint.
         *
         * This lets us test the complete activity-processing
         * pipeline without having to trigger an Intervals.icu
         * webhook.
         *
         * Example:
         *
         *   curl -X POST \
         *     http://127.0.0.1:8080/dev/process/12345678
         *
         * Do not expose this endpoint publicly in production.
         */
        .route("/dev/process/:activity_id", post(dev_process_activity))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&config.bind_address)
        .await
        .with_context(|| format!("cannot bind to {}", config.bind_address))?;

    tracing::info!(
        address = %config.bind_address,
        "server listening"
    );

    axum::serve(listener, app).await?;

    Ok(())
}

async fn health() -> &'static str {
    "ok"
}

/// Development endpoint for processing one real Intervals.icu
/// activity using INTERVALS_API_KEY.
///
/// This intentionally bypasses OAuth and webhooks.
async fn dev_process_activity(
    State(state): State<AppState>,
    Path(activity_id): Path<String>,
) -> Result<String, (axum::http::StatusCode, String)> {
    process_activity(state, configured_athlete_id(), activity_id)
        .await
        .map(|_| "activity processed\n".to_string())
        .map_err(internal_error)
}

fn configured_athlete_id() -> String {
    std::env::var("INTERVALS_ATHLETE_ID").unwrap_or_else(|_| "0".to_string())
}

fn internal_error(error: anyhow::Error) -> (axum::http::StatusCode, String) {
    tracing::error!(
        %error,
        "request failed"
    );

    (
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        error.to_string(),
    )
}

/// Process one Intervals.icu activity.
///
/// In development mode the Intervals.icu personal API key from
/// INTERVALS_API_KEY is used by IntervalsClient.
///
/// The activity is:
///
/// 1. fetched from Intervals.icu
/// 2. its GPS/time streams are fetched
/// 3. GPS points are converted to TrackPoint values
/// 4. county-border crossings are detected
/// 5. crossing times are interpolated to millisecond precision
/// 6. matching Intervals.icu intervals are attached where possible
/// 7. everything is stored transactionally
pub async fn process_activity(
    state: AppState,
    intervals_athlete_id: String,
    activity_id: String,
) -> Result<()> {
    /*
     * The development API key represents one athlete.
     *
     * We still keep the athlete in our database because activities
     * and crossings belong to an athlete.
     */
    let athlete = sqlx::query(
        r#"
        SELECT id
        FROM athletes
        WHERE intervals_athlete_id = $1
        "#,
    )
    .bind(&intervals_athlete_id)
    .fetch_optional(&state.db)
    .await?;

    let athlete_db_id: i64 = match athlete {
        Some(row) => row.try_get("id")?,

        None => {
            let client = IntervalsClient::new(state.config.clone());

            /*
             * Fetch the activity first so we can get a useful
             * athlete/display name if available.
             */
            let activity = client.activity(&activity_id).await?;

            let display_name = activity
                .get("athlete")
                .and_then(|athlete| athlete.get("name").or_else(|| athlete.get("display_name")))
                .and_then(Value::as_str)
                .unwrap_or("Intervals.icu athlete");

            let row = sqlx::query(
                r#"
                INSERT INTO athletes (
                    intervals_athlete_id,
                    display_name,
                    access_token,
                    scopes
                )
                VALUES ($1, $2, '', 'DEV_API_KEY')
                ON CONFLICT (intervals_athlete_id)
                DO UPDATE SET
                    display_name = EXCLUDED.display_name,
                    updated_at = now()
                RETURNING id
                "#,
            )
            .bind(&intervals_athlete_id)
            .bind(display_name)
            .fetch_one(&state.db)
            .await?;

            row.try_get("id")?
        }
    };

    let client = IntervalsClient::new(state.config.clone());

    /*
     * First fetch the activity metadata.
     *
     * Among other things this may contain Intervals.icu's
     * automatically detected intervals.
     */
    let activity = client.activity(&activity_id).await?;

    let start_time = IntervalsClient::activity_start(&activity)?;

    /*
     * Then fetch only the activity streams we need.
     *
     * For county crossings:
     *
     *   time
     *   latlng
     *
     * Optional streams such as watts/hr can be added later
     * without changing the crossing algorithm.
     */
    let streams = client.streams(&activity_id).await?;

    let points = parse_track(&streams, start_time)?;

    if points.len() < 2 {
        tracing::info!(
            activity_id = %activity_id,
            points = points.len(),
            "activity has insufficient GPS data"
        );

        return Ok(());
    }

    tracing::info!(
        activity_id = %activity_id,
        points = points.len(),
        start_time = %start_time,
        "processing activity"
    );

    /*
     * Use a transaction so re-processing an activity is
     * idempotent:
     *
     *   old crossings are deleted
     *   new crossings are inserted
     *   activity is marked processed
     *
     * all atomically.
     */
    let mut tx = state.db.begin().await?;

    let activity_db_id =
        db::ensure_activity(&mut tx, athlete_db_id, &activity_id, start_time, &activity).await?;

    db::delete_activity_crossings(&mut tx, activity_db_id).await?;

    let mut crossing_count = 0usize;

    for pair in points.windows(2) {
        let crossings = geo::crossings_between(&state.db, &pair[0], &pair[1]).await?;

        for crossing in crossings {
            /*
             * Try to associate this county crossing with an
             * automatically detected Intervals.icu interval.
             *
             * This is deliberately optional: a crossing does
             * not become invalid merely because no interval
             * was detected.
             */
            let interval = IntervalsClient::matching_interval(&activity, crossing.track_index);

            db::save_crossing(&mut tx, activity_db_id, &crossing, interval.as_ref()).await?;

            crossing_count += 1;

            tracing::info!(
                activity_id = %activity_id,
                time = %crossing.crossing_time,
                from = crossing.from_county_id,
                to = crossing.to_county_id,
                track_index = crossing.track_index,
                interval_found = interval.is_some(),
                "county crossing detected"
            );
        }
    }

    db::mark_activity_processed(&mut tx, activity_db_id).await?;

    tx.commit().await?;

    tracing::info!(
        activity_id = %activity_id,
        crossings = crossing_count,
        "activity processed"
    );

    Ok(())
}

fn parse_track(streams: &Value, start_time: DateTime<Utc>) -> Result<Vec<TrackPoint>> {
    let times = IntervalsClient::stream_values(streams, "time")
        .ok_or_else(|| anyhow!("Intervals.icu response has no time stream"))?;

    let latlng = IntervalsClient::stream_values(streams, "latlng")
        .ok_or_else(|| anyhow!("Intervals.icu response has no latlng stream"))?;

    let length = times.len().min(latlng.len());

    let mut result = Vec::with_capacity(length);

    for index in 0..length {
        let Some(seconds) = times[index].as_f64() else {
            continue;
        };

        let Some(coordinate) = latlng[index].as_array() else {
            continue;
        };

        if coordinate.len() != 2 {
            continue;
        }

        let Some(lat) = coordinate[0].as_f64() else {
            continue;
        };

        let Some(lon) = coordinate[1].as_f64() else {
            continue;
        };

        if !lat.is_finite() || !lon.is_finite() || !seconds.is_finite() {
            continue;
        }

        /*
         * Intervals.icu's time stream is relative to the
         * activity start.
         *
         * We retain millisecond precision. Nanosecond
         * precision would not provide meaningful additional
         * accuracy because GPS samples themselves are much
         * less precise.
         */
        let millis = (seconds * 1000.0).round() as i64;

        result.push(TrackPoint {
            index,
            time: start_time + Duration::milliseconds(millis),
            lat,
            lon,
        });
    }

    Ok(result)
}

/// Avoid accidentally logging database passwords.
fn redact_database_url(database_url: &str) -> String {
    /*
     * For our current local Unix-socket URL there normally is
     * no password. For safety, don't print anything after the
     * first '@' if a password is present.
     */
    if let Some(at) = database_url.rfind('@') {
        if let Some(scheme) = database_url.find("://") {
            let prefix_end = scheme + 3;

            if at > prefix_end {
                return format!(
                    "{}***@{}",
                    &database_url[..prefix_end],
                    &database_url[at + 1..]
                );
            }
        }
    }

    database_url.to_string()
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use crate::geo::interpolate_time;

    #[test]
    fn interpolation_is_millisecond_precise() {
        let a = Utc.timestamp_millis_opt(1000).unwrap();

        let b = Utc.timestamp_millis_opt(2000).unwrap();

        let result = interpolate_time(a, b, 0.376);

        assert_eq!(result.timestamp_millis(), 1376);
    }

    #[test]
    fn interpolation_rounds_to_nearest_ms() {
        let a = Utc.timestamp_millis_opt(1000).unwrap();

        let b = Utc.timestamp_millis_opt(2000).unwrap();

        let result = interpolate_time(a, b, 0.3764);

        assert_eq!(result.timestamp_millis(), 1376);
    }
}
