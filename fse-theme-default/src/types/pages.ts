/**
 * Shared page-context types for the theme's auth/admin pages —
 * mirrors what the framework's auth module renders.
 */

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
}

/** `/admin/settings` (framework `settings` module). */
export interface AdminSettingsPage {
  maintenance_enabled: boolean;
  /** Holds `admin_settings.write`: may change settings. */
  can_write: boolean;
}

export interface ErrorPage {
  error: string;
}
