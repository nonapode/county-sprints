mod auth;
mod config;
mod db;
mod geo;
mod intervals;
mod leaderboard;
mod model;
mod webhook;
mod web;

use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use axum::{
    Router,
    routing::{get, post},
};
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sqlx::PgPool;
use tower_http::trace::TraceLayer;
use tracing_subscriber::{
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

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
        .with(
            tracing_subscriber::EnvFilter::from_default_env()
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let config =
        Config::from_env()?;

    let db =
        PgPool::connect(&config.database_url)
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
        .route(
            "/webhooks/intervals",
            post(webhook::receive),
        )
        .route(
            "/api/leaderboard",
            get(leaderboard::api),
        )
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let listener =
        tokio::net::TcpListener::bind(
            &config.bind_address
        )
        .await?;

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

pub async fn process_activity(
    state: AppState,
    intervals_athlete_id: String,
    activity_id: String,
) -> Result<()> {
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

    use sqlx::Row;

    let Some(athlete) = athlete else {
        return Err(anyhow!(
            "no OAuth connection for athlete {}",
            intervals_athlete_id
        ));
    };

    let athlete_db_id: i64 =
        athlete.try_get("id")?;

    let access_token: String =
        athlete.try_get("access_token")?;

    let client =
        IntervalsClient::new(state.config.clone());

    //
    // First fetch the activity metadata including icu_intervals.
    //
    let activity =
        client.activity(
            &access_token,
            &activity_id,
        )
        .await?;

    let start_time =
        IntervalsClient::activity_start(
            &activity
        )?;

    //
    // Then fetch only what we actually need from the
    // activity stream: time + GPS.
    //
    let streams =
        client.streams(
            &access_token,
            &activity_id,
        )
        .await?;

    let points =
        parse_track(
            &streams,
            start_time,
        )?;

    if points.len() < 2 {
        tracing::info!(
            activity_id = %activity_id,
            "activity has insufficient GPS data"
        );

        return Ok(());
    }

    //
    // Use a transaction so re-processing an activity is idempotent:
    // old crossings disappear and are replaced atomically.
    //
    let mut tx =
        state.db.begin().await?;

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
        crossings = crossing_count,
        "activity processed"
    );

    Ok(())
}

fn parse_track(
    streams: &Value,
    start_time: DateTime<Utc>,
) -> Result<Vec<TrackPoint>> {
    let times =
        IntervalsClient::stream_values(
            streams,
            "time",
        )
        .ok_or_else(|| anyhow!(
            "Intervals.icu response has no time stream"
        ))?;

    let latlng =
        IntervalsClient::stream_values(
            streams,
            "latlng",
        )
        .ok_or_else(|| anyhow!(
            "Intervals.icu response has no latlng stream"
        ))?;

    let length =
        times.len().min(latlng.len());

    let mut result =
        Vec::with_capacity(length);

    for index in 0..length {
        let Some(seconds) =
            times[index].as_f64()
        else {
            continue;
        };

        let Some(coordinate) =
            latlng[index].as_array()
        else {
            continue;
        };

        if coordinate.len() != 2 {
            continue;
        }

        let Some(lat) =
            coordinate[0].as_f64()
        else {
            continue;
        };

        let Some(lon) =
            coordinate[1].as_f64()
        else {
            continue;
        };

        if !lat.is_finite()
            || !lon.is_finite()
            || !seconds.is_finite()
        {
            continue;
        }

        let millis =
            (seconds * 1000.0).round() as i64;

        result.push(TrackPoint {
            index,
            time: start_time
                + Duration::milliseconds(millis),
            lat,
            lon,
        });
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use crate::geo::interpolate_time;

    #[test]
    fn interpolation_is_millisecond_precise() {
        let a =
            Utc.timestamp_millis_opt(1000)
                .unwrap();

        let b =
            Utc.timestamp_millis_opt(2000)
                .unwrap();

        let result =
            interpolate_time(a, b, 0.376);

        assert_eq!(
            result.timestamp_millis(),
            1376
        );
    }

    #[test]
    fn interpolation_rounds_to_nearest_ms() {
        let a =
            Utc.timestamp_millis_opt(1000)
                .unwrap();

        let b =
            Utc.timestamp_millis_opt(2000)
                .unwrap();

        let result =
            interpolate_time(a, b, 0.3764);

        assert_eq!(
            result.timestamp_millis(),
            1376
        );
    }
}
