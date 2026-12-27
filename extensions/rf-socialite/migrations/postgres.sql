CREATE TABLE IF NOT EXISTS rf_socialite_browser_flows (
    namespace TEXT NOT NULL,
    state_digest BYTEA NOT NULL CHECK (octet_length(state_digest) = 32),
    session_digest BYTEA NOT NULL CHECK (octet_length(session_digest) = 32),
    provider TEXT NOT NULL,
    link_owner BIGINT CHECK (link_owner > 0),
    encrypted_flow TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (namespace, state_digest)
);

CREATE INDEX IF NOT EXISTS rf_socialite_browser_flows_expiry
    ON rf_socialite_browser_flows (namespace, expires_at);

CREATE TABLE IF NOT EXISTS rf_socialite_accounts (
    id BIGSERIAL PRIMARY KEY,
    namespace TEXT NOT NULL,
    user_id BIGINT NOT NULL CHECK (user_id > 0),
    provider TEXT NOT NULL,
    provider_user_id TEXT NOT NULL,
    encrypted_tokens TEXT NOT NULL,
    expires_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (namespace, provider, provider_user_id)
);

CREATE INDEX IF NOT EXISTS rf_socialite_accounts_owner
    ON rf_socialite_accounts (namespace, user_id);
