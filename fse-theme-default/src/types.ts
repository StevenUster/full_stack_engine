/**
 * Render-context shapes for the generic `fse/*` pages — these mirror the
 * JSON the framework's generated handlers build (framework/src/models/
 * routes.rs). Child themes import them via `@parent/types` (or
 * `fse-theme-default/src/types`).
 */

export interface ModelColumn {
  name: string;
  widget:
    | "text"
    | "textarea"
    | "number"
    | "checkbox"
    | "datetime"
    | "date"
    | "select"
    | "relation"
    | "email"
    | "url"
    | "json";
  /** Enum values for `select`; `{ id, title }` rows the user may pick for
   * `relation` (null when they may not read the related model). */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  options: any[] | null;
  required: boolean;
  readonly: boolean;
  /** `#[ui(create_only)]` — a field when creating, read-only afterwards. */
  create_only: boolean;
  nullable: boolean;
  /** `#[ui(filter)]` kind, `null` when the column isn't a filter. */
  filter: "exact" | "contains" | "range" | null;
  /** Query params the filter reads: `[name]`, or `[name_from, name_to]`. */
  filter_params: string[];
  /** `#[ui(format = ...)]` kind, if any. */
  format: string | null;
  /** The row key to render: `{col}_display` when formatted, else `name`. */
  display: string;
  /** For a foreign key with `#[ui(show)]`: the row key holding `{ id, title }`. */
  relation: string | null;
}

/** A nested model or link table under a row (`{base_path}/{id}/{segment}`). */
export interface ModelChild {
  segment: string;
  table: string;
}

/** The parent row of a nested page. */
export interface ParentContext {
  meta: { table: string; base_path: string; title_field: string };
  row: ModelRow;
}

export interface ModelMetaContext {
  table: string;
  base_path: string;
  can_write: boolean;
  no_create: boolean;
  no_edit: boolean;
  no_delete: boolean;
  public_read: string | null;
  title_field: string;
  /** `#[model(owner = ...)]` column — filled by the server, never a form field. */
  owner: string | null;
  /** `#[model(parent = ...)]` column of a nested model. */
  parent_column: string | null;
  /** Row actions (`#[model(actions(...))]`). */
  actions: string[];
  /** Nested models under each row. */
  children: ModelChild[];
  /** `children` or `links` non-empty. */
  has_subpages: boolean;
  /** Many-to-many link tables under each row. */
  links: ModelChild[];
  list_columns: ModelColumn[];
  form_columns: ModelColumn[];
  search_columns: string[];
  filter_columns: ModelColumn[];
}

/** One row — column values are only known at runtime, hence `any`. */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
export type ModelRow = Record<string, any>;

export interface ModelListPage {
  meta: ModelMetaContext;
  rows: ModelRow[];
  total: number;
  page: number;
  per_page: number;
  total_pages: number;
  has_prev: boolean;
  has_next: boolean;
  prev_page: number;
  next_page: number;
  search: string | null;
  sort: string | null;
  desc: boolean;
  /** Current value per filter param (`""` = not filtered). */
  filters: Record<string, string>;
  /** Write permission, `can_create` hook and `no_create`, combined. */
  can_create: boolean;
  /** The parent row, for a nested model (else null). */
  parent: ParentContext | null;
}

export interface ModelFormPage {
  meta: ModelMetaContext;
  row: ModelRow;
  errors: { field: string; code: string }[];
  /** Codes of errors that belong to no field (a refused delete). */
  general_errors: string[];
  is_new: boolean;
  /** Write permission, `no_edit` and the model's `can_edit` hook, combined. */
  can_edit: boolean;
  /** Write permission, `no_delete` and the model's `can_delete` hook, combined. */
  can_delete: boolean;
  /** Row actions allowed on this row (`can_act`). */
  actions: string[];
  /** The parent row, for a nested model (else null). */
  parent: ParentContext | null;
  /** Rows of other models (and modules) pointing at this one. */
  related: RelatedPanel[];
  /** The record's latest audit entries — missing when the app has no
   * audit log or the user may not see it. */
  history?: AuditHistory;
}

/** One changed field of an audit entry. */
export interface AuditChange {
  field: string;
  /** `models.<table>.fields.<field>`, else the humanized name. */
  label: string;
  /** The values as shown (`audit.values.*` for yes/no/empty). */
  old: string;
  new: string;
  /** A secret-looking, hidden or json column: only that it changed. */
  redacted: boolean;
}

/** One recorded value of a created or deleted row. */
export interface AuditValue {
  field: string;
  label: string;
  value: string;
}

/**
 * One entry of the audit log (Protokoll), as the framework's pages show
 * it. An emptied entry (`emptied`: its content was removed after the
 * retention) holds only `seq`, `at`, `at_display`, `kind` and an empty
 * `action`, `actor`, `summary`, `changes` and `values` — check `emptied`
 * before reading anything else.
 */
export interface AuditEntry {
  seq: number;
  /** RFC 3339, UTC. */
  at: string;
  /** `at` in local time, formatted for the request's language. */
  at_display: string;
  kind: "change" | "access" | "system" | "chain";
  /** `create`, `update`, `sign_in`, … — label: `t.audit.actions[action]`. */
  action: string;
  actor_id: number | null;
  /** The actor's name, else email; "" when there is none. */
  actor: string;
  actor_email: string;
  /** `web`, `api`, `command:<name>`, `cron:<job>`, `system`. */
  via: string;
  request_id: string;
  ip: string;
  user_agent: string;
  table_name: string;
  /** `models.<table>.title`, else the humanized table name. */
  table_label: string;
  row_id: number | null;
  row_title: string;
  /** The record's page; "" when there is none (deleted, nested). */
  link: string;
  changes: AuditChange[];
  /** Every recorded value (create, delete). */
  values: AuditValue[];
  /** The changed fields' labels, comma-separated. */
  summary: string;
  /** Why a sign-in failed or was refused — label: `t.audit.reasons[reason]`. */
  reason: string;
  email: string;
  role: string;
  /** The entry's data, as JSON text. */
  detail: string;
  emptied: boolean;
}

/** `history` on a record page. */
export interface AuditHistory {
  /** Newest first. */
  entries: AuditEntry[];
  /** The user may open the whole Protokoll (`audit_log.read`). */
  all: boolean;
  /** The Protokoll, filtered on this record. */
  link: string;
}

/**
 * One model's rows that point at a record through a foreign key — the
 * first ten, with `more` when there are others.
 */
export interface RelatedPanel {
  table: string;
  base_path: string;
  /** Set when the model points here through several columns. */
  label_column: string | null;
  total: number;
  more: boolean;
  rows: { id: number; title: string }[];
}

/** `fse/links` — the rows of another model linked to one row. */
export interface ModelLinksPage {
  meta: ModelMetaContext;
  parent: ParentContext;
  link: { table: string; segment: string; other_table: string; base_path: string };
  linked: { id: number; title: string }[];
  can_write: boolean;
}

export interface ModelDetailPage {
  meta: ModelMetaContext;
  row: ModelRow;
}

/** One entry of the `nav` list the framework injects into every page. */
export interface NavItem {
  table: string;
  href: string;
  /** Already translated (`t.models.<table>.nav` / `.public_nav` / `.title`). */
  label: string;
  /** A `NavIcon` name. */
  icon: string;
  /** The public list's entry rather than the admin page. */
  public: boolean;
  /** The cargo package defining the model (the app's or a module's). */
  krate: string;
}

/**
 * `nav` grouped by origin: the app's own models first (`module` and
 * `label` null), then one group per enabled module, labelled
 * `t.modules.<package>.title`.
 */
export interface NavGroup {
  module: string | null;
  label: string | null;
  entries: NavItem[];
}

/** The signed-in user as injected by the framework (absent when signed out). */
export interface SessionUser {
  id: number;
  role: string;
  is_admin: boolean;
  can_read_users: boolean;
  /** Holds `admin_settings.read`: may open `/admin/settings`. */
  can_admin_settings: boolean;
  /** With the audit log: holds `audit_log.read`, may open `/admin/audit`. */
  can_audit?: boolean;
}

/** Context keys every page receives, whatever renders it. */
export interface ShellContext {
  nav: NavItem[];
  nav_groups: NavGroup[];
  user?: SessionUser;
  lang_prefix: string;
  /** Present (true) only while maintenance mode is on — on pages an
   * admin sees, and on the login page. */
  maintenance_mode?: boolean;
  /** With tenancy, on a tenant's pages: which tenant this is. */
  tenant?: { name: string; slug: string };
  /** With tenancy, on a tenant's pages: the portal (switch tenant, account). */
  portal_url?: string;
  /** With tenancy, on the portal's own pages. */
  portal?: boolean;
}
