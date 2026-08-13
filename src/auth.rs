use axum::{
    extract::{Form, Query, State},
    response::{Html, IntoResponse, Redirect},
};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use rand::{
    distr::{Alphanumeric, SampleString},
    rng,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{AppState, db, intervals::IntervalsClient};

#[derive(Debug, Deserialize)]
pub struct OAuthCallback {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ApiKeyLoginForm {
    pub api_key: String,
}

pub async fn start(State(state): State<AppState>) -> impl IntoResponse {
    let oauth_state = {
        let mut rng = rng();
        Alphanumeric.sample_string(&mut rng, 48)
    };

    if let Err(error) = db::delete_old_oauth_states(&state.db).await {
        tracing::error!(%error, "cannot clean OAuth states");
        return "internal error".into_response();
    }

    if let Err(error) = db::delete_expired_sessions(&state.db).await {
        tracing::error!(%error, "cannot clean expired sessions");
    }

    if let Err(error) = sqlx::query("INSERT INTO oauth_states(state) VALUES ($1)")
        .bind(&oauth_state)
        .execute(&state.db)
        .await
    {
        tracing::error!(%error, "cannot create OAuth state");
        return "internal error".into_response();
    }

    let client = IntervalsClient::new(state.config.clone());

    let authorize_url = match client.oauth_authorize_url(&oauth_state) {
        Ok(url) => url,
        Err(error) => {
            tracing::error!(
                %error,
                "cannot construct OAuth authorize URL"
            );
            return "cannot construct OAuth URL".into_response();
        }
    };

    Redirect::to(&authorize_url).into_response()
}

/// Development/workaround login using a personal Intervals.icu API key.
///
/// GET /api-key/start shows the form.
/// POST /api-key/start validates the key against athlete/0, creates/updates
/// the local athlete and creates the normal county-sprints session.
pub async fn api_key_start() -> Html<String> {
    Html(
        r#"<!doctype html>
<html lang="de">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Mit Intervals.icu API-Key anmelden</title>
<style>
body{font-family:system-ui,sans-serif;max-width:680px;margin:0 auto;padding:2rem;background:#111827;color:#f9fafb}
a{color:#93c5fd}.card{background:#1f2937;border-radius:12px;padding:1.5rem;margin-top:1rem}
input{box-sizing:border-box;width:100%;background:#111827;color:#f9fafb;border:1px solid #4b5563;border-radius:8px;padding:.75rem;margin:.5rem 0 1rem}
button{background:#2563eb;color:white;border:0;border-radius:8px;padding:.7rem 1rem;cursor:pointer}
.small{color:#9ca3af;font-size:.9rem}
</style>
</head>
<body>
<a href="/">← Landkreis-Sprints</a>
<div class="card">
<h1>Mit Intervals.icu API-Key anmelden</h1>
<p>Dein persönlicher Intervals.icu API-Key wird direkt gegen Intervals.icu geprüft. Der Besitzer des API-Keys wird als Benutzer verwendet.</p>
<form method="post" action="/api-key/start">
<label for="api_key">API-Key</label>
<input id="api_key" name="api_key" type="password" autocomplete="off" required>
<button type="submit">Anmelden</button>
</form>
<p class="small">Für diese lokale Entwicklungs-/Workaround-Variante wird der API-Key serverseitig für die spätere Aktivitätsverarbeitung gespeichert. Für Produktion sollten wir ihn verschlüsselt speichern.</p>
</div>
</body>
</html>"#.to_string(),
    )
}

pub async fn api_key_login(
    State(state): State<AppState>,
    Form(form): Form<ApiKeyLoginForm>,
) -> impl IntoResponse {
    let api_key = form.api_key.trim().to_string();

    if api_key.is_empty() {
        return Html(api_key_error("API-Key darf nicht leer sein")).into_response();
    }

    let client = IntervalsClient::with_api_key(state.config.clone(), api_key.clone());

    let owner = match client.owner().await {
        Ok(owner) => owner,
        Err(error) => {
            tracing::warn!(error = %error, "Intervals.icu API-key login failed");
            return Html(api_key_error(
                "API-Key konnte bei Intervals.icu nicht verifiziert werden",
            ))
            .into_response();
        }
    };

    let athlete_id = match athlete_id_from_value(&owner) {
        Some(id) => id,
        None => {
            tracing::error!("Intervals.icu owner response has no athlete id");
            return Html(api_key_error(
                "Intervals.icu hat für den API-Key keinen Athleten geliefert",
            ))
            .into_response();
        }
    };

    let display_name = owner
        .get("name")
        .or_else(|| owner.get("display_name"))
        .and_then(Value::as_str)
        .unwrap_or("Intervals.icu athlete");

    let athlete_db_id =
        match db::upsert_api_key_athlete(&state.db, &athlete_id, display_name, &api_key).await {
            Ok(id) => id,
            Err(error) => {
                tracing::error!(%error, "cannot store API-key athlete");
                return Html(api_key_error("Benutzer konnte nicht gespeichert werden"))
                    .into_response();
            }
        };

    let session_token = {
        let mut rng = rng();
        Alphanumeric.sample_string(&mut rng, 64)
    };

    if let Err(error) = db::create_session(&state.db, athlete_db_id, &session_token).await {
        tracing::error!(%error, "cannot create API-key login session");
        return Html(api_key_error("Session konnte nicht erstellt werden")).into_response();
    }

    let cookie = Cookie::build(("county_session", session_token))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.config.cookie_secure);

    let jar = CookieJar::new().add(cookie);

    (jar, Redirect::to("/")).into_response()
}

fn athlete_id_from_value(value: &Value) -> Option<String> {
    value
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            value
                .get("id")
                .and_then(Value::as_i64)
                .map(|id| id.to_string())
        })
}

fn api_key_error(message: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="de">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>API-Key Login</title>
<style>
body{{font-family:system-ui,sans-serif;max-width:680px;margin:0 auto;padding:2rem;background:#111827;color:#f9fafb}}
a{{color:#93c5fd}}.card{{background:#1f2937;border-radius:12px;padding:1.5rem;margin-top:1rem}}
button{{background:#2563eb;color:white;border:0;border-radius:8px;padding:.7rem 1rem;text-decoration:none}}
</style>
</head>
<body>
<a href="/api-key/start">← zurück</a>
<div class="card">
<h1>Login fehlgeschlagen</h1>
<p>{}</p>
<p><a href="/api-key/start">Erneut versuchen</a></p>
</div>
</body>
</html>"#,
        escape_html(message)
    )
}

pub async fn callback(
    State(state): State<AppState>,
    Query(query): Query<OAuthCallback>,
) -> impl IntoResponse {
    if query.error.is_some() {
        return "Intervals.icu authorization denied".into_response();
    }

    let Some(code) = query.code else {
        return "missing OAuth code".into_response();
    };

    let Some(oauth_state) = query.state else {
        return "missing OAuth state".into_response();
    };

    let state_row = sqlx::query(
        r#"
        DELETE FROM oauth_states
        WHERE state = $1
          AND created_at > now() - interval '10 minutes'
        RETURNING state
        "#,
    )
    .bind(oauth_state)
    .fetch_optional(&state.db)
    .await;

    match state_row {
        Ok(Some(_)) => {}
        Ok(None) => return "invalid or expired OAuth state".into_response(),
        Err(error) => {
            tracing::error!(%error, "OAuth state validation failed");
            return "internal error".into_response();
        }
    }

    let client = IntervalsClient::new(state.config.clone());

    let response = match client.exchange_code(&code).await {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, "OAuth token exchange failed");
            return "OAuth token exchange failed".into_response();
        }
    };

    let (access_token, scope, athlete_id, display_name) =
        match IntervalsClient::token_data(&response) {
            Ok(value) => value,
            Err(error) => {
                tracing::error!(%error, "invalid OAuth token response");
                return "invalid OAuth response".into_response();
            }
        };

    let athlete_db_id = match db::upsert_oauth_athlete(
        &state.db,
        &athlete_id,
        &display_name,
        &access_token,
        &scope,
    )
    .await
    {
        Ok(id) => id,
        Err(error) => {
            tracing::error!(%error, "cannot store OAuth athlete");
            return "cannot store athlete".into_response();
        }
    };

    let session_token = {
        let mut rng = rng();
        Alphanumeric.sample_string(&mut rng, 64)
    };

    if let Err(error) = db::create_session(&state.db, athlete_db_id, &session_token).await {
        tracing::error!(%error, "cannot create session");
        return "cannot create session".into_response();
    }

    let cookie = Cookie::build(("county_session", session_token))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Lax)
        .secure(state.config.cookie_secure);

    let jar = CookieJar::new().add(cookie);

    (jar, Redirect::to("/")).into_response()
}

pub async fn logout(State(state): State<AppState>, jar: CookieJar) -> impl IntoResponse {
    if let Some(cookie) = jar.get("county_session") {
        let _ = db::delete_session(&state.db, cookie.value()).await;
    }

    let jar = jar.remove(Cookie::build("county_session").path("/"));

    (jar, Redirect::to("/")).into_response()
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
