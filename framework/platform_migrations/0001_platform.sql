-- The platform database of an app with tenancy (see src/tenancy): the
-- accounts every tenant shares, the tenants themselves and what links the two.
-- Embedded in the framework (`sqlx::migrate!("./platform_migrations")`) and
-- applied to PLATFORM_DATABASE_URL at boot. Never to an app or tenant database.

-- Accounts (global identities). The same column contract the auth module
-- queries in an app's own `users` table, so its login, registration,
-- verification, password reset and settings flows run here unchanged.
-- `role` is a `DefaultRole`: `user` for a customer account, `admin` for the
-- platform operator (created from ADMIN_EMAIL/ADMIN_PASSWORD).
CREATE TABLE users (
    id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    email TEXT NOT NULL UNIQUE,
    password TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'user',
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

-- One row per tenant; its database is TENANTS_DIR/<id>.db. AUTOINCREMENT so
-- an id is never handed out twice: a tenant session is bound to its tenant's
-- id, and a reused id would let an old session (or a leftover file) belong to
-- someone else. `provisioning` rows are a signup in progress (or one that
-- failed half-way) and are never served.
CREATE TABLE tenants (
    id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    slug TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'provisioning',
    created_by INTEGER REFERENCES users(id) ON DELETE SET NULL,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);

-- Which account may enter which tenant, and as which row of that tenant's
-- own `users` table (its profile there: role, the target of the app's
-- foreign keys).
CREATE TABLE tenant_members (
    tenant_id INTEGER NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    account_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    tenant_user_id INTEGER NOT NULL,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (tenant_id, account_id),
    UNIQUE (tenant_id, tenant_user_id)
);
CREATE INDEX idx_tenant_members_account ON tenant_members (account_id);

-- Invitations a tenant's admin sent. Accepted in the portal by a verified
-- account with exactly this email; nothing is created for the address before.
CREATE TABLE tenant_invites (
    id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    tenant_id INTEGER NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    email TEXT NOT NULL,
    role TEXT NOT NULL,
    invited_by INTEGER,
    expires_at TIMESTAMP NOT NULL,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (tenant_id, email)
);
CREATE INDEX idx_tenant_invites_email ON tenant_invites (email);

-- Single-use tickets that carry a portal login into one tenant: only the
-- SHA-256 of the token and of the browser's state cookie are stored, and a
-- ticket lives for a minute.
CREATE TABLE tenant_handoffs (
    token_hash TEXT PRIMARY KEY NOT NULL,
    account_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    tenant_id INTEGER NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
    state_hash TEXT NOT NULL,
    expires_at TIMESTAMP NOT NULL
);
