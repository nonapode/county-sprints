use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;

use crate::model::{DetectedCrossing, TrackPoint};

pub fn interpolate_time(a: DateTime<Utc>, b: DateTime<Utc>, fraction: f64) -> DateTime<Utc> {
    let fraction = fraction.clamp(0.0, 1.0);

    let duration_ms = (b - a).num_milliseconds();

    a + Duration::milliseconds((duration_ms as f64 * fraction).round() as i64)
}

/// Detects all county crossings along an entire GPS track in a single
/// database round trip.
///
/// This used to run once per consecutive point pair, i.e. one round trip
/// per GPS sample (tens of thousands for a multi-hour activity), each
/// paying full network/connection overhead for what is usually a no-op
/// (most segments stay inside a single county). This version batches every
/// segment of the track into one query via `UNNEST ... WITH ORDINALITY`,
/// so the per-segment geometry logic is unchanged (endpoint county lookup
/// via the GiST index, boundary intersection, `ST_LineLocatePoint` for the
/// fractional position) but it now runs once per activity instead of once
/// per segment.
pub async fn crossings_for_track(
    db: &PgPool,
    points: &[TrackPoint],
) -> Result<Vec<DetectedCrossing>> {
    if points.len() < 2 {
        return Ok(Vec::new());
    }

    let segment_count = points.len() - 1;
    let mut lon1 = Vec::with_capacity(segment_count);
    let mut lat1 = Vec::with_capacity(segment_count);
    let mut lon2 = Vec::with_capacity(segment_count);
    let mut lat2 = Vec::with_capacity(segment_count);

    for pair in points.windows(2) {
        lon1.push(pair[0].lon);
        lat1.push(pair[0].lat);
        lon2.push(pair[1].lon);
        lat2.push(pair[1].lat);
    }

    let rows = sqlx::query(
        r#"
        WITH segments AS (
            SELECT
                ordinality AS idx,
                ST_SetSRID(ST_MakePoint(lon1, lat1), 4326) AS p1,
                ST_SetSRID(ST_MakePoint(lon2, lat2), 4326) AS p2
            FROM UNNEST($1::float8[], $2::float8[], $3::float8[], $4::float8[])
                WITH ORDINALITY AS t(lon1, lat1, lon2, lat2, ordinality)
        ),

        track AS (
            SELECT
                idx,
                p1,
                p2,
                ST_MakeLine(p1, p2) AS line
            FROM segments
        ),

        endpoint_counties AS (
            SELECT
                t.idx,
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
                e.idx,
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
            idx,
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

        ORDER BY idx, fraction
        "#,
    )
    .bind(&lon1)
    .bind(&lat1)
    .bind(&lon2)
    .bind(&lat2)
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

        // idx is the 1-based ordinality of the segment within the
        // batched UNNEST, i.e. segment i is (points[i - 1], points[i]).
        let idx: i64 = row.try_get("idx")?;
        let segment = (idx - 1) as usize;

        let a = &points[segment];
        let b = &points[segment + 1];

        let from_county_id: i64 = row.try_get("from_id")?;

        let to_county_id: i64 = row.try_get("to_id")?;

        let lon: f64 = row.try_get("lon")?;

        let lat: f64 = row.try_get("lat")?;

        result.push(DetectedCrossing {
            track_index: a.index,

            crossing_time: interpolate_time(a.time, b.time, fraction),

            lat,
            lon,

            from_county_id,
            to_county_id,

            fraction,
        });
    }

    Ok(result)
}
