-- Run once when upgrading an existing PostgreSQL installation.
-- If your old timestamps are timezone-naive, follow README.md before starting Passport.
BEGIN;
ALTER TABLE oauth_refresh_tokens ADD COLUMN family_id TEXT;
ALTER TABLE oauth_auth_codes ALTER COLUMN redirect_uri TYPE TEXT;
CREATE INDEX oauth_refresh_tokens_family_idx ON oauth_refresh_tokens (family_id);
CREATE INDEX oauth_refresh_tokens_access_idx ON oauth_refresh_tokens (access_token_id);
CREATE INDEX oauth_access_tokens_user_idx ON oauth_access_tokens (user_id);
-- Old credentials are no longer accepted. Mark them revoked for safe administration.
UPDATE oauth_auth_codes SET revoked = TRUE WHERE NOT revoked;
UPDATE oauth_access_tokens SET revoked = TRUE WHERE NOT revoked;
UPDATE oauth_refresh_tokens SET revoked = TRUE WHERE NOT revoked;
COMMIT;
