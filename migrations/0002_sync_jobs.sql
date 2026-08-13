CREATE TABLE sync_jobs (
    id BIGSERIAL PRIMARY KEY,
    athlete_id BIGINT NOT NULL
        REFERENCES athletes(id)
        ON DELETE CASCADE,
    intervals_activity_id TEXT NOT NULL,
    session_token_hash BYTEA NOT NULL,
    status TEXT NOT NULL
        CHECK (status IN ('queued', 'running', 'succeeded', 'failed')),
    crossings_count BIGINT,
    error_message TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at TIMESTAMPTZ,
    finished_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (athlete_id, intervals_activity_id)
);

CREATE INDEX sync_jobs_session_idx
    ON sync_jobs(session_token_hash);
