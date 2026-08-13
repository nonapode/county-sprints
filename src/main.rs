mod auth;
mod config;
mod db;
mod geo;
mod html;
mod intervals;
mod leaderboard;
mod model;
mod web;
mod webhook;

use anyhow::{Context, Result, anyhow};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, header::ACCEPT},
    response::{Html, IntoResponse},
    routing::{get, post},
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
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

/// Requires a valid session but does not restrict it to the athlete_id
/// being acted on.
///
/// Access to another athlete's Intervals.icu data (e.g. a coach account)
/// is not something this application can determine locally -- it depends
/// entirely on what the session's access token is allowed to see on
/// Intervals.icu's side. So instead of guessing here and blocking
/// legitimate requests, callers use the session's own access token to
/// talk to Intervals.icu for the requested athlete_id, and let
/// Intervals.icu's API return its own 401/403 if that token has no
/// access to that athlete's data.
async fn require_authenticated_session(
    state: &AppState,
    jar: &axum_extra::extract::cookie::CookieJar,
) -> Result<SessionAthlete> {
    current_session_athlete(state, jar).await
}

async fn sync_index(
    State(state): State<AppState>,
    jar: axum_extra::extract::cookie::CookieJar,
) -> Result<Html<String>, (axum::http::StatusCode, String)> {
    let session = current_session_athlete(&state, &jar)
    .await
    .map_err(http_error)?;

    let client =
        IntervalsClient::with_api_key(state.config.clone(), session.access_token.clone());
    let athletes = client
        .athletes()
        .await
        .map_err(http_error)?;
    let athletes = athletes
        .as_array()
        .ok_or_else(|| http_error(anyhow!("athletes response is not an array")))?;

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
.grid {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(260px, 1fr));
  gap: 1rem;
}
.button {
  display: inline-block;
  background: #2563eb;
  color: white;
  border-radius: 8px;
  padding: .6rem .9rem;
  text-decoration: none;
}
.small {
  color: #9ca3af;
}
.notice {
  background: #3b2f12;
  border: 1px solid #6b551c;
}
</style>
</head>
<body>
<h1>Synchronisation</h1>
"#,
    );

    if athletes.is_empty() {
        html.push_str(
            r#"<div class="card notice">
              Keine für diesen API-Key zugänglichen Athleten.
            </div>"#,
        );
    } else {
        html.push_str(&format!(
            r#"<div class="card small">
              {} zugängliche{} Athlet{} gefunden.
            </div>
            <div class="grid">"#,
            athletes.len(),
            if athletes.len() == 1 { "" } else { "n" },
            if athletes.len() == 1 { "" } else { "en" },
        ));

        for athlete in athletes {
            let athlete_id = athlete
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| athlete.get("id").and_then(Value::as_i64).map(|_| ""))
                .unwrap_or("");
            if athlete_id.is_empty() {
                continue;
            }
            let display_name = athlete
                .get("name")
                .or_else(|| athlete.get("display_name"))
                .and_then(Value::as_str)
                .unwrap_or(athlete_id);

            html.push_str(&format!(
                r#"<div class="card">
  <h2>{}</h2>
  <div class="small">Intervals.icu: {}</div>
  <p>
    <a class="button" href="/sync/{}">
      Aktivitäten anzeigen
    </a>
  </p>
</div>"#,
                html::escape(display_name),
                html::escape(athlete_id),
                url_segment(athlete_id),
            ));
        }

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

async fn sync_athlete(
    State(state): State<AppState>,
    Path(athlete_id): Path<String>,
    Query(query): Query<SyncQuery>,
    jar: axum_extra::extract::cookie::CookieJar,
) -> Result<Html<String>, (axum::http::StatusCode, String)> {
    let session = require_authenticated_session(&state, &jar)
        .await
        .map_err(http_error)?;

    /*
     * athlete_id is whichever athlete the session's access token is
     * pointed at, which is not necessarily the session's own athlete
     * (see require_authenticated_session). Import status, the default
     * "oldest" bound, and the display name shown on this page are all
     * tracked per local athlete row, so they're resolved against
     * athlete_id, not the session.
     */
    let client = IntervalsClient::with_api_key(state.config.clone(), session.access_token.clone());

    let target_display_name = ensure_accessible_athlete(
        &state,
        &client,
        &athlete_id,
    )
    .await
    .map_err(http_error)?;

    let target_athlete_id = local_athlete(&state.db, &athlete_id)
        .await
        .map_err(http_error)?
        .map(|(id, _)| id);

    /*
     * Default:
     *
     * oldest = start_time of last successfully imported activity
     * newest = now
     *
     * An explicit query value overrides the default.
     */
    let default_oldest = match target_athlete_id {
        Some(id) => db::last_synced_activity_time(&state.db, id)
            .await
            .map_err(http_error)?
            .unwrap_or_else(|| Utc::now() - Duration::days(30)),
        None => Utc::now() - Duration::days(30),
    };

    let oldest = parse_datetime_local(query.oldest.as_deref()).unwrap_or(default_oldest);

    let newest = parse_datetime_local(query.newest.as_deref()).unwrap_or_else(|| Utc::now());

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

        let imported = match target_athlete_id {
            Some(id) => activity_exists(&state.db, id, activity_id)
                .await
                .map_err(http_error)?,
            None => false,
        };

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
.row-progress {
  display: none;
  height: 6px;
  width: 220px;
  max-width: 100%;
  margin-top: .5rem;
  border-radius: 4px;
  background: #374151;
  overflow: hidden;
}
.row-progress.active {
  display: block;
}
.row-progress-bar {
  height: 100%;
  width: 30%;
  border-radius: 4px;
  background: #2563eb;
  animation: row-progress-indeterminate 1.1s ease-in-out infinite;
}
@keyframes row-progress-indeterminate {
  0% { margin-left: -30%; }
  100% { margin-left: 100%; }
}
.row-status {
  margin-top: .3rem;
  min-height: 1.1em;
  font-size: .9rem;
}
.row-status.ok {
  color: #4ade80;
}
.row-status.error {
  color: #f87171;
}
.activity-row.done {
  opacity: .6;
}
</style>
</head>
<body>
"#,
    );

    html.push_str(&format!(
        "<h1>Sync: {}</h1>",
        html::escape(&target_display_name)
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
<form id="import-all-form"
      method="post"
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
            html::escape(&oldest_input),
            html::escape(&newest_input),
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

        html.push_str(&format!(
            r#"<div class="card row activity-row" data-athlete-id="{}" data-activity-id="{}">"#,
            html::escape(&athlete_id),
            html::escape(&activity.id),
        ));

        html.push_str(&format!(
            r#"<div>
<strong>{}</strong>
<div class="meta">
{} · {} · {}
</div>
<div class="row-progress"><div class="row-progress-bar"></div></div>
<div class="row-status small"></div>
</div>"#,
            html::escape(&activity.name),
            html::escape(&activity.activity_type),
            html::escape(activity.start_time.as_deref().unwrap_or("")),
            distance,
        ));

        html.push_str(&format!(
            r#"<form class="import-form"
                     method="post"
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
<script>
async function importActivity(athleteId, activityId, row) {
  const progress = row.querySelector('.row-progress');
  const bar = row.querySelector('.row-progress-bar');
  const status = row.querySelector('.row-status');
  const button = row.querySelector('.import-form button');

  progress.classList.add('active');
  status.textContent = '';
  status.className = 'row-status small';
  if (button) button.disabled = true;

  try {
    const url = '/sync/' + encodeURIComponent(athleteId) +
      '/activities/' + encodeURIComponent(activityId) + '/import';
    const response = await fetch(url, {
      method: 'POST',
      headers: { Accept: 'application/json' },
    });
    const data = await response.json().catch(() => ({}));

    if (!response.ok || data.status !== 'ok') {
      throw new Error(data.message || ('HTTP ' + response.status));
    }

    progress.classList.remove('active');
    bar.style.animation = 'none';
    bar.style.width = '100%';

    const count = typeof data.crossings === 'number' ? data.crossings : null;
    status.textContent = count === null
      ? 'Importiert.'
      : ('Importiert · ' + count + (count === 1 ? ' Übertritt' : ' Übertritte'));
    status.classList.add('ok');

    row.classList.add('done');
    if (button) button.remove();

    return true;
  } catch (error) {
    progress.classList.remove('active');
    status.textContent = 'Fehler: ' + error.message;
    status.classList.add('error');
    if (button) button.disabled = false;

    return false;
  }
}

document.querySelectorAll('.activity-row .import-form').forEach((form) => {
  form.addEventListener('submit', (event) => {
    event.preventDefault();
    const row = form.closest('.activity-row');
    importActivity(row.dataset.athleteId, row.dataset.activityId, row);
  });
});

const importAllForm = document.getElementById('import-all-form');
if (importAllForm) {
  importAllForm.addEventListener('submit', async (event) => {
    event.preventDefault();

    const button = importAllForm.querySelector('button');
    const originalLabel = button ? button.textContent : '';
    const rows = Array.from(
      document.querySelectorAll('.activity-row:not(.done)')
    );

    if (button) button.disabled = true;

    let done = 0;
    const updateLabel = () => {
      if (button) {
        button.textContent =
          'Importiere … (' + done + '/' + rows.length + ')';
      }
    };
    updateLabel();

    await Promise.allSettled(
      rows.map((row) =>
        importActivity(
          row.dataset.athleteId,
          row.dataset.activityId,
          row
        ).then((ok) => {
          if (ok) done += 1;
          updateLabel();
        })
      )
    );

    if (button) {
      button.textContent =
        rows.length > 0
          ? 'Fertig (' + done + '/' + rows.length + ')'
          : originalLabel;
    }
  });
}
</script>
</body>
</html>"#,
    );

    Ok(Html(html))
}

async fn sync_import_activity(
    State(state): State<AppState>,
    Path((athlete_id, activity_id)): Path<(String, String)>,
    jar: axum_extra::extract::cookie::CookieJar,
    headers: HeaderMap,
) -> Result<axum::response::Response, (axum::http::StatusCode, String)> {
    let session = require_authenticated_session(&state, &jar)
        .await
        .map_err(http_error)?;

    let wants_json = wants_json_response(&headers);

    let client = IntervalsClient::with_api_key(state.config.clone(), session.access_token.clone());

    ensure_accessible_athlete(
        &state,
        &client,
        &athlete_id,
    )
    .await
    .map_err(http_error)?;

    match process_activity_with_client(
        state.clone(),
        athlete_id.clone(),
        activity_id.clone(),
        &client,
    )
    .await
    {
        Ok(crossings) => {
            if wants_json {
                Ok(Json(serde_json::json!({
                    "status": "ok",
                    "activity_id": activity_id,
                    "crossings": crossings,
                }))
                .into_response())
            } else {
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
                    html::escape(&activity_id),
                    url_segment(&athlete_id),
                ))
                .into_response())
            }
        }
        Err(error) => {
            if wants_json {
                tracing::error!(
                    error = ?error,
                    activity_id = %activity_id,
                    "activity import failed"
                );

                Ok((
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "status": "error",
                        "message": error.to_string(),
                    })),
                )
                    .into_response())
            } else {
                Err(http_error(error))
            }
        }
    }
}

/// True if the client explicitly asked for a JSON response (used by the
/// AJAX import flow), rather than the classic full-page HTML fallback.
fn wants_json_response(headers: &HeaderMap) -> bool {
    headers
        .get(ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("application/json"))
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
    let session = require_authenticated_session(&state, &jar)
        .await
        .map_err(http_error)?;

    let oldest =
        parse_datetime_local(Some(&form.oldest)).unwrap_or_else(|| Utc::now() - Duration::days(30));

    let newest = parse_datetime_local(Some(&form.newest)).unwrap_or_else(|| Utc::now());

    let client = IntervalsClient::with_api_key(state.config.clone(), session.access_token.clone());

    ensure_accessible_athlete(
        &state,
        &client,
        &athlete_id,
    )
    .await
    .map_err(http_error)?;

    let target_athlete_id = local_athlete(&state.db, &athlete_id)
        .await
        .map_err(http_error)?
        .map(|(id, _)| id);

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

        let imported = match target_athlete_id {
            Some(id) => activity_exists(&state.db, id, activity_id)
                .await
                .map_err(http_error)?,
            None => false,
        };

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

        process_activity_with_client(
            state.clone(),
            athlete_id.clone(),
            activity_id.to_string(),
            &client,
        )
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

/// Verify that the current authentication token can access an athlete and
/// ensure that the athlete exists in the local database. This is required for
/// importing activities belonging to athletes that have never authenticated
/// with county-sprints themselves.
async fn ensure_accessible_athlete(
    state: &AppState,
    client: &IntervalsClient,
    athlete_id: &str,
) -> Result<String> {
    let athlete = client
        .athlete(athlete_id)
        .await
        .with_context(|| {
            format!(
                "cannot access Intervals.icu athlete {} with current authentication token",
                athlete_id
            )
        })?;

    let display_name = athlete
        .get("name")
        .or_else(|| athlete.get("display_name"))
        .and_then(Value::as_str)
        .unwrap_or(athlete_id)
        .to_string();

    db::ensure_local_athlete(
        &state.db,
        athlete_id,
        &display_name,
    )
    .await?;

    Ok(display_name)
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

/// Resolves the local database id and display name for an Intervals.icu
/// athlete id, if that athlete has ever logged in locally (via OAuth or an
/// API key). Used when browsing/importing an athlete other than the
/// current session, since import status, "last synced" bookkeeping, and
/// the athlete's display name are tracked per local athlete row, not per
/// session.
async fn local_athlete(db: &PgPool, intervals_athlete_id: &str) -> Result<Option<(i64, String)>> {
    let row = sqlx::query(
        r#"
        SELECT id, display_name
        FROM athletes
        WHERE intervals_athlete_id = $1
        "#,
    )
    .bind(intervals_athlete_id)
    .fetch_optional(db)
    .await?;

    use sqlx::Row;

    Ok(row.map(|row| (row.get("id"), row.get("display_name"))))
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

fn url_segment(value: &str) -> String {
    urlencoding::encode(value).into_owned()
}

fn url_query(value: &str) -> String {
    urlencoding::encode(value).into_owned()
}

/// Normal processing entry point used by the webhook path.
/// The OAuth access token is loaded from the local athlete row.
pub async fn process_activity(
    state: AppState,
    intervals_athlete_id: String,
    activity_id: String,
) -> Result<usize> {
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

    let client = IntervalsClient::with_access_token(state.config.clone(), access_token);

    process_activity_with_client(state, intervals_athlete_id, activity_id, &client).await
}

/// Same processing pipeline, but with an explicitly supplied Intervals client,
/// so callers that already have a client (or a token that should not be
/// looked up again) can reuse it.
pub async fn process_activity_with_client(
    state: AppState,
    intervals_athlete_id: String,
    activity_id: String,
    client: &IntervalsClient,
) -> Result<usize> {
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
        return Ok(0);
    }

    let mut tx = state.db.begin().await?;

    let activity_db_id =
        db::ensure_activity(&mut tx, athlete_db_id, &activity_id, start_time, &activity).await?;

    db::delete_activity_crossings(&mut tx, activity_db_id).await?;

    let mut crossing_count = 0usize;

    let crossings = geo::crossings_for_track(&state.db, &points).await?;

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

    db::mark_activity_processed(&mut tx, activity_db_id).await?;
    tx.commit().await?;

    tracing::info!(
        activity_id = %activity_id,
        crossings = crossing_count,
        "activity processed"
    );

    Ok(crossing_count)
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
