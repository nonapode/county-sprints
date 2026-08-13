use anyhow::Result;
use axum::{
    Json,
    extract::{Query, State},
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use sqlx::PgPool;

use crate::{
    AppState,
    model::{ActivityCrossing, LeaderboardGroup, LeaderboardPage, LeaderboardRow},
};

#[derive(Debug, Deserialize, Default)]
pub struct LeaderboardQuery {
    pub group_id: Option<i64>,
    #[serde(default)]
    pub offset: i64,
    #[serde(default = "default_page_size")]
    pub limit: i64,
}

fn default_page_size() -> i64 {
    50
}

pub async fn api(
    State(state): State<AppState>,
    Query(query): Query<LeaderboardQuery>,
) -> Result<Json<LeaderboardPage>, (axum::http::StatusCode, String)> {
    let offset = query.offset.max(0);
    let limit = query.limit.clamp(1, 200);

    build(&state.db, query.group_id, offset, limit)
        .await
        .map(|groups| {
            let returned = groups
                .iter()
                .map(|group| group.rows.len() as i64)
                .sum::<i64>();
            Json(LeaderboardPage {
                groups,
                next_offset: offset + returned,
                has_more: returned == limit,
            })
        })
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
    group_id: Option<i64>,
    offset: i64,
    limit: i64,
) -> Result<Vec<LeaderboardGroup>> {
    let rows = sqlx::query(
        r#"
        WITH bucketed AS (
            SELECT
                cc.id,
                cc.crossing_time,
                cc.location,
                cc.intervals_interval,
                a.intervals_activity_id,
                ath.id AS athlete_id,
                ath.display_name,
                f.name AS from_county,
                t.name AS to_county,
                cc.from_county_id,
                cc.to_county_id,
                to_timestamp(
                    floor(extract(epoch FROM cc.crossing_time) / 600.0) * 600
                ) AS bucket_start
            FROM county_crossings cc
            JOIN activities a ON a.id = cc.activity_id
            JOIN athletes ath ON ath.id = a.athlete_id
            JOIN county_boundaries f ON f.id = cc.from_county_id
            JOIN county_boundaries t ON t.id = cc.to_county_id
            WHERE (
                $1::BIGINT IS NULL
                OR ath.id IN (
                    SELECT athlete_id
                    FROM leaderboard_group_members
                    WHERE group_id = $1
                )
            )
        ),
        clustered AS (
            SELECT
                *,
                ST_ClusterDBSCAN(
                    ST_Transform(location, 3857),
                    10.0,
                    1
                ) OVER (
                    PARTITION BY
                        bucket_start,
                        from_county_id,
                        to_county_id
                ) AS location_cluster
            FROM bucketed
        ),
        ranked AS (
            SELECT
                *,
                row_number() OVER (
                    PARTITION BY
                        bucket_start,
                        from_county_id,
                        to_county_id,
                        location_cluster
                    ORDER BY crossing_time, id
                ) AS rank
            FROM clustered
        )
        SELECT
            rank,
            display_name,
            from_county,
            to_county,
            bucket_start,
            crossing_time,
            intervals_activity_id,
            intervals_interval,
            ST_Y(location) AS lat,
            ST_X(location) AS lon
        FROM ranked
        WHERE rank <= 20
        ORDER BY
            bucket_start DESC,
            from_county,
            to_county,
            crossing_time,
            rank
        LIMIT $2
        OFFSET $3
        "#,
    )
    .bind(group_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(db)
    .await?;

    use sqlx::Row;

    let mut groups: Vec<LeaderboardGroup> = Vec::new();

    for row in rows {
        let bucket_start: DateTime<Utc> = row.try_get("bucket_start")?;
        let from_county: String = row.try_get("from_county")?;
        let to_county: String = row.try_get("to_county")?;

        let group_index = groups.iter().position(|group| {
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
                    crossing_lat: row.try_get("lat")?,
                    crossing_lon: row.try_get("lon")?,
                    rows: Vec::new(),
                });
                groups.len() - 1
            }
        };

        let rank: i64 = row.try_get("rank")?;
        let athlete: String = row.try_get("display_name")?;
        let crossing_time: DateTime<Utc> = row.try_get("crossing_time")?;
        let activity_id: String = row.try_get("intervals_activity_id")?;
        let interval: Option<Value> = row.try_get("intervals_interval")?;
        let lat: f64 = row.try_get("lat")?;
        let lon: f64 = row.try_get("lon")?;

        let interval_id = interval
            .as_ref()
            .and_then(|v| v.get("id"))
            .and_then(Value::as_i64);

        let average_watts = interval
            .as_ref()
            .and_then(|v| v.get("average_watts"))
            .and_then(Value::as_f64);

        let average_heartrate = interval
            .as_ref()
            .and_then(|v| v.get("average_heartrate"))
            .and_then(Value::as_f64);

        groups[index].rows.push(LeaderboardRow {
            rank,
            athlete,
            from_county,
            to_county,
            crossing_time,
            activity_id: activity_id.clone(),
            activity_url: format!("/activity/{}", activity_id),
            interval_url: interval_id.map(|id| {
                format!(
                    "https://intervals.icu/activities/{}?interval={}",
                    activity_id, id
                )
            }),
            average_watts,
            average_heartrate,
            lat,
            lon,
        });
    }

    Ok(groups)
}

pub async fn activity_crossings(
    db: &PgPool,
    activity_id: &str,
    group_id: Option<i64>,
) -> Result<Vec<ActivityCrossing>> {
    let rows = sqlx::query(
        r#"
        WITH bucketed AS (
            SELECT
                cc.id,
                cc.crossing_time,
                cc.location,
                cc.intervals_interval,
                a.intervals_activity_id,
                ath.id AS athlete_id,
                ath.display_name,
                f.name AS from_county,
                t.name AS to_county,
                cc.from_county_id,
                cc.to_county_id,
                to_timestamp(
                    floor(extract(epoch FROM cc.crossing_time) / 600.0) * 600
                ) AS bucket_start
            FROM county_crossings cc
            JOIN activities a ON a.id = cc.activity_id
            JOIN athletes ath ON ath.id = a.athlete_id
            JOIN county_boundaries f ON f.id = cc.from_county_id
            JOIN county_boundaries t ON t.id = cc.to_county_id
            WHERE a.intervals_activity_id = $1
              AND (
                  $2::BIGINT IS NULL
                  OR ath.id IN (
                      SELECT athlete_id
                      FROM leaderboard_group_members
                      WHERE group_id = $2
                  )
              )
        ),
        clustered AS (
            SELECT
                *,
                ST_ClusterDBSCAN(
                    ST_Transform(location, 3857),
                    10.0,
                    1
                ) OVER (
                    PARTITION BY
                        bucket_start,
                        from_county_id,
                        to_county_id
                ) AS location_cluster
            FROM bucketed
        ),
        ranked AS (
            SELECT
                *,
                row_number() OVER (
                    PARTITION BY
                        bucket_start,
                        from_county_id,
                        to_county_id,
                        location_cluster
                    ORDER BY crossing_time, id
                ) AS rank
            FROM clustered
        )
        SELECT
            crossing_time,
            from_county,
            to_county,
            ST_Y(location) AS lat,
            ST_X(location) AS lon,
            rank,
            intervals_activity_id,
            display_name,
            intervals_interval
        FROM ranked
        WHERE intervals_activity_id = $1
        ORDER BY crossing_time, id
        "#,
    )
    .bind(activity_id)
    .bind(group_id)
    .fetch_all(db)
    .await?;

    use sqlx::Row;

    let mut result = Vec::with_capacity(rows.len());

    for row in rows {
        let interval: Option<Value> = row.try_get("intervals_interval")?;
        let interval_id = interval
            .as_ref()
            .and_then(|v| v.get("id"))
            .and_then(Value::as_i64);

        let average_watts = interval
            .as_ref()
            .and_then(|v| v.get("average_watts"))
            .and_then(Value::as_f64);

        let average_heartrate = interval
            .as_ref()
            .and_then(|v| v.get("average_heartrate"))
            .and_then(Value::as_f64);

        result.push(ActivityCrossing {
            crossing_time: row.try_get("crossing_time")?,
            from_county: row.try_get("from_county")?,
            to_county: row.try_get("to_county")?,
            lat: row.try_get("lat")?,
            lon: row.try_get("lon")?,
            rank: row.try_get("rank")?,
            activity_id: row.try_get("intervals_activity_id")?,
            athlete: row.try_get("display_name")?,
            interval_url: interval_id.map(|id| {
                format!(
                    "https://intervals.icu/activities/{}?interval={}",
                    activity_id, id
                )
            }),
            average_watts,
            average_heartrate,
        });
    }

    Ok(result)
}
