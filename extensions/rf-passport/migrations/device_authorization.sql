CREATE TABLE IF NOT EXISTS oauth_device_authorizations (
    device_digest TEXT PRIMARY KEY,
    user_digest TEXT NOT NULL UNIQUE,
    client_id BIGINT NOT NULL REFERENCES oauth_clients(id) ON DELETE CASCADE,
    scopes JSONB NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    next_poll_at TIMESTAMPTZ NOT NULL,
    interval_seconds INTEGER NOT NULL DEFAULT 5,
    user_id BIGINT,
    denied BOOLEAN NOT NULL DEFAULT FALSE,
    consumed BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE INDEX IF NOT EXISTS oauth_device_authorizations_expiry ON oauth_device_authorizations(expires_at);
