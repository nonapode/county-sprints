use axum::{
    extract::{Query, State},
    response::{IntoResponse, Redirect},
};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use rand::{
    distr::{Alphanumeric, SampleString},
    rng,
};
use serde::Deserialize;

use crate::{AppState, db, intervals::IntervalsClient};

#[derive(Debug, Deserialize)]
pub struct OAuthCallback {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

pub async fn start(State(state): State<AppState>) -> impl IntoResponse {
    // Important: ThreadRng must not live across an await.
    let oauth_state = {
        let mut rng = rng();
        Alphanumeric.sample_string(&mut rng, 48)
    };

    if let Err(error) = db::delete_old_oauth_states(&state.db).await {
        tracing::error!(
            %error,
            "cannot clean OAuth states"
        );

        return "internal error".into_response();
    }

    if let Err(error) = sqlx::query("INSERT INTO oauth_states(state) VALUES ($1)")
        .bind(&oauth_state)
        .execute(&state.db)
        .await
    {
        tracing::error!(
            %error,
            "cannot create OAuth state"
        );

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
        WHERE
            state = $1
            AND created_at > now() - interval '10 minutes'
        RETURNING state
        "#,
    )
    .bind(oauth_state)
    .fetch_optional(&state.db)
    .await;

    match state_row {
        Ok(Some(_)) => {}

        Ok(None) => {
            return "invalid or expired OAuth state".into_response();
        }

        Err(error) => {
            tracing::error!(
                %error,
                "OAuth state validation failed"
            );

            return "internal error".into_response();
        }
    }

    let client = IntervalsClient::new(state.config.clone());

    let response = match client.exchange_code(&code).await {
        Ok(response) => response,

        Err(error) => {
            tracing::error!(
                %error,
                "OAuth token exchange failed"
            );

            return "OAuth token exchange failed".into_response();
        }
    };

    let (access_token, scope, athlete_id, display_name) =
        match IntervalsClient::token_data(&response) {
            Ok(value) => value,

            Err(error) => {
                tracing::error!(
                    %error,
                    "invalid OAuth token response"
                );

                return "invalid OAuth response".into_response();
            }
        };

    let row = sqlx::query(
        r#"
        INSERT INTO athletes (
            intervals_athlete_id,
            display_name,
            access_token,
            scopes
        )
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (intervals_athlete_id)
        DO UPDATE SET
            display_name = EXCLUDED.display_name,
            access_token = EXCLUDED.access_token,
            scopes = EXCLUDED.scopes,
            updated_at = now()
        RETURNING id
        "#,
    )
    .bind(&athlete_id)
    .bind(&display_name)
    .bind(&access_token)
    .bind(&scope)
    .fetch_one(&state.db)
    .await;

    use sqlx::Row;

    let athlete_db_id: i64 = match row {
        Ok(row) => match row.try_get("id") {
            Ok(id) => id,

            Err(error) => {
                tracing::error!(
                    %error,
                    "invalid athlete row"
                );

                return "internal error".into_response();
            }
        },

        Err(error) => {
            tracing::error!(
                %error,
                "cannot store athlete"
            );

            return "cannot store athlete".into_response();
        }
    };

    let session_token = {
        let mut rng = rng();
        Alphanumeric.sample_string(&mut rng, 64)
    };

    if let Err(error) = db::create_session(&state.db, athlete_db_id, &session_token).await {
        tracing::error!(
            %error,
            "cannot create session"
        );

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
        let hash = db::hash_token(cookie.value());

        let _ = sqlx::query("DELETE FROM sessions WHERE token_hash = $1")
            .bind(&hash)
            .execute(&state.db)
            .await;
    }

    let jar = jar.remove(Cookie::build("county_session").path("/"));

    (jar, Redirect::to("/")).into_response()
}
