use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;

use crate::model::{DetectedCrossing, TrackPoint};

pub fn interpolate_time(
    a: DateTime<Utc>,
    b: DateTime<Utc>,
    fraction: f64,
) -> DateTime<Utc> {
    let fraction = fraction.clamp(0.0, 1.0);

    let duration_ms =
        (b - a).num_milliseconds();

    a + Duration::milliseconds(
        (duration_ms as f64 * fraction).round() as i64
    )
}

/// Detects all county crossings between two consecutive GPS samples.
///
/// The geometry itself is handled by PostGIS. Because the endpoint counties
/// are used to constrain the query, the GiST geometry index remains useful.
/// ST_LineLocatePoint gives the position of the intersection on the original
/// track segment; that fraction is then used for millisecond timestamp
/// interpolation.
pub async fn crossings_between(
    db: &PgPool,
    a: &TrackPoint,
    b: &TrackPoint,
) -> Result<Vec<DetectedCrossing>> {
    let rows = sqlx::query(
        r#"
        WITH points AS (
            SELECT
                ST_SetSRID(
                    ST_MakePoint($1, $2),
                    4326
                ) AS p1,

                ST_SetSRID(
                    ST_MakePoint($3, $4),
                    4326
                ) AS p2
        ),

        track AS (
            SELECT
                p1,
                p2,
                ST_MakeLine(p1, p2) AS line
            FROM points
        ),

        endpoint_counties AS (
            SELECT
                a.id AS from_id,
                b.id AS to_id,
                t.line
            FROM county_boundaries a
            CROSS JOIN county_boundaries b
            CROSS JOIN track t
            WHERE
                a.id <> b.id
                AND ST_Covers(a.geometry, t.p1)
                AND ST_Covers(b.geometry, t.p2)
                AND ST_Intersects(a.geometry, t.line)
                AND ST_Intersects(b.geometry, t.line)
        ),

        intersections AS (
            SELECT
                e.from_id,
                e.to_id,
                e.line,
                dumped.geom AS intersection
            FROM endpoint_counties e
            CROSS JOIN LATERAL
                ST_Dump(
                    ST_Intersection(
                        ST_Boundary(
                            (
                                SELECT geometry
                                FROM county_boundaries
                                WHERE id = e.from_id
                            )
                        ),
                        e.line
                    )
                ) AS dumped
        )

        SELECT
            from_id,
            to_id,

            ST_X(intersection) AS lon,
            ST_Y(intersection) AS lat,

            ST_LineLocatePoint(
                line,
                intersection
            ) AS fraction

        FROM intersections

        WHERE
            ST_Dimension(intersection) = 0

        ORDER BY fraction
        "#,
    )
    .bind(a.lon)
    .bind(a.lat)
    .bind(b.lon)
    .bind(b.lat)
    .fetch_all(db)
    .await?;

    use sqlx::Row;

    let mut result = Vec::new();

    for row in rows {
        let fraction: f64 = row.try_get("fraction")?;

        // A sample exactly on a boundary is handled by the following
        // segment. We only create crossings strictly inside a segment.
        if !(fraction > 0.0 && fraction < 1.0) {
            continue;
        }

        let from_county_id: i64 =
            row.try_get("from_id")?;

        let to_county_id: i64 =
            row.try_get("to_id")?;

        let lon: f64 =
            row.try_get("lon")?;

        let lat: f64 =
            row.try_get("lat")?;

        result.push(DetectedCrossing {
            track_index: a.index,

            crossing_time: interpolate_time(
                a.time,
                b.time,
                fraction,
            ),

            lat,
            lon,

            from_county_id,
            to_county_id,

            fraction,
        });
    }

    Ok(result)
}
