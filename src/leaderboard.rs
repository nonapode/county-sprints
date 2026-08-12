use anyhow::Result;
use axum::{
    extract::State,
    Json,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;

use crate::{
    AppState,
    model::{LeaderboardGroup, LeaderboardRow},
};

pub async fn api(
    State(state): State<AppState>,
) -> Result<Json<Vec<LeaderboardGroup>>, (axum::http::StatusCode, String)> {
    build(&state.db)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::error!(%error, "leaderboard query failed");

            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                error.to_string(),
            )
        })
}

pub async fn build(
    db: &PgPool,
) -> Result<Vec<LeaderboardGroup>> {
    let rows = sqlx::query(
        r#"
        WITH bucketed AS (
            SELECT
                cc.id,
                cc.crossing_time,
                cc.track_index,
                cc.intervals_interval,

                a.intervals_activity_id,
                ath.display_name,

                f.name AS from_county,
                t.name AS to_county,

                to_timestamp(
                    floor(
                        extract(epoch FROM cc.crossing_time)
                        / 600.0
                    ) * 600
                ) AS bucket_start

            FROM county_crossings cc

            JOIN activities a
              ON a.id = cc.activity_id

            JOIN athletes ath
              ON ath.id = a.athlete_id

            JOIN county_boundaries f
              ON f.id = cc.from_county_id

            JOIN county_boundaries t
              ON t.id = cc.to_county_id
        ),

        ranked AS (
            SELECT
                *,
                row_number() OVER (
                    PARTITION BY
                        bucket_start,
                        from_county,
                        to_county
                    ORDER BY crossing_time, id
                ) AS rank
            FROM bucketed
        )

        SELECT
            rank,
            display_name,
            from_county,
            to_county,
            bucket_start,
            crossing_time,
            intervals_activity_id,
            intervals_interval

        FROM ranked

        WHERE rank <= 20

        ORDER BY
            bucket_start DESC,
            from_county,
            to_county,
            rank
        "#,
    )
    .fetch_all(db)
    .await?;

    use sqlx::Row;

    let mut groups: Vec<LeaderboardGroup> = Vec::new();

    for row in rows {
        let bucket_start: DateTime<Utc> =
            row.try_get("bucket_start")?;

        let from_county: String =
            row.try_get("from_county")?;

        let to_county: String =
            row.try_get("to_county")?;

        let group_index =
            groups.iter().position(|group| {
                group.bucket_start == bucket_start
                    && group.from_county == from_county
                    && group.to_county == to_county
            });

        let index = match group_index {
            Some(index) => index,

            None => {
                groups.push(LeaderboardGroup {
                    bucket_start,
                    from_county: from_county.clone(),
                    to_county: to_county.clone(),
                    rows: Vec::new(),
                });

                groups.len() - 1
            }
        };

        let rank: i64 =
            row.try_get("rank")?;

        let athlete: String =
            row.try_get("display_name")?;

        let crossing_time: DateTime<Utc> =
            row.try_get("crossing_time")?;

        let activity_id: String =
            row.try_get("intervals_activity_id")?;

        let interval: Option<Value> =
            row.try_get("intervals_interval")?;

        let interval_id =
            interval.as_ref()
                .and_then(|v| v.get("id"))
                .and_then(Value::as_i64);

        let average_watts =
            interval.as_ref()
                .and_then(|v| v.get("average_watts"))
                .and_then(Value::as_f64);

        let average_heartrate =
            interval.as_ref()
                .and_then(|v| v.get("average_heartrate"))
                .and_then(Value::as_f64);

        let row_data = LeaderboardRow {
            rank,
            athlete,

            from_county,
            to_county,

            crossing_time,

            activity_id: activity_id.clone(),

            activity_url: format!(
                "https://intervals.icu/activities/{}",
                activity_id
            ),

            interval_url: interval_id.map(|id| {
                format!(
                    "https://intervals.icu/activities/{}?interval={}",
                    activity_id,
                    id
                )
            }),

            average_watts,
            average_heartrate,
        };

        groups[index].rows.push(row_data);
    }

    Ok(groups)
}
