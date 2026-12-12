/**
 * Shared page-context types for the theme's auth/admin pages —
 * mirrors what the framework's auth module renders.
 */

import type { AuditEntry } from "../types";

export interface TableHeader {
  /** Column heading shown to the user. */
  title: string;
  /** Row field this column renders. */
  key: string;
  format?: "number" | "delete" | "image";
}

export interface UserRow {
  id: number;
  email: string;
  role: string;
  created_at: string;
  link: string;
  delete_url: string;
}

export interface Role {
  value: string;
  label: string;
}

export interface UsersPage {
  rows: UserRow[];
  search: string;
  filter_role: string;
  roles: Role[];
  page: number;
  total_pages: number;
  total_count: number;
  per_page: number;
  /** With tenancy: the member may invite (holds `users.write`). */
  can_invite?: boolean;
  /** With tenancy: the roles the member may hand out. */
  invite_roles?: Role[];
  /** With tenancy: invitations not yet accepted. */
  invites?: PendingInvite[];
  /** With tenancy: the outcome of an invitation, as a finished sentence. */
  invite_success?: string | null;
  invite_error?: string | null;
}

export interface PendingInvite {
  id: number;
  email: string;
  role: string;
  expires_at: string;
}

/** `portal` — with tenancy, the account's tenants and invitations. */
export interface PortalPage {
  tenants: { name: string; slug: string; url: string }[];
  invites: { id: number; tenant_name: string; role: string }[];
  can_create: boolean;
  error?: string | null;
}

/** `portal/new-tenant` — with tenancy, signing up a tenant. */
export interface NewTenantPage {
  name?: string;
  slug?: string;
  error?: string;
  /** `DOMAIN`: the new tenant's address is `<slug>.<domain>`. */
  domain: string;
}

export interface UserPage {
  id: number;
  email: string;
  role: string;
  roles: Role[];
}

export interface SettingsPage {
  current_email: string;
  first_name: string;
  last_name: string;
  success?: string;
  error?: string;
  email_success?: string;
  email_error?: string;
  /** With the audit log: the account's own sign-ins and security events,
   * newest first (missing without it). */
  sign_ins?: AuditEntry[];
}

/** `/admin/settings` (framework `settings` module). */
export interface AdminSettingsPage {
  maintenance_enabled: boolean;
  /** Holds `admin_settings.write`: may change settings. */
  can_write: boolean;
}

/** `admin/audit` — the Protokoll (`audit_log.read`). */
export interface AuditListPage {
  /** Newest first. */
  entries: AuditEntry[];
  total: number;
  page: number;
  total_pages: number;
  has_prev: boolean;
  has_next: boolean;
  prev_page: number;
  next_page: number;
  /** The active filters (`""` = unset). */
  filters: {
    kind: string;
    actor: string;
    table: string;
    row: string;
    from: string;
    to: string;
    q: string;
    request: string;
  };
  /** The active filters as `&key=value…`, to append to page links. */
  query: string;
  /** The areas (tables) the log has entries for. */
  tables: { name: string; value: string }[];
  /** Everyone the log has entries by. */
  actors: { name: string; value: string }[];
  /** May open the settings (admins). */
  can_settings: boolean;
}

/** `admin/audit/entry` — one entry of the Protokoll. */
export interface AuditEntryPage {
  entry: AuditEntry;
  /** The other entries the same request wrote. */
  same_request: AuditEntry[];
  /** What links the entry into the chain. */
  chain: {
    seq: number;
    hash: string;
    prev_hash: string;
    content_hash: string;
    /** The prune entry that emptied this one. */
    pruned_by: number | null;
  };
}

/** `admin/audit/verify` — the result of checking the whole chain. */
export interface AuditVerifyPage {
  report: {
    ok: boolean;
    entries: number;
    head_seq: number;
    head_hash: string;
    checkpoints: number;
    last_checkpoint_seq: number | null;
    last_checkpoint_at: string | null;
    emptied: number;
    /** `code`: gap, link, hash, content, emptied, prune, checkpoint, key, genesis. */
    problems: { seq: number; code: string; detail: string }[];
  };
  fingerprint: string;
  public_key: string;
}

/** One retention category on `admin/audit/settings` (days; null = forever). */
export interface AuditRetention {
  /** The value the admin set (pending or in force). */
  requested: number | null;
  in_force: number | null;
  /** A shortening's start (YYYY-MM-DD) while it waits. */
  pending_from: string | null;
}

/** `admin/audit/settings` (admins). */
export interface AuditSettingsPage {
  history_for_readers: boolean;
  digest: boolean;
  retention: { change: AuditRetention; access: AuditRetention };
  min_days: number;
  delay_days: number;
  fingerprint: string;
  public_key: string;
  /** Categories whose retention input was invalid. */
  errors: ("change" | "access")[];
  saved: boolean;
}

export interface ErrorPage {
  error: string;
}
