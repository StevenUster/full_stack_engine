# The audit log

Who changed what, who came in and who was refused, what the system did, in
a log that shows any tampering. It's opt-in:

```rust
FrameworkApp::new()
    .models::<AppRole>()
    .audit_log(AuditLog::default())
```

Set `AUDIT_SIGNING_KEY` outside dev; `./app audit-keygen` prints one.

## What is recorded

**Changes**: every generated create, update, delete, row action and link,
for every model except those marked `#[model(no_audit)]`.

| Event | What the entry holds |
|---|---|
| create | the values |
| update | only the changed columns, old → new; nothing when nothing changed |
| delete | the whole record, so it can still be inspected |
| row action | the action and what it changed |
| link added / removed | the other side (table, id, title) |

- **Secrets**: secret-looking columns (`password`, `*_token`, `*_hash`,
  `api_key`, …), `#[ui(hidden)]` and json/blob columns are compared but never
  recorded. The entry says "changed" and nothing else.
- **Who and how**: each entry carries
  - the person, with their name and e-mail as they were at that moment;
  - how the change came in: web, api, `command:<name>` or `cron:<job>`;
  - the request id, the client address (honouring `TRUSTED_PROXIES`) and
    the browser.

  Entries written by one request share its request id.
- **Your own code**:
  - `audit::record(&db, Entry::change("…").on(table, id).by(user_id).data(json!({…})))`;
  - or `audit::record_in(&mut tx, …)` inside your own `begin_immediate`
    transaction. That way the change and its entry are one write.

**Access**: recorded by the framework's own flows.

| Where | What gets recorded |
|---|---|
| Portal or app | sign-ins; failed ones (unknown account, wrong password, no access, e-mail not confirmed); sign-outs; registration; password reset requested and done; e-mail change requested and done; account deleted; access level changed (old → new); user deleted |
| Each tenant | sign-ins through the handoff (role, address, browser); every refusal (bad ticket, not a member, no access, …); a non-member opening it from the portal; sign-outs; invitations sent, revoked, accepted and declined; members removed; the tenant created; **failed portal logins of its members** |

**System**: settings and retention changes, maintenance, exports, digests.

**Page views are not recorded.** Recording what each employee looks at
is employee monitoring. In Germany a company with a works council needs its
agreement first (§87 BetrVG), and the GDPR asks for data minimisation.
Exports are recorded.

## The chain: why it shows tampering

Each database keeps its own chain in `fse_audit_log`: every tenant's, the
app's, and the platform's for account events. An entry has two parts.

| Part | Columns | Does it go away? |
|---|---|---|
| skeleton | `seq` (1, 2, 3, … without gaps), `at`, `kind`, `content_hash`, `prev_hash`, `hash`, `pruned_by` | never |
| content | who, how, what, the changes | retention may empty it |

- `content_hash` is the SHA-256 of the content as canonical JSON.
- `hash` is the SHA-256 of `seq`, `at`, `kind`, `content_hash` and the
  previous entry's `hash`.

The defences are layered:

1. **No path in the app** changes or deletes an entry.
2. **Triggers** refuse `DELETE` and every `UPDATE`, except retention's:
   content set to NULL and `pruned_by` set, with the skeleton untouched. A
   bug or a stray query can't rewrite the log.
3. **The hashes.** A changed entry no longer matches its `content_hash`. A
   removed entry leaves a gap and breaks the next link. An inserted or
   rewritten history changes every hash after it.
4. **Signed checkpoints.** Every hour, by default, an Ed25519 signature
   covers the chain's head (chain, `seq`, `hash`, time). The key
   (`AUDIT_SIGNING_KEY`) is never stored in the database, so a rewritten
   chain no longer matches its signatures.
5. **The digest mail** (optional) fixes the chain outside the server.
   - **Per tenant**: the setting sends the latest checkpoint daily to the
     tenant's admins.
   - **Operator-wide**: `AUDIT_DIGEST_TO` gets every chain's latest
     checkpoint daily.

   If the log later doesn't match a mailed value, it was changed.

**What it can't prevent.** Someone with full server access *and* the key
can append forged entries after the last anchor, or stop logging. Removing
entries from the very end only makes the chain shorter, which the signed
checkpoints and digests show. Without the digest mail, keeping the key
secret is the last line of defence.

**What is recorded when:**

| Change | When its entry is written |
|---|---|
| generated create, update and delete | in the same transaction as the change: no change without its entry, and no entry without its change |
| row actions, links, hand-written code (unless it uses `record_in`) | right after its own commit |

## Retention

Retention is set per category on `/admin/audit/settings`, separately for
changes and for access.

- **Default: forever.**
- **Never below 90 days.**
- **A shortening applies only 30 days after it was made.** Lengthening
  applies at once. So a retention change can't be used to wipe recent
  traces.
- Every retention change is itself an entry.

The daily run first appends a `prune` record (category, retention in
force, cutoff, range), then empties the content of the expired entries.
The skeletons stay, so the chain still verifies.

Verification accepts an empty entry only when:

- a `prune` record covers it;
- that record's category matches the entry;
- the entry was older than the record's cutoff;
- the retention it used was in force at the time, recomputed from the
  chain's own history including the 30-day delay;
- that retention was at least 90 days.

System and chain entries are never pruned.

## Reading it

- **`/admin/audit`** needs the grantable permission `audit_log.read`.
  - It filters by kind, person, area, record, request, dates and a search.
  - Each entry has its own page: changes, context, the rest of its request,
    and its chain values.
  - **Prüfen** runs the verification.
  - **Export** downloads the whole chain as JSON Lines: a header with the
    chain and the public keys, then one entry per line. The export is
    itself recorded.
- **`/admin/audit/settings`** (admins only):
  - the record history for readers, on or off;
  - the digest mail;
  - retention;
  - the public key's fingerprint.
- **Verlauf**: a record's page shows its last 20 entries to everyone who
  may read the record, unless an admin turned that off. Holders of
  `audit_log.read` always see it.
- **Account history**: the portal's `/settings` shows an account's own
  sign-ins and security events.

## Operations

| Command | What it does |
|---|---|
| `./app audit-keygen` | prints a new `AUDIT_SIGNING_KEY` and its public key |
| `./app audit-verify [chain ...]` | checks the chains (`platform`, `app`, tenant slugs; all when none is named) and exits non-zero on a problem |
| `./app audit-verify --file audit-2026-12-12.jsonl` | checks an export offline: the hashes, the retention rules and the signatures against the app's known keys |
| `./app audit-checkpoint [chain ...]` | signs the heads now |

**Key rotation.** Set a new `AUDIT_SIGNING_KEY`, and add the old public key
to `AUDIT_PREVIOUS_PUBLIC_KEYS` (comma-separated), so older checkpoints
still verify.

**Keep the key out of the database and its backups.** A backup that holds
both the data and the key can be rewritten undetectably. The digest mail
is the protection that doesn't depend on the key.
