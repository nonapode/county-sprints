mod auth;
mod config;
mod db;
mod geo;
mod intervals;
mod leaderboard;
mod model;
mod web;
mod webhook;

use anyhow::{anyhow, Context, Result};
use axum::{
    extract::{Path, State},
    response::Json,
    routing::{get, post},
    Router,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;
use tower_http::trace::TraceLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::{
    config::Config,
    intervals::IntervalsClient,
    model::TrackPoint,
};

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
        // Development-only activity synchronisation.
        //
        // /dev/sync/{api_key}
        // /dev/sync/{api_key}/{athlete_id}
        .route("/dev/sync/{api_key}", get(dev_sync_one))
        .route("/dev/sync/{api_key}/{athlete_id}", get(dev_sync))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&config.bind_address).await?;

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

fn redact_database_url(url: &str) -> String {
    if let Some((prefix, _)) = url.split_once('@') {
        if prefix.contains("://") {
            return format!("{prefix}@***");
        }
    }

    url.to_string()
}

/// Development endpoint for importing/analyzing activities.
///
/// Examples:
///
///     GET /dev/sync/MY_API_KEY
///     GET /dev/sync/MY_API_KEY/0
///     GET /dev/sync/MY_API_KEY/i123456
///
/// `0` means the owner of the supplied API key.
async fn dev_sync(
    State(state): State<AppState>,
    Path((api_key, athlete_id)): Path<(String, String)>,
) -> Result<Json<Value>, axum::http::StatusCode> {
    match dev_sync_inner(state, api_key, athlete_id).await {
        Ok(result) => Ok(Json(result)),
        Err(error) => {
            tracing::error!(
                error = %error,
                "development sync failed"
            );

            Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// One-segment variant:
///
///     GET /dev/sync/{api_key}
///
/// Equivalent to:
///
///     GET /dev/sync/{api_key}/0
async fn dev_sync_one(
    State(state): State<AppState>,
    Path(api_key): Path<String>,
) -> Result<Json<Value>, axum::http::StatusCode> {
    match dev_sync_inner(state, api_key, "0".to_string()).await {
        Ok(result) => Ok(Json(result)),
        Err(error) => {
            tracing::error!(
                error = %error,
                "development sync failed"
            );

            Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn dev_sync_inner(
    state: AppState,
    api_key: String,
    athlete_id: String,
) -> Result<Value> {
    if api_key.trim().is_empty() {
        return Err(anyhow!("API key is empty"));
    }

    let athlete_id = if athlete_id.trim().is_empty() {
        "0".to_string()
    } else {
        athlete_id
    };

    /*
     * This client is explicitly authenticated using the API key
     * supplied to the development endpoint.
     */
    let client =
        IntervalsClient::with_api_key(state.config.clone(), api_key.clone());

    /*
     * Resolve athlete 0 through Intervals.icu.
     *
     * Intervals.icu supports athlete/0 for personal API keys;
     * it refers to the athlete belonging to that key.
     */
    let resolved_athlete_id = if athlete_id == "0" {
        let owner = client
            .owner()
            .await
            .context("cannot resolve API-key owner")?;

        owner
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                owner
                    .get("id")
                    .and_then(Value::as_i64)
                    .map(|id| id.to_string())
            })
            .context("Intervals.icu owner response has no athlete id")?
    } else {
        athlete_id.clone()
    };

    let newest = Utc::now().date_naive();
    let oldest = newest - Duration::days(state.config.dev_sync_days);

    let oldest_string = oldest.format("%Y-%m-%d").to_string();
    let newest_string = newest.format("%Y-%m-%d").to_string();

    tracing::info!(
        athlete_id = %resolved_athlete_id,
        oldest = %oldest_string,
        newest = %newest_string,
        "starting development activity sync"
    );

    /*
     * Use the resolved athlete ID here, not the original "0".
     */
    let activities = client
        .activities(
            &resolved_athlete_id,
            &oldest_string,
            &newest_string,
        )
        .await
        .context("cannot fetch development activities")?;

    let activities_array = activities
        .as_array()
        .context("Intervals.icu activities response is not an array")?;

    let mut processed = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;

    let mut results = Vec::new();

    /*
     * Make sure there is a corresponding local athlete row.
     *
     * The development API key is stored as access_token so that
     * process_activity() can use exactly the same credential.
     */
    ensure_dev_athlete(
        &state,
        &resolved_athlete_id,
        &client,
        &api_key,
    )
    .await?;

    for activity in activities_array {
        let Some(activity_id) =
            activity.get("id").and_then(Value::as_str)
        else {
            skipped += 1;

            results.push(json!({
                "status": "skipped",
                "reason": "activity has no id"
            }));

            continue;
        };

        match process_activity(
            state.clone(),
            resolved_athlete_id.clone(),
            activity_id.to_string(),
        )
        .await
        {
            Ok(()) => {
                processed += 1;

                results.push(json!({
                    "id": activity_id,
                    "status": "processed"
                }));
            }

            Err(error) => {
                failed += 1;

                tracing::error!(
                    activity_id = %activity_id,
                    error = %error,
                    "development activity processing failed"
                );

                results.push(json!({
                    "id": activity_id,
                    "status": "failed",
                    "error": error.to_string()
                }));
            }
        }
    }

    tracing::info!(
        athlete_id = %resolved_athlete_id,
        found = activities_array.len(),
        processed,
        skipped,
        failed,
        "development activity sync finished"
    );

    Ok(json!({
        "athlete_id": resolved_athlete_id,
        "oldest": oldest_string,
        "newest": newest_string,
        "found": activities_array.len(),
        "processed": processed,
        "skipped": skipped,
        "failed": failed,
        "activities": results
    }))
}

/// Make sure the athlete used by /dev/sync exists locally.
///
/// If the athlete already exists, update its development API
/// credential so process_activity() can use it.
///
/// We deliberately do not print the API key.
async fn ensure_dev_athlete(
    state: &AppState,
    intervals_athlete_id: &str,
    client: &IntervalsClient,
    api_key: &str,
) -> Result<()> {
    let athlete = client
        .athlete(intervals_athlete_id)
        .await
        .with_context(|| {
            format!(
                "cannot fetch Intervals.icu athlete {}",
                intervals_athlete_id
            )
        })?;

    let display_name = athlete
        .get("name")
        .or_else(|| athlete.get("display_name"))
        .and_then(Value::as_str)
        .unwrap_or("Intervals.icu athlete");

    /*
     * If this athlete already exists, update the development
     * credential.
     */
    let existing = sqlx::query(
        r#"
        SELECT id
        FROM athletes
        WHERE intervals_athlete_id = $1
        "#,
    )
    .bind(intervals_athlete_id)
    .fetch_optional(&state.db)
    .await?;

    if existing.is_some() {
        sqlx::query(
            r#"
            UPDATE athletes
            SET
                access_token = $2,
                display_name = $3,
                updated_at = now()
            WHERE intervals_athlete_id = $1
            "#,
        )
        .bind(intervals_athlete_id)
        .bind(api_key)
        .bind(display_name)
        .execute(&state.db)
        .await
        .context("cannot update local dev athlete")?;

        return Ok(());
    }

    /*
     * `scopes` is NOT NULL in the initial migration, so it must
     * be supplied here.
     */
    sqlx::query(
        r#"
        INSERT INTO athletes (
            intervals_athlete_id,
            display_name,
            access_token,
            scopes
        )
        VALUES ($1, $2, $3, $4)
        "#,
    )
    .bind(intervals_athlete_id)
    .bind(display_name)
    .bind(api_key)
    .bind("dev")
    .execute(&state.db)
    .await
    .context("cannot create local dev athlete")?;

    Ok(())
}

/// Process one activity.
///
/// The API credential is retrieved from the local athlete record.
/// This is important for development sync because the API key
/// supplied to /dev/sync/{api_key} is stored in access_token.
pub async fn process_activity(
    state: AppState,
    intervals_athlete_id: String,
    activity_id: String,
) -> Result<()> {
    use sqlx::Row;

    let athlete = sqlx::query(
        r#"
        SELECT
            id,
            access_token
        FROM athletes
        WHERE intervals_athlete_id = $1
        "#,
    )
    .bind(&intervals_athlete_id)
    .fetch_optional(&state.db)
    .await?;

    let Some(athlete) = athlete else {
        return Err(anyhow!(
            "no local athlete for Intervals.icu athlete {}",
            intervals_athlete_id
        ));
    };

    let athlete_db_id: i64 = athlete.try_get("id")?;

    let access_token: String = athlete
        .try_get("access_token")
        .context("local athlete has no access token")?;

    /*
     * IMPORTANT:
     *
     * Use the athlete's stored credential rather than creating
     * IntervalsClient::new(), which would use only the globally
     * configured INTERVALS_API_KEY.
     */
    let client = IntervalsClient::with_api_key(
        state.config.clone(),
        access_token,
    );

    /*
     * Fetch activity metadata.
     */
    let activity = client
        .activity(&activity_id)
        .await
        .with_context(|| {
            format!(
                "cannot fetch Intervals.icu activity {}",
                activity_id
            )
        })?;

    let start_time = IntervalsClient::activity_start(&activity)?;

    /*
     * Fetch GPS/time streams.
     */
    let streams = client
        .streams(&activity_id)
        .await
        .with_context(|| {
            format!(
                "cannot fetch streams for Intervals.icu activity {}",
                activity_id
            )
        })?;

    let points = parse_track(&streams, start_time)?;

    if points.len() < 2 {
        tracing::info!(
            activity_id = %activity_id,
            points = points.len(),
            "activity has insufficient GPS data"
        );

        return Ok(());
    }

    /*
     * Re-processing is idempotent:
     *
     * - update activity
     * - remove existing crossings
     * - calculate crossings
     * - insert crossings
     * - mark processed
     *
     * All changes happen inside one transaction.
     */
    let mut tx = state.db.begin().await?;

    let activity_db_id =
        db::ensure_activity(
            &mut tx,
            athlete_db_id,
            &activity_id,
            start_time,
            &activity,
        )
        .await?;

    db::delete_activity_crossings(
        &mut tx,
        activity_db_id,
    )
    .await?;

    let mut crossing_count = 0usize;

    for pair in points.windows(2) {
        let crossings =
            geo::crossings_between(
                &state.db,
                &pair[0],
                &pair[1],
            )
            .await?;

        for crossing in crossings {
            let interval =
                IntervalsClient::matching_interval(
                    &activity,
                    crossing.track_index,
                );

            db::save_crossing(
                &mut tx,
                activity_db_id,
                &crossing,
                interval.as_ref(),
            )
            .await?;

            crossing_count += 1;

            tracing::info!(
                activity_id = %activity_id,
                time = %crossing.crossing_time,
                from = crossing.from_county_id,
                to = crossing.to_county_id,
                track_index = crossing.track_index,
                "county crossing detected"
            );
        }
    }

    db::mark_activity_processed(
        &mut tx,
        activity_db_id,
    )
    .await?;

    tx.commit().await?;

    tracing::info!(
        activity_id = %activity_id,
        points = points.len(),
        crossings = crossing_count,
        "activity processed"
    );

    Ok(())
}

/// Parse Intervals.icu GPS streams.
///
/// Intervals.icu returns the streams as an array similar to:
///
/// [
///   {
///     "type": "time",
///     "data": [0, 1, 2, 3]
///   },
///   {
///     "type": "latlng",
///     "data":  [51.5, 51.5001, 51.5002, 51.5003],
///     "data2": [-0.1, -0.1001, -0.1002, -0.1003]
///   }
/// ]
///
/// IMPORTANT:
///
/// `latlng.data` is latitude.
///
/// `latlng.data2` is longitude.
///
/// It is NOT:
///
/// `latlng.data = [[lat, lon], [lat, lon], ...]`
fn parse_track(
    streams: &Value,
    start_time: DateTime<Utc>,
) -> Result<Vec<TrackPoint>> {
    let times = IntervalsClient::stream_values(
        streams,
        "time",
    )
    .ok_or_else(|| {
        anyhow!(
            "Intervals.icu response has no time stream"
        )
    })?;

    let (latitudes, longitudes) =
        IntervalsClient::latlng_values(streams)
            .ok_or_else(|| {
                anyhow!(
                    "Intervals.icu response has no usable latlng stream"
                )
            })?;

    let length = times
        .len()
        .min(latitudes.len())
        .min(longitudes.len());

    tracing::info!(
        time_points = times.len(),
        latitude_points = latitudes.len(),
        longitude_points = longitudes.len(),
        usable_points = length,
        "parsing Intervals.icu GPS streams"
    );

    let mut result = Vec::with_capacity(length);

    for index in 0..length {
        let Some(seconds) = times[index].as_f64() else {
            continue;
        };

        let Some(lat) = latitudes[index].as_f64() else {
            continue;
        };

        let Some(lon) = longitudes[index].as_f64() else {
            continue;
        };

        if !seconds.is_finite()
            || !lat.is_finite()
            || !lon.is_finite()
        {
            continue;
        }

        /*
         * Intervals.icu time values are seconds from the
         * beginning of the activity.
         */
        let millis = (seconds * 1000.0).round() as i64;

        result.push(TrackPoint {
            index,
            time: start_time + Duration::milliseconds(millis),
            lat,
            lon,
        });
    }

    tracing::info!(
        points = result.len(),
        "finished parsing Intervals.icu GPS stream"
    );

    Ok(result)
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

        assert_eq!(
            result.timestamp_millis(),
            1376
        );
    }

    #[test]
    fn interpolation_rounds_to_nearest_ms() {
        let a = Utc.timestamp_millis_opt(1000).unwrap();
        let b = Utc.timestamp_millis_opt(2000).unwrap();

        let result = interpolate_time(a, b, 0.3764);

        assert_eq!(
            result.timestamp_millis(),
            1376
        );
    }

    #[test]
    fn parses_intervals_latlng_data_and_data2() {
        let streams = serde_json::json!([
            {
                "type": "time",
                "data": [0, 1, 2, 3]
            },
            {
                "type": "latlng",
                "data": [
                    51.5000,
                    51.5001,
                    51.5002,
                    51.5003
                ],
                "data2": [
                    -0.1000,
                    -0.1001,
                    -0.1002,
                    -0.1003
                ]
            }
        ]);

        let start_time = Utc
            .timestamp_opt(1_000_000, 0)
            .unwrap();

        let points =
            super::parse_track(
                &streams,
                start_time,
            )
            .unwrap();

        assert_eq!(points.len(), 4);

        assert_eq!(points[0].index, 0);

        assert!(
            (points[0].lat - 51.5000).abs() < 0.000001
        );

        assert!(
            (points[0].lon - (-0.1000)).abs() < 0.000001
        );

        assert_eq!(points[1].index, 1);

        assert!(
            (points[1].lat - 51.5001).abs() < 0.000001
        );

        assert!(
            (points[1].lon - (-0.1001)).abs() < 0.000001
        );

        assert_eq!(
            points[1].time.timestamp_millis(),
            start_time.timestamp_millis() + 1000
        );
    }
}
