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
    response::Json,
    routing::{get, post},
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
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
        .route("/activity/{activity_id}", get(web::activity))
        .route("/groups", get(web::groups).post(web::save_group))
        .route("/groups/delete", post(web::delete_group))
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

async fn dev_sync(
    State(state): State<AppState>,
    Path((api_key, athlete_id)): Path<(String, String)>,
) -> Result<Json<Value>, axum::http::StatusCode> {
    match dev_sync_inner(state, api_key, athlete_id).await {
        Ok(result) => Ok(Json(result)),
        Err(error) => {
            tracing::error!(error = %error, "development sync failed");
            Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn dev_sync_one(
    State(state): State<AppState>,
    Path(api_key): Path<String>,
) -> Result<Json<Value>, axum::http::StatusCode> {
    match dev_sync_inner(state, api_key, "0".to_string()).await {
        Ok(result) => Ok(Json(result)),
        Err(error) => {
            tracing::error!(error = %error, "development sync failed");
            Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn dev_sync_inner(state: AppState, api_key: String, athlete_id: String) -> Result<Value> {
    if api_key.trim().is_empty() {
        return Err(anyhow!("API key is empty"));
    }

    let athlete_id = if athlete_id.trim().is_empty() {
        "0".to_string()
    } else {
        athlete_id
    };

    let client = IntervalsClient::with_api_key(state.config.clone(), api_key);

    let resolved_athlete_id = if athlete_id == "0" {
        let owner = client.owner().await?;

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
    let oldest = newest - chrono::Duration::days(state.config.dev_sync_days);
    let oldest_string = oldest.format("%Y-%m-%d").to_string();
    let newest_string = newest.format("%Y-%m-%d").to_string();

    tracing::info!(
        athlete_id = %resolved_athlete_id,
        oldest = %oldest_string,
        newest = %newest_string,
        "starting development activity sync"
    );

    let activities = client
        .activities(&athlete_id, &oldest_string, &newest_string)
        .await?;

    let activities_array = activities
        .as_array()
        .context("Intervals.icu activities response is not an array")?;

    ensure_dev_athlete(&state, &resolved_athlete_id, &client).await?;

    let mut processed = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut results = Vec::new();

    for activity in activities_array {
        let Some(activity_id) = activity.get("id").and_then(Value::as_str) else {
            skipped += 1;
            results.push(json!({"status": "skipped", "reason": "activity has no id"}));
            continue;
        };

        match process_activity_with_client(
            state.clone(),
            resolved_athlete_id.clone(),
            activity_id.to_string(),
            &client,
        )
        .await
        {
            Ok(()) => {
                processed += 1;
                results.push(json!({"id": activity_id, "status": "processed"}));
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

async fn ensure_dev_athlete(
    state: &AppState,
    intervals_athlete_id: &str,
    client: &IntervalsClient,
) -> Result<()> {
    let athlete = client.athlete(intervals_athlete_id).await?;

    let display_name = athlete
        .get("name")
        .or_else(|| athlete.get("display_name"))
        .and_then(Value::as_str)
        .unwrap_or("Intervals.icu athlete");

    let exists = sqlx::query(
        r#"
        SELECT id FROM athletes WHERE intervals_athlete_id = $1
        "#,
    )
    .bind(intervals_athlete_id)
    .fetch_optional(&state.db)
    .await?;

    if exists.is_some() {
        return Ok(());
    }

    sqlx::query(
        r#"
        INSERT INTO athletes (
            intervals_athlete_id,
            access_token,
            display_name,
            scopes
        )
        VALUES ($1, $2, $3, $4)
        "#,
    )
    .bind(intervals_athlete_id)
    .bind("")
    .bind(display_name)
    .bind("")
    .execute(&state.db)
    .await
    .context("cannot create local dev athlete")?;

    Ok(())
}

/// Normal processing entry point used by the webhook path.
/// The OAuth access token is loaded from the local athlete row.
pub async fn process_activity(
    state: AppState,
    intervals_athlete_id: String,
    activity_id: String,
) -> Result<()> {
    let access_token: String = sqlx::query_scalar(
        r#"
        SELECT access_token
        FROM athletes
        WHERE intervals_athlete_id = $1
        "#,
    )
    .bind(&intervals_athlete_id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| {
        anyhow!(
            "no local athlete for Intervals.icu athlete {}",
            intervals_athlete_id
        )
    })?;

    if access_token.trim().is_empty() {
        return Err(anyhow!(
            "local athlete {} has no access token",
            intervals_athlete_id
        ));
    }

    let client = IntervalsClient::with_api_key(state.config.clone(), access_token);

    process_activity_with_client(state, intervals_athlete_id, activity_id, &client).await
}

/// Same processing pipeline, but with an explicitly supplied Intervals client.
/// The development endpoint uses this so its personal API key is never
/// written into the database.
pub async fn process_activity_with_client(
    state: AppState,
    intervals_athlete_id: String,
    activity_id: String,
    client: &IntervalsClient,
) -> Result<()> {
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

    use sqlx::Row;

    let Some(athlete) = athlete else {
        return Err(anyhow!(
            "no local athlete for Intervals.icu athlete {}",
            intervals_athlete_id
        ));
    };

    let athlete_db_id: i64 = athlete.try_get("id")?;

    let activity = client.activity(&activity_id).await?;
    let start_time = IntervalsClient::activity_start(&activity)?;
    let streams = client.streams(&activity_id).await?;
    let points = parse_track(&streams, start_time)?;

    tracing::debug!(
        activity_id = %activity_id,
        points = points.len(),
        "parsed activity GPS points"
    );

    if points.len() < 2 {
        tracing::info!(
            activity_id = %activity_id,
            points = points.len(),
            "activity has insufficient GPS data"
        );
        return Ok(());
    }

    let mut tx = state.db.begin().await?;

    let activity_db_id =
        db::ensure_activity(&mut tx, athlete_db_id, &activity_id, start_time, &activity).await?;

    db::delete_activity_crossings(&mut tx, activity_db_id).await?;

    let mut crossing_count = 0usize;

    for pair in points.windows(2) {
        let crossings = geo::crossings_between(&state.db, &pair[0], &pair[1]).await?;

        for crossing in crossings {
            let interval = IntervalsClient::matching_interval(&activity, crossing.track_index);

            db::save_crossing(&mut tx, activity_db_id, &crossing, interval.as_ref()).await?;

            crossing_count += 1;

            tracing::info!(
                activity_id = %activity_id,
                time = %crossing.crossing_time,
                from = crossing.from_county_id,
                to = crossing.to_county_id,
                track_index = crossing.track_index,
                lat = crossing.lat,
                lon = crossing.lon,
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

#[cfg(test)]
mod tests {
    use crate::geo::interpolate_time;
    use chrono::{TimeZone, Utc};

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
