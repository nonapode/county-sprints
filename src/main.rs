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
    extract::{Path, Query, State},
    response::{Html, Json},
    routing::{get, post},
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower_http::trace::TraceLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::{config::Config, db::SessionAthlete, intervals::IntervalsClient, model::TrackPoint};

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub config: Config,
}

#[derive(Debug, Deserialize)]
pub struct SyncQuery {
    pub oldest: Option<String>,
    pub newest: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SyncActivity {
    pub id: String,
    pub name: String,
    pub activity_type: String,
    pub start_time: Option<String>,
    pub distance: Option<f64>,
    pub imported: bool,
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
        .route(
            "/api-key/start",
            get(auth::api_key_start).post(auth::api_key_login),
        )
        .route("/logout", get(auth::logout))
        .route("/webhooks/intervals", post(webhook::receive))
        .route("/api/leaderboard", get(leaderboard::api))
        .route("/sync", get(sync_index))
        .route("/sync/{athlete_id}", get(sync_athlete))
        .route(
            "/sync/{athlete_id}/activities/{activity_id}/import",
            post(sync_import_activity),
        )
        .route(
            "/sync/{athlete_id}/import-visible",
            post(sync_import_visible),
        )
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

async fn current_session_athlete(
    state: &AppState,
    jar: &axum_extra::extract::cookie::CookieJar,
) -> Result<SessionAthlete> {
    let cookie = jar.get("county_session").context("not authenticated")?;

    db::session_athlete(&state.db, cookie.value())
        .await?
        .context("session is invalid or expired")
}

async fn require_athlete_access(
    state: &AppState,
    jar: &axum_extra::extract::cookie::CookieJar,
    athlete_id: &str,
) -> Result<SessionAthlete> {
    let session = current_session_athlete(state, jar).await?;

    if session.intervals_athlete_id != athlete_id {
        return Err(anyhow!(
            "current authentication token has no access to athlete {}",
            athlete_id
        ));
    }

    Ok(session)
}

async fn sync_index(
    State(state): State<AppState>,
    jar: axum_extra::extract::cookie::CookieJar,
) -> Result<Html<String>, (axum::http::StatusCode, String)> {
    let session = current_session_athlete(&state, &jar)
        .await
        .map_err(http_error)?;

    let html = format!(
        r#"<!doctype html>
<html lang="de">
<head>
<meta charset="utf-8">
<meta name="viewport"
      content="width=device-width,initial-scale=1">
<title>Sync · Landkreis-Sprints</title>
<style>
body {{
  font-family: system-ui, sans-serif;
  max-width: 900px;
  margin: 0 auto;
  padding: 1rem;
  background: #111827;
  color: #f9fafb;
}}
a {{
  color: #93c5fd;
}}
.card {{
  background: #1f2937;
  border-radius: 12px;
  padding: 1rem;
  margin: 1rem 0;
}}
.button {{
  display: inline-block;
  background: #2563eb;
  color: white;
  border-radius: 8px;
  padding: .6rem .9rem;
  text-decoration: none;
  border: 0;
  cursor: pointer;
}}
.small {{
  color: #9ca3af;
}}
</style>
</head>
<body>
<h1>Synchronisation</h1>

<div class="card">
  <h2>{}</h2>
  <div class="small">
    Intervals.icu Athlete: {}
  </div>

  <p>
    <a class="button"
       href="/sync/{}">
      Aktivitäten anzeigen
    </a>
  </p>
</div>

<p>
  <a href="/">← Leaderboard</a>
</p>
</body>
</html>"#,
        web_escape(&session.display_name),
        web_escape(&session.intervals_athlete_id),
        url_segment(&session.intervals_athlete_id),
    );

    Ok(Html(html))
}

async fn sync_athlete(
    State(state): State<AppState>,
    Path(athlete_id): Path<String>,
    Query(query): Query<SyncQuery>,
    jar: axum_extra::extract::cookie::CookieJar,
) -> Result<Html<String>, (axum::http::StatusCode, String)> {
    let session = require_athlete_access(&state, &jar, &athlete_id)
        .await
        .map_err(http_error)?;

    /*
     * Default:
     *
     * oldest = start_time of last successfully imported activity
     * newest = now
     *
     * An explicit query value overrides the default.
     */
    let default_oldest = db::last_synced_activity_time(&state.db, session.id)
        .await
        .map_err(http_error)?
        .unwrap_or_else(|| Utc::now() - Duration::days(30));

    let oldest = parse_datetime_local(query.oldest.as_deref()).unwrap_or(default_oldest);

    let newest = parse_datetime_local(query.newest.as_deref()).unwrap_or_else(|| Utc::now());

    let client = IntervalsClient::with_api_key(state.config.clone(), session.access_token.clone());

    let activities = client
        .activities(
            &athlete_id,
            &oldest.format("%Y-%m-%d").to_string(),
            &newest.format("%Y-%m-%d").to_string(),
        )
        .await
        .map_err(http_error)?;

    let activities = activities
        .as_array()
        .ok_or_else(|| http_error(anyhow!("activities response is not an array")))?;

    let mut visible = Vec::<SyncActivity>::new();

    for activity in activities {
        let Some(activity_id) = activity.get("id").and_then(Value::as_str) else {
            continue;
        };

        let imported = activity_exists(&state.db, session.id, activity_id)
            .await
            .map_err(http_error)?;

        if imported {
            continue;
        }

        let name = activity
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Aktivität");

        let activity_type = activity.get("type").and_then(Value::as_str).unwrap_or("");

        let start_time = activity
            .get("start_date_local")
            .or_else(|| activity.get("start_date"))
            .and_then(Value::as_str);

        let distance = activity.get("distance").and_then(Value::as_f64);

        visible.push(SyncActivity {
            id: activity_id.to_string(),
            name: name.to_string(),
            activity_type: activity_type.to_string(),
            start_time: start_time.map(str::to_string),
            distance,
            imported: false,
        });
    }
    let mut html = String::from(
        r#"<!doctype html>
<html lang="de">
<head>
<meta charset="utf-8">
<meta name="viewport"
      content="width=device-width,initial-scale=1">
<title>Sync · Landkreis-Sprints</title>
<style>
body {
  font-family: system-ui, sans-serif;
  max-width: 1000px;
  margin: 0 auto;
  padding: 1rem;
  background: #111827;
  color: #f9fafb;
}
a {
  color: #93c5fd;
}
.card {
  background: #1f2937;
  border-radius: 12px;
  padding: 1rem;
  margin: 1rem 0;
}
.filters {
  display: grid;
  grid-template-columns:
    repeat(auto-fit,minmax(220px,1fr));
  gap: 1rem;
}
.row {
  display: flex;
  gap: 1rem;
  align-items: center;
  justify-content: space-between;
  flex-wrap: wrap;
  padding: .8rem 0;
  border-bottom: 1px solid #374151;
}
.meta {
  color: #9ca3af;
  font-size: .9rem;
}
.button {
  border: 0;
  background: #2563eb;
  color: white;
  border-radius: 8px;
  padding: .55rem .8rem;
  text-decoration: none;
  cursor: pointer;
}
.button.secondary {
  background: #374151;
}
input[type="datetime-local"] {
  width: 100%;
  box-sizing: border-box;
  margin-top: .3rem;
  padding: .55rem;
  border-radius: 8px;
  border: 1px solid #4b5563;
  background: #111827;
  color: #f9fafb;
}
</style>
</head>
<body>
"#,
    );

    html.push_str(&format!(
        "<h1>Sync: {}</h1>",
        web_escape(&session.display_name)
    ));

    html.push_str(
        r#"<p>
<a href="/sync">← Nutzer</a>
</p>"#,
    );

    let oldest_input = format_datetime_local(oldest);

    let newest_input = format_datetime_local(newest);

    html.push_str(&format!(
        r#"<div class="card">
<form method="get"
      action="/sync/{}">
<div class="filters">
<div>
<label for="oldest">Von</label>
<input
  id="oldest"
  name="oldest"
  type="datetime-local"
  value="{}">
</div>

<div>
<label for="newest">Bis</label>
<input
  id="newest"
  name="newest"
  type="datetime-local"
  value="{}">
</div>
</div>

<p>
<button class="button"
        type="submit">
  Aktivitäten laden
</button>
</p>
</form>
</div>"#,
        url_segment(&athlete_id),
        oldest_input,
        newest_input,
    ));

    html.push_str(&format!(
        r#"<div class="card">
<strong>{} Aktivitäten gefunden,
{} davon noch nicht importiert.</strong>
</div>"#,
        activities.len(),
        visible.len(),
    ));

    if !visible.is_empty() {
        html.push_str(&format!(
            r#"<div class="card">
<form method="post"
      action="/sync/{}/import-visible">
<input type="hidden"
       name="oldest"
       value="{}">
<input type="hidden"
       name="newest"
       value="{}">
<button class="button"
        type="submit">
  Alle sichtbaren importieren
</button>
</form>
</div>"#,
            url_segment(&athlete_id),
            web_escape(&oldest_input),
            web_escape(&newest_input),
        ));
    }

    if visible.is_empty() {
        html.push_str(
            r#"<div class="card">
              Keine nicht importierten Aktivitäten
              im gewählten Zeitraum.
            </div>"#,
        );
    }

    for activity in &visible {
        let distance = activity
            .distance
            .map(|m| format!("{:.1} km", m / 1000.0))
            .unwrap_or_else(|| "—".into());

        html.push_str(r#"<div class="card row">"#);

        html.push_str(&format!(
            r#"<div>
<strong>{}</strong>
<div class="meta">
{} · {} · {}
</div>
</div>"#,
            web_escape(&activity.name),
            web_escape(&activity.activity_type),
            web_escape(activity.start_time.as_deref().unwrap_or("")),
            distance,
        ));

        html.push_str(&format!(
            r#"<form method="post"
                     action="/sync/{}/activities/{}/import">
<button class="button"
        type="submit">
  Analysieren
</button>
</form>"#,
            url_segment(&athlete_id),
            url_segment(&activity.id),
        ));

        html.push_str("</div>");
    }
    html.push_str(
        r#"<p>
<a href="/">← Leaderboard</a>
</p>
</body>
</html>"#,
    );

    Ok(Html(html))
}

async fn sync_import_activity(
    State(state): State<AppState>,
    Path((athlete_id, activity_id)): Path<(String, String)>,
    jar: axum_extra::extract::cookie::CookieJar,
) -> Result<Html<String>, (axum::http::StatusCode, String)> {
    require_athlete_access(&state, &jar, &athlete_id)
        .await
        .map_err(http_error)?;

    process_activity(state.clone(), athlete_id.clone(), activity_id.clone())
        .await
        .map_err(http_error)?;

    Ok(Html(format!(
        r#"<!doctype html>
<html lang="de">
<head>
<meta charset="utf-8">
<meta http-equiv="refresh"
      content="1; url=/sync/{}">
<title>Aktivität importiert</title>
</head>
<body>
<p>
Aktivität {} wurde importiert.
</p>
<p>
<a href="/sync/{}">Weiter</a>
</p>
</body>
</html>"#,
        url_segment(&athlete_id),
        web_escape(&activity_id),
        url_segment(&athlete_id),
    )))
}

#[derive(Debug, Deserialize)]
struct ImportVisibleForm {
    oldest: String,
    newest: String,
}

#[axum::debug_handler]
async fn sync_import_visible(
    State(state): State<AppState>,
    Path(athlete_id): Path<String>,
    jar: axum_extra::extract::cookie::CookieJar,
    axum::Form(form): axum::Form<ImportVisibleForm>,
) -> Result<Html<String>, (axum::http::StatusCode, String)> {
    let session = require_athlete_access(&state, &jar, &athlete_id)
        .await
        .map_err(http_error)?;

    let oldest =
        parse_datetime_local(Some(&form.oldest)).unwrap_or_else(|| Utc::now() - Duration::days(30));

    let newest = parse_datetime_local(Some(&form.newest)).unwrap_or_else(|| Utc::now());

    let client = IntervalsClient::with_api_key(state.config.clone(), session.access_token.clone());

    let activities = client
        .activities(
            &athlete_id,
            &oldest.format("%Y-%m-%d").to_string(),
            &newest.format("%Y-%m-%d").to_string(),
        )
        .await
        .map_err(http_error)?;

    let activities = activities
        .as_array()
        .ok_or_else(|| http_error(anyhow!("activities response is not an array")))?;

    for activity in activities {
        let Some(activity_id) = activity.get("id").and_then(Value::as_str) else {
            continue;
        };

        let imported = activity_exists(&state.db, session.id, activity_id)
            .await
            .map_err(http_error)?;

        if imported {
            continue;
        }

        /*
         * The API's date parameters operate at day precision,
         * so the exact time range is checked again here before
         * importing.
         */
        let Some(activity_time) = activity_start_time(activity) else {
            continue;
        };

        if activity_time < oldest || activity_time > newest {
            continue;
        }

        process_activity(state.clone(), athlete_id.clone(), activity_id.to_string())
            .await
            .map_err(http_error)?;
    }

    Ok(Html(format!(
        r#"<!doctype html>
<html lang="de">
<head>
<meta charset="utf-8">
<meta http-equiv="refresh"
      content="1; url=/sync/{}?oldest={}&newest={}">
<title>Synchronisation</title>
</head>
<body>
<p>
Aktivitäten werden importiert …
</p>
<p>
<a href="/sync/{}">Weiter</a>
</p>
</body>
</html>"#,
        url_segment(&athlete_id),
        url_query(&form.oldest),
        url_query(&form.newest),
        url_segment(&athlete_id),
    )))
}

async fn activity_exists(db: &PgPool, athlete_id: i64, activity_id: &str) -> Result<bool> {
    let row = sqlx::query(
        r#"
            SELECT EXISTS (
                SELECT 1
                FROM activities
                WHERE athlete_id = $1
                  AND intervals_activity_id = $2
            ) AS exists
            "#,
    )
    .bind(athlete_id)
    .bind(activity_id)
    .fetch_one(db)
    .await?;

    use sqlx::Row;

    Ok(row.try_get("exists")?)
}

fn activity_start_time(activity: &Value) -> Option<DateTime<Utc>> {
    let value = activity
        .get("start_date")
        .or_else(|| activity.get("start_date_local"))?;

    value
        .as_str()
        .and_then(|value| parse_datetime_local(Some(value)))
}

fn parse_datetime_local(value: Option<&str>) -> Option<DateTime<Utc>> {
    let value = value?;

    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.with_timezone(&Utc));
    }

    if let Ok(parsed) = DateTime::parse_from_str(value, "%Y-%m-%dT%H:%M") {
        return Some(parsed.with_timezone(&Utc));
    }

    /*
     * datetime-local has no timezone information.
     *
     * We interpret it in the server/browser-independent
     * local convention only for range comparison. For the UI,
     * the selected values are sent back unchanged.
     *
     * Since the application is intended to run in one local
     * environment for now, this is sufficient.
     */
    chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M")
        .ok()
        .map(|naive| DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc))
}

fn format_datetime_local(value: DateTime<Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M").to_string()
}

fn http_error(error: anyhow::Error) -> (axum::http::StatusCode, String) {
    tracing::error!(
        error = ?error,
        "request failed"
    );

    (
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        error.to_string(),
    )
}

fn web_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn url_segment(value: &str) -> String {
    urlencoding::encode(value).into_owned()
}

fn url_query(value: &str) -> String {
    urlencoding::encode(value).into_owned()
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

    let (latitudes, longitudes) = IntervalsClient::latlng_values(streams)
        .ok_or_else(|| anyhow!("Intervals.icu response has no usable latlng stream"))?;

    let length = times.len().min(latitudes.len()).min(longitudes.len());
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

        if !seconds.is_finite() || !lat.is_finite() || !lon.is_finite() {
            continue;
        }

        if !(-90.0..=90.0).contains(&lat) {
            continue;
        }

        if !(-180.0..=180.0).contains(&lon) {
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
