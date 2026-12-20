# Data model, delete, export/import

Moved verbatim from [CLAUDE.md](../../CLAUDE.md). A reference such as *see "X"* names a section: the index in CLAUDE.md says which file has it, and wording such as "the top of this file" may mean CLAUDE.md. Keep this file current with the code.

## Data model

No `pomodoro_session` table — deliberately. Slot identity/boundaries are fully determined by computing from a timestamp against the fixed grid, so there's nothing session-shaped to persist.

```sql
reflection
  id INTEGER PK
  created_at TEXT             -- ENCRYPTED AT REST (see "Encryption at rest"'s "Encrypted timestamps and the `rev` cursor"); a plaintext edit time leaks sleep/activity patterns even to someone who can't read a reflection
  slot_start_at TEXT          -- start of the *work* slot the reflection is about (:00/:30), NOT the break slot's start (:25/:55); one row per covered slot, usually 1 per reflection, sometimes more when merged (see "Data export/import" -- merge-mode import collapses any pre-existing duplicate rows for one slot; still no UNIQUE constraint, so a fresh duplicate can still arise outside of import)
  text TEXT                   -- ENCRYPTED AT REST ('enc1:'-prefixed, see "Encryption at rest"); never filtered/searched on in SQL, only ever selected by id/slot_start_at/date
  updated_at TEXT             -- ENCRYPTED AT REST, same as created_at above. Bumped on every insert/edit (saveReflection, updateReflectionText, bulkUpsertReflections), but NO LONGER the sync cursor -- that's `rev` now (see "P2P LAN sync"'s "Delta cursor"); this is purely a record of when the row was last edited
  rev INTEGER                 -- device-local monotonic counter, maintained by AFTER INSERT/UPDATE triggers (db.rs's FULL_SCHEMA_SQL), never written by application code. The P2P sync delta cursor (see "P2P LAN sync"). Never exported and never sent over the wire -- the receiving device's own triggers assign its own, same device-local exclusion as app_id_hash. Every other synced table (daily_task_list, not_to_do_list, wellness_check, screen_time_session, bulk_edit_preset) carries an identical rev column and trigger pair

wellness_check                -- the "how are you doing" check-in popup after a break
  id INTEGER PK
  slot_start_at TEXT          -- same value/meaning as reflection.slot_start_at, NOT a reflection_id FK (that FK was removed -- see "Data export/import" for why); no UNIQUE constraint, same caveat as reflection's own slot_start_at
  relaxed_eyes TEXT           -- ENCRYPTED AT REST ('enc1:'-prefixed, storing the plain string "1"/"0"; see "Encryption at rest"); TEXT rather than INTEGER so it can hold ciphertext -- same for exercise/drank_water/washroom below
  exercise TEXT
  drank_water TEXT
  washroom TEXT
  created_at TEXT

daily_task_list              -- "Most Important Tasks Today", shared between main window and overlay
  date TEXT PK                -- local date, 'YYYY-MM-DD'
  content TEXT                -- ENCRYPTED AT REST (see "Encryption at rest"); same for not_to_do_list.content, which mirrors this table
  updated_at TEXT

screen_time_session           -- foreground-app focus tracking (see "Screen time tracking")
  id INTEGER PK
  app_id TEXT                 -- ENCRYPTED AT REST (see "Encryption at rest"); OS-specific format: exe basename on Windows (bundle id / WM_CLASS / package name on the platforms not built yet); the stable grouping/identity key -- never blank
  display_name TEXT           -- ENCRYPTED AT REST when non-empty (empty stays plain ''); best-effort friendly label (e.g. "Google Chrome"), Windows only so far; '' wherever unresolved -- every reader falls back to app_id then
  app_id_hash TEXT            -- deterministic HMAC-SHA256 "blind index" of the plaintext app_id (see "Encryption at rest"'s "Blind index" paragraph); '' for a pre-migration-24 row the backfill hasn't reached yet; used in place of app_id for GROUP BY/dedupe equality, never for display
  platform TEXT               -- which OS wrote the row; app_id's format depends on it
  device_name TEXT            -- from app_setting.device_name; disambiguates the same app on two machines after a cross-device import
  started_at TEXT
  ended_at TEXT

bulk_edit_preset               -- saved "Prefill" presets for the Entries page's bulk-edit panel (see "Bulk-editing reflections by time range")
  id TEXT PK                   -- client-generated crypto.randomUUID(), NOT a local autoincrement id -- stays stable across devices for export/import and P2P sync to upsert by it
  name TEXT                    -- plaintext -- getBulkEditPresets sorts by it in SQL, which ciphertext can't support
  start_time TEXT               -- ENCRYPTED AT REST (see "Encryption at rest")
  end_time TEXT                 -- ENCRYPTED AT REST
  text TEXT                     -- ENCRYPTED AT REST
  created_at TEXT
  updated_at TEXT               -- P2P sync delta cursor for this table, same role as reflection.updated_at

breakit_daily_use              -- today's successful-breakit-early-exit count (see "breakit: random challenge, not a fixed phrase"); local device usage state, never included in export/import or P2P sync
  date TEXT PK                 -- local date, 'YYYY-MM-DD' -- always exactly one row: breakit_attempt deletes every other date's row on each increment, since nothing ever reads a date other than today's
  count INTEGER

habit                          -- Habits tab (see "Habit tracker"); created by db.rs's ADDITIVE_SCHEMA_SQL, not FULL_SCHEMA_SQL
  id TEXT PK                   -- client-generated crypto.randomUUID(), cross-device stable like bulk_edit_preset.id
  name, emoji, color, target_days TEXT  -- ENCRYPTED AT REST; target_days '' = none; all blanked to plain '' on a tombstone
  sort_order INTEGER
  archived INTEGER             -- hide/show
  deleted INTEGER              -- tombstone (see "Habit tracker"); deletes sync instead of being resurrected
  created_at, updated_at TEXT  -- ENCRYPTED AT REST; updated_at is the LWW merge key, compared in Rust after decrypt
  rev INTEGER                  -- + trg_habit_rev_insert/update, same as every other synced table

habit_log
  id TEXT PK                   -- UUID
  habit_id TEXT                -- plaintext, indexed (idx_habit_log_habit)
  log_date TEXT                -- ENCRYPTED AT REST; local 'YYYY-MM-DD', not a UTC instant
  log_time TEXT                -- ENCRYPTED AT REST; 'HH:MM' or ''
  note TEXT                    -- ENCRYPTED AT REST; optional description
  deleted INTEGER
  created_at, updated_at TEXT  -- ENCRYPTED AT REST
  rev INTEGER

app_setting
  key TEXT PK
  value TEXT                  -- data_encryption_migrated, screen_time_encryption_migrated, reflection_timestamp_encryption_migrated, paired_device_encryption_migrated (four dead flags from the deleted one-time encryption backfills -- nothing reads them for their original purpose anymore, but db::verify_final_shape requires all four to read 'true' before the app will start, and SEED_SETTINGS creates them that way on a fresh install; see "Encryption at rest"'s "One-time backfills, and why they're gone"), breakit_length, breakit_include_special, breakit_max_per_day (see "breakit: random challenge, not a fixed phrase"), last_toggle_time (macOS media-key *fallback* guard, see below; row absent until first toggle, and on a normal install it now never appears at all, since the default MediaRemote path never writes it), macos_hide_menu_bar_dock_enabled (see "The overlay and its unlock formula"; defaults to 'false', unlike most other app_setting toggles), macos_media_key_fallback_enabled (see "Media pause-on-break"; defaults to 'false' -- forces the legacy Accessibility media-key path; the *automatic* fallback when MediaRemote won't resolve is separate and does not read this key), screen_time_tracking_enabled, device_name, screen_time_app_threshold_minutes (all three see "Screen time tracking"), p2p_device_id (see "P2P LAN sync"; generated lazily on first use, not seeded by a migration), encryption_key_location (desktop, `vault`/`file`; see "Encryption at rest"'s key-location bullet -- device-local, excluded from export/import), hide_overlay_on_call_enabled (Android; see "Android"'s call auto-hide -- defaults to 'true'), night_pause_enabled, night_pause_start_minutes, night_pause_end_minutes (Android; see "Android"'s Night pause -- defaults to 'true'/'1320'/'480', i.e. on, 10pm-8am; the pause itself is expressed through the ordinary snooze state, so these three keys are the whole feature-specific surface), auto_pause_on_wake_enabled, auto_pause_on_wake_off_minutes, auto_pause_on_wake_remaining_minutes, auto_pause_on_wake_pause_minutes, auto_pause_on_wake_include_screen_off (desktop; see "Auto-pause on wake (desktop)" -- defaults 'true'/'15'/'10'/'20'/'true', the last one Windows-only in effect and absent-reads-as-true on older installs; same "expressed through the ordinary snooze state" shape as night pause, just triggered by a suspend-gap wake instead of a wall-clock window), bulk_edit_presets_seeded (see "Bulk-editing reflections by time range"'s "Prefill presets" -- a one-shot flag so the two example presets are only ever seeded once), app_lock_pin_hash, app_lock_attempts_left, app_lock_window_start_ms (see "App lock (PIN)" -- unseeded, device-local, excluded from export/import), overlay_due_habits_enabled (see "Habit tracker"'s due-habits bullet -- unseeded, absent reads as on, frontend-only), theme_preference (`auto`/`light`/`dark`, see "Theme" -- absent row reads as `auto`, frontend-only, nothing in Rust reads it), llm_summary_api_url, llm_summary_model, llm_summary_api_key, llm_summary_timeout_secs, llm_summary_system_prompt (see "Daily reflection summary (local LLM)" -- all unseeded, absent reads as blank/60s; blank URL = feature off, blank prompt = built-in default; the API key is excluded from Data export), calendar_sources, calendar_lookahead_days, calendar_max_items, calendar_holiday_public_only (see "Calendar events" -- all unseeded; absent reads as no sources/14/8/true; `calendar_sources` is an encrypted credential and device-local, excluded from export and import) (work/break durations are fixed constants, not stored/configurable yet)

paired_device                 -- P2P LAN sync (see below)
  device_id TEXT PK           -- the peer's own stable p2p_device_id, exchanged during pairing -- NOT a local autoincrement id
  name TEXT                   -- ENCRYPTED AT REST (see "Encryption at rest"); peer's device_name at pairing time
  platform TEXT                -- ENCRYPTED AT REST; peer's platform (windows/macos/linux/android)
  shared_key TEXT              -- hex-encoded key the pairing handshake derived; keys every sync session's Noise encryption with this peer
  paired_at TEXT
  last_sync_at TEXT            -- NO LONGER the delta cursor (see sync_cursor below); still recorded, and still drives the paired-device list's "last synced" display and maybe_auto_sync's MIN_AUTO_SYNC_GAP throttle

sync_cursor                   -- per-peer, per-table delta cursors for P2P sync (see "P2P LAN sync"'s "Delta cursor"); local to this device, never part of any payload or export
  device_id TEXT              -- the peer's device_id; no FK to paired_device (forget_paired_device deletes these rows explicitly instead)
  table_name TEXT             -- one of the eight synced tables (p2p_sync.rs's SYNCED_TABLES)
  last_rev INTEGER            -- highest `rev` of that table already sent to that peer; a missing row reads as 0, i.e. "send everything"
```

**There is no migration list anymore.** The app owns its schema directly: `src-tauri/src/db.rs` holds one `FULL_SCHEMA_SQL` script (plus `SEED_SETTINGS`) and `ensure_schema`, called synchronously from `lib.rs`'s `.setup()` before any webview boots. Two paths: no `reflection` table -> fresh install, run the script in one transaction; table present -> existing database, run `ensure_additive_tables` (below), then `verify_final_shape`, and continue. Nothing is ever rewritten in place, so an existing install's rows are untouched.

This replaced 28 incremental `tauri-plugin-sql` migrations, squashed into that one script. What makes the squash safe -- and what this file previously said made it impossible -- is that **tauri-plugin-sql only constructs a `sqlx::migrate::Migrator` when a migration list was registered for that database URL** (`commands::load`, tauri-plugin-sql 2.4.0). `lib.rs` now calls `tauri_plugin_sql::Builder::default().build()` with no `.add_migrations(...)`, so the `_sqlx_migrations` rows every existing install still carries are never read or validated, and the `VersionMissing` hard-break can't happen. **Re-adding `.add_migrations(...)` would reinstate that validation and brick every existing install** -- the comment at that call site says so.

`_sqlx_migrations` is deliberately **left in place** on existing databases rather than dropped: nothing reads it, and keeping it means downgrading to a pre-squash build still works.

**Changing the schema now** means editing `FULL_SCHEMA_SQL` *and* the `EXPECTED_*` lists `verify_final_shape` checks *and* giving existing databases some other way to get there -- with no migration runner left, that means a new one-shot pass. Editing `FULL_SCHEMA_SQL` alone changes new installs only, and would make every existing install fail verification and refuse to start.

**Adding a new table is the one case that already has its pass**: `ADDITIVE_SCHEMA_SQL` (`db.rs`, every statement `CREATE ... IF NOT EXISTS`) runs inside `create_schema`'s transaction on a fresh install and as `ensure_additive_tables` on every existing-database launch, *before* `verify_final_shape` (the new tables are in `EXPECTED_*`, so verifying first would refuse the very install the pass is meant to upgrade). Append the table, its indexes and its rev triggers there and to the `EXPECTED_*` lists; idempotent, and a downgrade still works since older builds ignore extra tables. `habit`/`habit_log` were the first tables added this way. It can't change an *existing* table (`IF NOT EXISTS` skips a table in any shape), so a new column still needs its own pass. The legacy-chain tests (`full_schema_matches_the_legacy_migration_chain`, `verify_accepts_a_fully_migrated_legacy_database`) run the additive pass on the legacy pool first, so they test the real upgrade path; `verify_needs_the_additive_pass_on_a_legacy_database` pins down that the pass is what gets an old install through.

**A database that isn't at the final shape is refused, not repaired**: `verify_final_shape` returns `SchemaError::Incompatible` naming the first failing check, and `lib.rs`'s `show_fatal_database_error` shows a native dialog telling the user to install v0.13.10 first (the last release that still carried the incremental migrations), open it once, then update again. It checks structure, never SQL text -- an upgraded database keeps its original `CREATE TABLE` wording, so only `PRAGMA table_info` and `sqlite_master` names are comparable between the two. It also requires all four `*_encryption_migrated` flags to read `true`, since the one-time backfills those gated no longer exist (see "Encryption at rest").

`src-tauri/src/db_legacy_fixture.rs` is a `#[cfg(test)]`-only frozen copy of all 28 original migrations. `db::tests::full_schema_matches_the_legacy_migration_chain` applies them to an in-memory database and diffs tables/columns/types/indexes/triggers/AUTOINCREMENT against `FULL_SCHEMA_SQL` -- that test is the actual proof existing users' databases still match what this build expects. Don't edit the fixture's SQL; it's a record of what real databases were built from, not live code. It can be deleted once no supported upgrade path starts from a pre-squash database.

**On-disk location** (Tauri's `app_config_dir()`, identifier `com.reflectodoro.app` from `tauri.conf.json`) — useful for inspecting `pomodoro.db` directly with the `sqlite3` CLI when diagnosing a silent write/migration issue (see "Known gotchas" below):
- Windows: `%APPDATA%\com.reflectodoro.app\pomodoro.db`
- macOS: `~/Library/Application Support/com.reflectodoro.app/pomodoro.db`
- Linux: `~/.config/com.reflectodoro.app/pomodoro.db`
- Android: app-private storage, not directly browsable without root/debug tooling (`run-as com.reflectodoro.app` via `adb shell`)

### Delete old entries / delete all data

Settings → **Advanced settings** → "Delete data" card (all platforms; on Android it's the only advanced card). `db.ts`'s `deleteEntriesOlderThan(days)` removes rows from `reflection`, `wellness_check`, `daily_task_list`, `not_to_do_list` and `screen_time_session` whose *local* date is strictly before today minus N days (same `date(..., 'localtime')` predicates as `deleteDayEntries`; `countEntriesOlderThan` feeds the confirm's row count); `deleteAllData()` empties those five plus `bulk_edit_preset`, `habit` and `habit_log` (a hard delete, not tombstones -- local-only like the rest). "Older than" deliberately never touches `habit_log`: its date is ciphertext, so there's no SQL predicate to run, and pruning old logs would skew a habit's average-gap stats; the card's text says so. Both are behind plugin-dialog's native `ask()` (not `window.confirm()`, which isn't reliable across every platform's webview; `ask` is covered by `dialog:default`, being an alias of `allow-message` in plugin-dialog 2.7). Never touched: `app_setting`, `paired_device`/`sync_cursor`, the encryption key, `breakit_daily_use`. Local-only like every delete here, since sync is additive — a paired device still holding the rows sends them back. No Rust involved (sequential idempotent deletes through tauri-plugin-sql).

### Data export/import

Settings → Data lets the user export the whole DB to JSON and re-import it (`exportAllData`/`parseAndValidateExport`/`importData` in `src/lib/db.ts`). Validation (JSON shape, per-table field types, no-duplicate-PK within the file) stays entirely client-side in `parseAndValidateExport` before anything is written. Execution itself is a single Tauri command, `import_data` (`src-tauri/src/import.rs`), run inside one real `sqlx` transaction on a second, direct connection to `pomodoro.db` (`db::open_direct_pool` — the same "open a second connection because tauri-plugin-sql's own pool isn't part of its public API" pattern `native_overlay.rs` already uses for Android, just not platform-gated here) — `tx.commit()` only at the very end, so a mid-import failure rolls back everything rather than leaving the DB partially written. This replaced an earlier, non-atomic version that sent statements through tauri-plugin-sql's own `execute()`, which doesn't guarantee consecutive calls land on the same underlying SQLite connection.

**"Merge" mode does a real git-style line merge per reflection slot, not a blind append.** For every `slot_start_at` in the imported file, `import.rs` combines the existing DB row(s) for that slot with the imported row(s) for that slot into one surviving row: split both sides' `text` into trimmed, non-blank lines; if the imported side has any line that isn't literally "skip" (case-insensitive), any existing "Skip" placeholder line is dropped (real content having arrived means the placeholder no longer applies); then every incoming line gets appended unless it's already present case-insensitively. Any *other* pre-existing duplicate rows for that slot (there's no `UNIQUE` constraint stopping them) get collapsed into the same survivor too. "Replace" mode wipes the affected tables first, so there's nothing to merge against — every imported reflection row just inserts fresh (still going through the same collapsing logic, which is a no-op with an empty existing-side).

**An imported row that's skip/empty-only is dropped before any of the above** (`is_ignorable_entry` in `import.rs`): if a row's `text`, once split and trimmed, reduces to nothing or to nothing but "skip" lines, it's excluded entirely from slot-grouping — it can't touch an existing row (no "Skip" line gets appended to real content) and can't seed a brand-new row on its own. Applies in both import modes, since there's no reason to persist a placeholder-only row on a fresh insert either.

**`wellness_check` dedupes/collapses on `slot_start_at` too** (`import_wellness_checks` in `import.rs`), keeping exactly one row per slot: whichever of the existing DB row(s) and the imported row(s) for that slot has the earliest `created_at` survives; everything else for that slot — other pre-existing duplicates, every other imported row — is deleted/skipped. A tie favors the existing row over a pointless delete+reinsert. Like the reflection collapse, this only visits slots that actually appear in the imported file; a slot with pre-existing duplicates but nothing incoming for it isn't touched. This is also *why* `wellness_check.reflection_id` was replaced with `slot_start_at` rather than just adding `slot_start_at` alongside it: keying off the same natural identity every other table here uses means this dedupe needs no id-map/FK-remap step at all, unlike the old `reflection_id`-based version.

**`screen_time_session` also dedupes on import** (`import_screen_time_sessions` in `import.rs`): a row whose `(app_id, platform, device_name, started_at, ended_at)` already exists is skipped rather than inserted again — `display_name` is deliberately excluded from that key, since it's a display-only label, not part of a session's identity (see "Screen time tracking" above). Implemented as a plain `INSERT ... WHERE NOT EXISTS` rather than a `UNIQUE` constraint + `INSERT OR IGNORE`, so it doesn't require a backfill migration to dedupe rows a pre-fix double-import may already have written, and doesn't constrain `screen_time.rs`'s normal capture-write path at all — only import goes through this check. `idx_screen_time_session_dedupe` (`db.rs`, non-unique) is what keeps the `NOT EXISTS` lookup fast on this table, which is documented above as likely to become the largest by row count. Applies in both modes (harmless in "replace" mode, since the table was just wiped).

**`daily_task_list`/`not_to_do_list` get the same git-style line merge as reflections, minus the "skip" rule** (`merge_import_day_rows` in `import.rs`, sharing `append_unique_lines_ci` with `merge_reflection_lines`): in merge mode, a day that already has content gets it combined with the imported day's content line-by-line — existing lines kept in place, any imported line not already present (case-insensitively) appended after them — rather than the import blindly overwriting the day's text. Both tables are keyed by a real `PRIMARY KEY` (`date`), so unlike `reflection`/`wellness_check` there's never a duplicate-row-collapsing step needed here, just a per-day upsert (`INSERT ... ON CONFLICT(date) DO UPDATE`). `app_setting` is the one table left where merge mode is genuinely "imported wins on conflict" — a plain value, not a line-based list, so there's nothing to merge.

**`bulk_edit_preset` merges last-write-wins by `updated_at`, not a line merge or a natural-key dedupe** (`import_bulk_edit_presets` in `import.rs`): keyed directly by its client-generated `id` (see "Bulk-editing reflections by time range"'s "Prefill presets"), an `INSERT ... ON CONFLICT(id) DO UPDATE ... WHERE excluded.updated_at > bulk_edit_preset.updated_at` either inserts a new preset, overwrites an older one, or is a no-op when the existing row is already at least as new. `ImportResult.bulkEditPresetStaleCount` reports how many imported rows lost that comparison, mirroring the other tables' duplicate/overwrite counts. "Replace" mode wipes the table first, same as every other content table.

**`habit`/`habit_log` merge with the tombstone-aware rule** in "Habit tracker" (`import_habit_data` in `import.rs`). Both arrays are optional in a file (`#[serde(default)]`, and `parseAndValidateExport` tolerates their absence), so exports from before the Habits tab still import. Exports include tombstones, so re-importing a file elsewhere carries its deletes with it. `ImportResult` reports `habitCount`/`habitLogCount`.
