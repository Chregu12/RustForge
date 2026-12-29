-- The entrypoint executes this once as postgres on an empty volume.
-- Read the mounted secret without placing a password in command arguments.
DO $bootstrap$
DECLARE
    app_password text := btrim(pg_read_file('/run/secrets/db_user'), E'\r\n');
BEGIN
    IF app_password !~ '^[0-9a-f]{64}$' THEN
        RAISE EXCEPTION 'Invalid staging database credential';
    END IF;
    EXECUTE format('CREATE ROLE rf_app LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION PASSWORD %L', app_password);
END
$bootstrap$;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE, CREATE ON SCHEMA public TO rf_app;
