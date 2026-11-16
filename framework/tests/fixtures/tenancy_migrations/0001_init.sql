-- A tenant database for tests/tenancy_http.rs: the auth contract's users
-- table (the members' profiles) and one table of the app's own.
CREATE TABLE users (
    id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    email TEXT NOT NULL UNIQUE,
    password TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'nobody',
    first_name TEXT,
    last_name TEXT,
    is_verified BOOLEAN NOT NULL DEFAULT 1,
    verification_token TEXT,
    verification_token_expires_at TIMESTAMP,
    reset_token TEXT,
    reset_token_expires_at TIMESTAMP,
    pending_email TEXT,
    email_change_token TEXT,
    email_change_token_expires_at TIMESTAMP,
    sessions_valid_after INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE tenant_notes (
    id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    user_id INTEGER NOT NULL REFERENCES users(id),
    title TEXT NOT NULL
);
