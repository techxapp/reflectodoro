//! Backs Settings' "Data" import (`invoke("import_data", ...)` from
//! `importData()` in `src/lib/db.ts`). Runs the whole operation -- replace-mode
//! wipes, the reflection line-merge algorithm below, the wellness_check and
//! screen_time_session dedupe/collapse logic, and the remaining table
//! upserts/inserts -- inside one real `sqlx` transaction on a dedicated
//! connection (`db::open_direct_pool`), fixing the non-atomicity `db.ts`'s
//! old `importData` doc comment used to flag: tauri-plugin-sql's pooled
//! `execute()` calls aren't guaranteed to land on the same SQLite connection,
//! so manual `BEGIN`/`COMMIT` sent through it isn't reliable.
//! `parseAndValidateExport` (db.ts) still runs first and fully validates the
//! payload client-side -- this module trusts its input.
use std::collections::HashMap;

use chrono::Local;
use serde::{Deserialize, Serialize};
use sqlx::{Row, Sqlite, Transaction};
use tauri::{AppHandle, Emitter};

use crate::crypto::FieldCipher;
use crate::db;

// Serialize (as well as Deserialize) on the synced row types below: p2p_sync.rs
// reuses these exact shapes to build its own delta payload (never including
// ImportSettingRow/app_setting -- P2P sync deliberately never touches
// settings, see docs/dev/p2p-sync.md's P2P LAN sync section), so both the file-based
// import and the LAN sync path share one wire format for these tables.

#[derive(Deserialize, Serialize, Clone)]
pub struct ImportReflectionRow {
    pub created_at: String,
    pub slot_start_at: String,
    pub text: String,
    /// Optional so older export files (written before this column existed)
    /// still deserialize -- `import_reflections` falls back to `created_at`
    /// per row when absent, same as the backfill that introduced the column, for pre-existing
    /// rows. P2P sync (p2p_sync.rs) always sends a real value.
    #[serde(default)]
    pub updated_at: Option<String>,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct ImportWellnessCheckRow {
    pub slot_start_at: String,
    pub relaxed_eyes: i64,
    pub exercise: i64,
    pub drank_water: i64,
    pub washroom: i64,
    pub created_at: String,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct ImportTaskListRow {
    pub date: String,
    pub content: String,
    pub updated_at: String,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct ImportNotToDoRow {
    pub date: String,
    pub content: String,
    pub updated_at: String,
}

#[derive(Deserialize)]
pub struct ImportSettingRow {
    pub key: String,
    pub value: String,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct ImportScreenTimeSessionRow {
    pub app_id: String,
    pub display_name: String,
    pub platform: String,
    pub device_name: String,
    pub started_at: String,
    pub ended_at: String,
}

/// Backs the Entries page's "Bulk edit reflections" -> Prefill presets
/// feature (see docs/dev/entries.md's "Bulk-editing reflections by time range"). `id`
/// is a client-generated crypto.randomUUID() (db.ts), stable across devices,
/// so both this and P2P sync (p2p_sync.rs) can merge by it directly instead
/// of needing a natural-key dedupe the way `reflection`/`wellness_check` do.
#[derive(Deserialize, Serialize, Clone)]
pub struct ImportBulkEditPresetRow {
    pub id: String,
    pub name: String,
    pub start_time: String,
    pub end_time: String,
    pub text: String,
    pub created_at: String,
    pub updated_at: String,
}

/// A Habits-tab habit definition (docs/dev/habits.md's "Habit tracker"). Plaintext
/// on the wire and in export files; `import_habit_data` encrypts on the way
/// in. A `deleted` row is a tombstone: its content fields arrive blank, and
/// it always wins a merge so a delete can't be undone by a peer that still
/// holds the old row.
#[derive(Deserialize, Serialize, Clone)]
pub struct ImportHabitRow {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub emoji: String,
    #[serde(default)]
    pub color: String,
    /// '' = no target, else a positive integer as text.
    #[serde(default)]
    pub target_days: String,
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub deleted: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// One logged occurrence of a habit. `log_date` is the local wall-clock
/// date ('YYYY-MM-DD') and `log_time` 'HH:MM' or '' -- deliberately not a UTC
/// instant, so a log doesn't move to another day on a device in another
/// timezone.
#[derive(Deserialize, Serialize, Clone)]
pub struct ImportHabitLogRow {
    pub id: String,
    pub habit_id: String,
    pub log_date: String,
    #[serde(default)]
    pub log_time: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub deleted: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Deserialize)]
pub struct ImportData {
    pub reflection: Vec<ImportReflectionRow>,
    pub daily_task_list: Vec<ImportTaskListRow>,
    pub not_to_do_list: Vec<ImportNotToDoRow>,
    pub app_setting: Vec<ImportSettingRow>,
    pub wellness_check: Vec<ImportWellnessCheckRow>,
    pub screen_time_session: Vec<ImportScreenTimeSessionRow>,
    pub bulk_edit_preset: Vec<ImportBulkEditPresetRow>,
    /// Default-empty: export files written before the Habits tab existed
    /// have no such array.
    #[serde(default)]
    pub habit: Vec<ImportHabitRow>,
    #[serde(default)]
    pub habit_log: Vec<ImportHabitLogRow>,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    Replace,
    Merge,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub reflection_count: usize,
    pub task_list_count: usize,
    pub not_to_do_list_count: usize,
    pub setting_count: usize,
    pub wellness_check_count: usize,
    pub screen_time_session_count: usize,
    /// Number of distinct `slot_start_at` groups where more than one
    /// physical reflection row (some mix of pre-existing duplicates and/or
    /// multiple imported rows for that slot) collapsed into one surviving
    /// row. Zero on a clean import with no slot conflicts.
    pub merged_slot_count: usize,
    /// Number of imported `screen_time_session` rows skipped because a row
    /// with the same `(app_id, platform, device_name, started_at, ended_at)`
    /// already existed. Always zero in "replace" mode (the table was just
    /// wiped, so nothing to collide with).
    pub screen_time_duplicate_count: usize,
    /// Number of imported `wellness_check` rows skipped because they lost
    /// the "keep the earliest created_at per slot_start_at" collapse to
    /// either an existing row or another imported row -- see
    /// `import_wellness_checks`. Always zero in "replace" mode.
    pub wellness_check_duplicate_count: usize,
    pub bulk_edit_preset_count: usize,
    /// Number of imported `bulk_edit_preset` rows skipped because an
    /// existing row with the same `id` already had a newer `updated_at`
    /// (last-write-wins) -- see `import_bulk_edit_presets`. Always zero in
    /// "replace" mode.
    pub bulk_edit_preset_stale_count: usize,
    pub habit_count: usize,
    pub habit_log_count: usize,
}

// --- Pure line-merge algorithm (no DB access -- see #[cfg(test)] below) ---

/// Splits `text` on newlines, trims each line, and discards blank lines --
/// blank lines carry no content and would make "already present" comparisons
/// and the rejoined text ambiguous.
fn line_split_trim(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Case-insensitive first-occurrence dedupe, preserving original casing and
/// order of the kept lines.
fn dedupe_first_seen_ci(lines: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    lines
        .into_iter()
        .filter(|l| seen.insert(l.to_lowercase()))
        .collect()
}

/// A whole line whose trimmed value is "skip", case-insensitively -- the
/// literal placeholder text the overlay's textarea hints at
/// ("type 'Skip' to skip it"), not a token recognized anywhere else in the
/// app. `lines` passed into this module are already trimmed by
/// `line_split_trim`, so this only needs to lowercase-compare.
fn is_skip_line(line: &str) -> bool {
    line.to_lowercase() == "skip"
}

/// True for an imported row that carries no real content at all -- either
/// genuinely empty/blank, or made up entirely of "skip" placeholder lines.
/// Such a row is dropped before slot-grouping (see `import_reflections`),
/// as if it were never in the imported file: no existing row gets touched
/// or gets a "Skip" line appended, and a brand-new slot whose only imported
/// row is skip/empty never gets created at all. `.all()` is vacuously true
/// for an empty line list, which is exactly what a blank/whitespace-only
/// `text` reduces to after `line_split_trim` discards blank lines.
fn is_ignorable_entry(text: &str) -> bool {
    line_split_trim(text).iter().all(|l| is_skip_line(l))
}

/// Rule 1 of the line-merge, shared by every table that gets a git-style
/// merge (`reflection`, and -- without the skip-specific rule 2 below --
/// `daily_task_list`/`not_to_do_list`): any incoming line not already
/// present (case-insensitively) in `baseline` gets appended at the end;
/// lines already present are skipped rather than duplicated.
///
/// `baseline` is expected to already be deduped (see `dedupe_first_seen_ci`);
/// `incoming` does not need to be pre-deduped -- repeated incoming lines
/// naturally collapse here since the first occurrence is already in the
/// accumulator by the time a repeat is checked.
fn append_unique_lines_ci(baseline: &[String], incoming: &[String]) -> Vec<String> {
    let mut seen: std::collections::HashSet<String> = baseline.iter().map(|l| l.to_lowercase()).collect();
    let mut result = baseline.to_vec();
    for line in incoming {
        if seen.insert(line.to_lowercase()) {
            result.push(line.clone());
        }
    }
    result
}

/// The user's two reflection-specific merge rules: (1) `append_unique_lines_ci`
/// above; (2) if the incoming set carries any real (non-"skip") content,
/// existing "skip" placeholder lines are dropped first -- real content
/// having since arrived means the placeholder no longer describes the slot.
/// Rule 2 does NOT fire when the incoming set is itself skip-only, so an
/// existing "Skip" line is left untouched in that case, and the incoming
/// "skip" line is then just evaluated by ordinary rule 1 (appended only if
/// not already present).
///
/// `existing` is expected to already be a deduped baseline (see
/// `dedupe_first_seen_ci`); `incoming` does not need to be pre-deduped, same
/// as `append_unique_lines_ci`.
fn merge_reflection_lines(existing: &[String], incoming: &[String]) -> Vec<String> {
    let has_non_skip_incoming = incoming.iter().any(|l| !is_skip_line(l));

    let baseline: Vec<String> = if has_non_skip_incoming {
        existing.iter().filter(|l| !is_skip_line(l)).cloned().collect()
    } else {
        existing.to_vec()
    };

    append_unique_lines_ci(&baseline, incoming)
}

// --- DB-backed reflection merge/insert ------------------------------------

/// Groups `rows` by `slot_start_at` (skipping any row that's skip/empty-only
/// per `is_ignorable_entry` -- it never reaches the merge algorithm at all,
/// so it can't touch an existing row or seed a new one), `sqlx`-scoped merge
/// algorithm above determines final text per slot, merge mode collapses any
/// pre-existing duplicate rows for that slot plus every (non-ignored)
/// imported row targeting it into one surviving row (deleting the others),
/// replace mode always inserts fresh since the table was just wiped. Returns
/// how many slot-groups actually collapsed more than one physical row.
/// `wellness_check` no longer references `reflection.id` at all (it keys off
/// `slot_start_at` directly -- see `import_wellness_checks`), so unlike the
/// old version of this function there's no id map to build or FK to repoint
/// before deleting a collapsed duplicate.
///
/// **Encryption boundary** (see crypto.rs): `reflection.text` is ciphertext
/// at rest, but the line merge below is inherently content-aware -- it can't
/// compare or combine lines it can't read -- so existing rows are decrypted
/// on the way in and the merged result is re-encrypted on the way out.
/// `rows` (the incoming side) is always plaintext whichever caller this is:
/// a file import's JSON is plaintext by design (the export deliberately
/// stays readable), and a P2P payload was decrypted by the *sending* device
/// before it went on the wire (see p2p_sync::build_delta_payload), where
/// Noise already encrypts the whole transfer.
pub(crate) async fn import_reflections(
    tx: &mut Transaction<'_, Sqlite>,
    cipher: &FieldCipher,
    rows: &[ImportReflectionRow],
    mode: ImportMode,
) -> Result<usize, String> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<&ImportReflectionRow>> = HashMap::new();
    for row in rows {
        if is_ignorable_entry(&row.text) {
            continue;
        }
        groups
            .entry(row.slot_start_at.clone())
            .or_insert_with(|| {
                order.push(row.slot_start_at.clone());
                Vec::new()
            })
            .push(row);
    }

    // created_at/updated_at are ciphertext at rest (crypto.rs), so what gets
    // written has to be encrypted -- but the min/max that *picks* those values
    // runs on the incoming plaintext first, since random-nonce ciphertext has
    // no usable ordering. Computed for every slot up front and encrypted in
    // one batch rather than two encrypt calls per slot: on Android each call
    // is a JNI hop into the Keystore, and an import can cover thousands of
    // slots.
    let mut plain_timestamps: Vec<String> = Vec::with_capacity(order.len() * 2);
    for slot in &order {
        let group = &groups[slot];
        // `created_at` for a brand-new slot is the earliest among the rows
        // collapsing into it; `updated_at` is the latest of the group (falling
        // back to created_at when a legacy export omits it). Plain string
        // comparison is safe -- these are all `toISOString()` UTC strings.
        let created = group.iter().map(|r| r.created_at.as_str()).min().unwrap_or_default().to_string();
        let updated = group
            .iter()
            .map(|r| r.updated_at.as_deref().unwrap_or(r.created_at.as_str()))
            .max()
            .unwrap_or_default()
            .to_string();
        plain_timestamps.push(created);
        plain_timestamps.push(updated);
    }
    let stored_timestamps = cipher.encrypt_many(&plain_timestamps).await?;

    let mut merged_slot_count = 0usize;

    for (slot_index, slot) in order.iter().enumerate() {
        let group = &groups[slot];
        let stored_created_at = &stored_timestamps[slot_index * 2];
        let stored_updated_at = &stored_timestamps[slot_index * 2 + 1];

        let existing_rows: Vec<(i64, String)> = if mode == ImportMode::Merge {
            let db_rows = sqlx::query("SELECT id, text FROM reflection WHERE slot_start_at = ? ORDER BY id ASC")
                .bind(slot)
                .fetch_all(&mut **tx)
                .await
                .map_err(|e| e.to_string())?;
            let mut ids = Vec::with_capacity(db_rows.len());
            let mut stored = Vec::with_capacity(db_rows.len());
            for row in &db_rows {
                ids.push(row.try_get::<i64, _>("id").map_err(|e| e.to_string())?);
                stored.push(row.try_get::<String, _>("text").map_err(|e| e.to_string())?);
            }
            // One batch rather than per row: on Android each decrypt is a
            // JNI hop into the Keystore.
            let decrypted = cipher.decrypt_many(&stored).await?;
            ids.into_iter().zip(decrypted).collect()
        } else {
            Vec::new()
        };

        let mut existing_lines_raw: Vec<String> = Vec::new();
        for (_, text) in &existing_rows {
            existing_lines_raw.extend(line_split_trim(text));
        }
        let existing_baseline = dedupe_first_seen_ci(existing_lines_raw);

        let mut incoming_lines: Vec<String> = Vec::new();
        for row in group.iter() {
            incoming_lines.extend(line_split_trim(&row.text));
        }

        let final_text = merge_reflection_lines(&existing_baseline, &incoming_lines).join("\n");
        let final_text_stored = cipher.encrypt(&final_text).await?;

        if existing_rows.len() + group.len() > 1 {
            merged_slot_count += 1;
        }

        if let Some((first_id, _)) = existing_rows.first() {
            let survivor_id = *first_id;
            sqlx::query("UPDATE reflection SET text = ?, updated_at = ? WHERE id = ?")
                .bind(&final_text_stored)
                .bind(stored_updated_at)
                .bind(survivor_id)
                .execute(&mut **tx)
                .await
                .map_err(|e| e.to_string())?;

            let other_ids: Vec<i64> = existing_rows[1..].iter().map(|(id, _)| *id).collect();
            if !other_ids.is_empty() {
                let placeholders = other_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");

                // Query string is dynamic (variable-length IN-list), so it
                // needs its own named binding -- `sqlx::query(&format!(...))`
                // inline would borrow a temporary `String` that gets dropped
                // before the later `.bind()`/`.execute()` calls that need it.
                let delete_sql = format!("DELETE FROM reflection WHERE id IN ({placeholders})");
                let mut delete_dupes = sqlx::query(&delete_sql);
                for id in &other_ids {
                    delete_dupes = delete_dupes.bind(id);
                }
                delete_dupes.execute(&mut **tx).await.map_err(|e| e.to_string())?;
            }
        } else {
            // No existing row: brand-new slot. `rev` is deliberately not named
            // here -- the table's rev triggers assign this device's own value,
            // which is what makes a row received from one peer forward on to
            // another.
            sqlx::query("INSERT INTO reflection (created_at, slot_start_at, text, updated_at) VALUES (?, ?, ?, ?)")
                .bind(stored_created_at)
                .bind(slot)
                .bind(&final_text_stored)
                .bind(stored_updated_at)
                .execute(&mut **tx)
                .await
                .map_err(|e| e.to_string())?;
        }
    }

    Ok(merged_slot_count)
}

/// Appends every row fresh (own autoincrement id, the file's is never
/// reused, nothing references their ids so no id remapping is needed --
/// same as db.ts's old TS loop), except this dedupes: a row whose
/// `(app_id, platform, device_name, started_at, ended_at)` already exists
/// is skipped rather than duplicated (`display_name` deliberately excluded
/// from the key -- it's a display-only label, not part of a session's
/// identity, per docs/dev/screen-time.md's Screen time tracking section). Plain
/// `INSERT ... WHERE NOT EXISTS` rather than a `UNIQUE` constraint + `INSERT
/// OR IGNORE`: a `UNIQUE` index would need a backfill migration to dedupe
/// any rows a pre-fix double-import already wrote, and would also start
/// constraining `screen_time.rs`'s normal capture-write path, which this
/// dedupe has no reason to touch. `idx_screen_time_session_dedupe` (db.rs
/// keyed on app_id_hash) is what keeps this `NOT EXISTS`
/// check fast on a table documented as likely to become the largest by row
/// count.
///
/// The equality check itself compares `app_id_hash`, not `app_id`: since
/// `app_id`/`display_name` are `crypto.rs`'s usual random-nonce ciphertext
/// (see docs/dev/encryption.md's "Encryption at rest"), the same plaintext never encrypts
/// to the same value twice, so a `WHERE app_id = ?` match would never fire
/// even for a genuine re-import of the same file. `app_id_hash` is a
/// deterministic HMAC-SHA256 "blind index" of `app_id` that exists
/// specifically so this comparison keeps working. Incoming rows are always
/// plaintext, whichever caller it is (a file import's JSON is plaintext by
/// design; a P2P payload was decrypted by the sender -- see p2p_sync.rs), so
/// they're hashed/encrypted here rather than needing a decrypt pass first,
/// unlike `import_reflections`' existing-row merge. Batched once for the
/// whole incoming slice (each Android call is a JNI hop), then one INSERT
/// statement per row -- db.ts's chunked multi-row INSERT amortizes
/// tauri-plugin-sql's per-call IPC overhead, which doesn't exist here (this
/// runs entirely inside one Rust process/connection). Returns how many rows
/// were skipped as duplicates.
pub(crate) async fn import_screen_time_sessions(
    tx: &mut Transaction<'_, Sqlite>,
    cipher: &FieldCipher,
    rows: &[ImportScreenTimeSessionRow],
) -> Result<usize, String> {
    if rows.is_empty() {
        return Ok(0);
    }

    let app_ids: Vec<String> = rows.iter().map(|r| r.app_id.clone()).collect();
    let hashes = cipher.blind_index_many(&app_ids).await?;
    let encrypted_app_ids = cipher.encrypt_many(&app_ids).await?;

    // Empty display_name stays plain '' -- same rule db.ts's
    // saveScreenTimeSessions and crypto.rs's screen-time backfill use.
    let display_names: Vec<String> = rows.iter().map(|r| r.display_name.clone()).collect();
    let to_encrypt: Vec<String> = display_names.iter().filter(|v| !v.is_empty()).cloned().collect();
    let mut encrypted_non_empty =
        if to_encrypt.is_empty() { Vec::new() } else { cipher.encrypt_many(&to_encrypt).await? }.into_iter();
    let mut encrypted_display_names = Vec::with_capacity(display_names.len());
    for v in &display_names {
        if v.is_empty() {
            encrypted_display_names.push(String::new());
        } else {
            encrypted_display_names
                .push(encrypted_non_empty.next().ok_or("display_name encryption returned too few values")?);
        }
    }

    let mut duplicate_count = 0usize;
    for (i, row) in rows.iter().enumerate() {
        let result = sqlx::query(
            "INSERT INTO screen_time_session (app_id, display_name, app_id_hash, platform, device_name, started_at, ended_at)
             SELECT ?, ?, ?, ?, ?, ?, ?
             WHERE NOT EXISTS (
                 SELECT 1 FROM screen_time_session
                 WHERE app_id_hash = ? AND platform = ? AND device_name = ? AND started_at = ? AND ended_at = ?
             )",
        )
        .bind(&encrypted_app_ids[i])
        .bind(&encrypted_display_names[i])
        .bind(&hashes[i])
        .bind(&row.platform)
        .bind(&row.device_name)
        .bind(&row.started_at)
        .bind(&row.ended_at)
        .bind(&hashes[i])
        .bind(&row.platform)
        .bind(&row.device_name)
        .bind(&row.started_at)
        .bind(&row.ended_at)
        .execute(&mut **tx)
        .await
        .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            duplicate_count += 1;
        }
    }
    Ok(duplicate_count)
}

/// Groups `rows` by `slot_start_at` (merge mode only -- replace mode skips
/// the existing-row query since the table was just wiped) and, per slot,
/// keeps exactly one row: whichever of {existing rows} ∪ {incoming rows} has
/// the earliest `created_at` (plain string comparison -- these are all
/// `toISOString()` UTC strings). Ties favor the existing row, avoiding a
/// pointless delete+insert when it's genuinely the same event. Any other
/// existing row for that slot is deleted (cleans up duplicates a pre-fix
/// double-import already wrote, same spirit as `import_reflections`'s
/// collapse), and every other incoming row for that slot is skipped.
///
/// Like `import_reflections`, this only ever looks at slots that actually
/// appear in `rows` -- a slot with pre-existing duplicate rows but nothing
/// incoming for it is never visited, so its duplicates aren't cleaned up by
/// this pass. That only matters for the rare case a previous double-import
/// left duplicates on a slot the current import file doesn't touch at all.
///
/// Unlike `import_reflections`, there's no FK to repoint here at all --
/// `wellness_check.slot_start_at` replaced
/// `wellness_check.reflection_id` specifically so this dedupe wouldn't need
/// to remap anything through an id map. Returns how many incoming rows were
/// skipped (lost the collapse to something else for their slot).
///
/// The dedupe itself never reads the four boolean values (only
/// `created_at`), so encryption only touches the `incoming_wins` insert
/// branch: `cipher` encrypts the incoming survivor's four values before they
/// land in the DB (see docs/dev/encryption.md's "Encryption at rest"). The
/// existing-survivor branch never rewrites a row, so already-encrypted data
/// at rest is left untouched.
pub(crate) async fn import_wellness_checks(
    tx: &mut Transaction<'_, Sqlite>,
    cipher: &FieldCipher,
    rows: &[ImportWellnessCheckRow],
    mode: ImportMode,
) -> Result<usize, String> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<&ImportWellnessCheckRow>> = HashMap::new();
    for row in rows {
        groups
            .entry(row.slot_start_at.clone())
            .or_insert_with(|| {
                order.push(row.slot_start_at.clone());
                Vec::new()
            })
            .push(row);
    }

    let mut duplicate_count = 0usize;

    for slot in order {
        let group = &groups[&slot];

        let existing_rows: Vec<(i64, String)> = if mode == ImportMode::Merge {
            let db_rows = sqlx::query(
                "SELECT id, created_at FROM wellness_check WHERE slot_start_at = ? ORDER BY created_at ASC, id ASC",
            )
            .bind(&slot)
            .fetch_all(&mut **tx)
            .await
            .map_err(|e| e.to_string())?;
            let mut out = Vec::with_capacity(db_rows.len());
            for row in &db_rows {
                let id: i64 = row.try_get("id").map_err(|e| e.to_string())?;
                let created_at: String = row.try_get("created_at").map_err(|e| e.to_string())?;
                out.push((id, created_at));
            }
            out
        } else {
            Vec::new()
        };

        // The earliest incoming row for this slot -- the only one that can
        // possibly win, since anything else in `group` is by definition not
        // the minimum among incoming rows and would lose to it regardless of
        // what the existing side looks like.
        let incoming_survivor = group.iter().min_by(|a, b| a.created_at.cmp(&b.created_at)).unwrap();

        let existing_survivor = existing_rows.first();

        // Ties favor the existing row (`<`, not `<=`): equal timestamps are
        // treated as the same event, so there's no reason to delete+reinsert.
        let incoming_wins = match existing_survivor {
            Some((_, existing_created_at)) => incoming_survivor.created_at < *existing_created_at,
            None => true,
        };

        if incoming_wins {
            // Incoming rows are always plaintext (a JSON import or a
            // P2P-decrypted payload) -- encrypt on the way in, same as
            // import_reflections does for `text`.
            let plaintexts = [
                incoming_survivor.relaxed_eyes.to_string(),
                incoming_survivor.exercise.to_string(),
                incoming_survivor.drank_water.to_string(),
                incoming_survivor.washroom.to_string(),
            ];
            let ciphertexts = cipher.encrypt_many(&plaintexts).await?;

            sqlx::query(
                "INSERT INTO wellness_check (slot_start_at, relaxed_eyes, exercise, drank_water, washroom, created_at)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(&slot)
            .bind(&ciphertexts[0])
            .bind(&ciphertexts[1])
            .bind(&ciphertexts[2])
            .bind(&ciphertexts[3])
            .bind(&incoming_survivor.created_at)
            .execute(&mut **tx)
            .await
            .map_err(|e| e.to_string())?;

            // The incoming survivor won outright, so every existing row for
            // this slot (if any) is superseded.
            let existing_ids: Vec<i64> = existing_rows.iter().map(|(id, _)| *id).collect();
            if !existing_ids.is_empty() {
                let placeholders = existing_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
                let delete_sql = format!("DELETE FROM wellness_check WHERE id IN ({placeholders})");
                let mut delete_losers = sqlx::query(&delete_sql);
                for id in &existing_ids {
                    delete_losers = delete_losers.bind(id);
                }
                delete_losers.execute(&mut **tx).await.map_err(|e| e.to_string())?;
            }

            duplicate_count += group.len() - 1;
        } else {
            // An existing row already covers this slot and is at least as
            // old as anything incoming -- delete any *other* pre-existing
            // duplicates, but insert nothing.
            let other_existing_ids: Vec<i64> = existing_rows[1..].iter().map(|(id, _)| *id).collect();
            if !other_existing_ids.is_empty() {
                let placeholders = other_existing_ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
                let delete_sql = format!("DELETE FROM wellness_check WHERE id IN ({placeholders})");
                let mut delete_dupes = sqlx::query(&delete_sql);
                for id in &other_existing_ids {
                    delete_dupes = delete_dupes.bind(id);
                }
                delete_dupes.execute(&mut **tx).await.map_err(|e| e.to_string())?;
            }

            duplicate_count += group.len();
        }
    }

    Ok(duplicate_count)
}

/// Shared by `daily_task_list` and `not_to_do_list` -- both are keyed by a
/// real `PRIMARY KEY` (`date`), so unlike `reflection`/`wellness_check`
/// there's no duplicate-row collapsing to do here, just a per-day upsert.
///
/// In merge mode, a day that already has content gets it git-style
/// line-merged with the imported day's content via `append_unique_lines_ci`
/// (existing lines kept, new incoming lines appended -- no "skip" handling,
/// that convention is specific to the break overlay's reflection textarea)
/// rather than the import blindly overwriting it. A day with no existing
/// row is inserted fresh either way -- same as a brand-new reflection slot.
///
/// `table` is always one of the two literal table names this module's own
/// call sites pass (never external/user input), so interpolating it
/// directly into the SQL string is safe here -- sqlx has no way to bind an
/// identifier as a query parameter.
///
/// Same encryption boundary as `import_reflections`: the stored `content` is
/// decrypted before the line merge (which needs to read it) and the result is
/// re-encrypted before the upsert; `rows` arrives plaintext from both callers.
pub(crate) async fn merge_import_day_rows(
    tx: &mut Transaction<'_, Sqlite>,
    cipher: &FieldCipher,
    table: &str,
    rows: &[(&str, &str, &str)],
    mode: ImportMode,
) -> Result<(), String> {
    for &(date, content, updated_at) in rows {
        let merged_content = if mode == ImportMode::Merge {
            let existing: Option<String> =
                sqlx::query_scalar(&format!("SELECT content FROM {table} WHERE date = ?"))
                    .bind(date)
                    .fetch_optional(&mut **tx)
                    .await
                    .map_err(|e| e.to_string())?;
            match existing {
                Some(existing_stored) => {
                    let existing_content = cipher.decrypt(&existing_stored).await?;
                    let baseline = dedupe_first_seen_ci(line_split_trim(&existing_content));
                    let incoming_lines = line_split_trim(content);
                    append_unique_lines_ci(&baseline, &incoming_lines).join("\n")
                }
                None => content.to_string(),
            }
        } else {
            content.to_string()
        };
        let merged_content = cipher.encrypt(&merged_content).await?;

        let sql = if mode == ImportMode::Merge {
            format!(
                "INSERT INTO {table} (date, content, updated_at) VALUES (?, ?, ?)
                 ON CONFLICT(date) DO UPDATE SET content = excluded.content, updated_at = excluded.updated_at"
            )
        } else {
            format!("INSERT INTO {table} (date, content, updated_at) VALUES (?, ?, ?)")
        };
        sqlx::query(&sql)
            .bind(date)
            .bind(&merged_content)
            .bind(updated_at)
            .execute(&mut **tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Keyed by `id` (a client-generated, cross-device-stable UUID -- see
/// `ImportBulkEditPresetRow`'s doc comment), so unlike `reflection`/
/// `wellness_check` there's no natural-key grouping/collapsing to do here.
/// Merge mode is last-write-wins by `updated_at`, not a line merge: a
/// preset's fields are a fixed, atomically-replaced snippet the user
/// explicitly saved, not prose that's meant to accumulate content from both
/// sides the way a day's task list does. The `WHERE excluded.updated_at >
/// bulk_edit_preset.updated_at` clause on the upsert is what makes this LWW
/// rather than "imported always wins" -- a row is a no-op (`rows_affected()
/// == 0`) whenever the existing one is already at least as new, which is
/// what `stale_count` below counts. Replace mode always inserts fresh, same
/// as every other table (the caller wipes the table first).
///
/// **Encryption boundary**: unlike `import_reflections`'/
/// `merge_import_day_rows`'s content-aware merges, this never needs to read
/// an *existing* row's ciphertext (LWW never compares content, only
/// `updated_at`), so `start_time`/`end_time`/`text` are simply
/// batch-encrypted on the way in. `rows` arrives plaintext from both callers
/// (a file import's JSON is plaintext by design; a P2P payload was decrypted
/// by the sender -- see `p2p_sync::build_delta_payload`).
pub(crate) async fn import_bulk_edit_presets(
    tx: &mut Transaction<'_, Sqlite>,
    cipher: &FieldCipher,
    rows: &[ImportBulkEditPresetRow],
    mode: ImportMode,
) -> Result<usize, String> {
    if rows.is_empty() {
        return Ok(0);
    }

    let flat_values: Vec<String> =
        rows.iter().flat_map(|r| [r.start_time.clone(), r.end_time.clone(), r.text.clone()]).collect();
    let encrypted = cipher.encrypt_many(&flat_values).await?;

    let mut stale_count = 0usize;
    for (i, row) in rows.iter().enumerate() {
        let start_time = &encrypted[i * 3];
        let end_time = &encrypted[i * 3 + 1];
        let text = &encrypted[i * 3 + 2];

        let sql = if mode == ImportMode::Merge {
            "INSERT INTO bulk_edit_preset (id, name, start_time, end_time, text, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                 name = excluded.name, start_time = excluded.start_time, end_time = excluded.end_time,
                 text = excluded.text, updated_at = excluded.updated_at
             WHERE excluded.updated_at > bulk_edit_preset.updated_at"
        } else {
            "INSERT INTO bulk_edit_preset (id, name, start_time, end_time, text, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)"
        };
        let result = sqlx::query(sql)
            .bind(&row.id)
            .bind(&row.name)
            .bind(start_time)
            .bind(end_time)
            .bind(text)
            .bind(&row.created_at)
            .bind(&row.updated_at)
            .execute(&mut **tx)
            .await
            .map_err(|e| e.to_string())?;
        if mode == ImportMode::Merge && result.rows_affected() == 0 {
            stale_count += 1;
        }
    }
    Ok(stale_count)
}

// --- Habits: tombstone-aware last-write-wins ------------------------------

/// What merging one incoming habit/habit_log row against the stored row
/// (if any) should do. Pure, so the rule is unit tested on its own.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum LwwDecision {
    Insert,
    Overwrite,
    Skip,
}

/// The merge rule for the habit tables:
/// - nothing stored -> insert (a tombstone too, so the delete keeps travelling);
/// - stored row is a tombstone -> skip (deletes are final);
/// - incoming is a tombstone -> overwrite (deletes beat any edit);
/// - otherwise last-write-wins on `updated_at`, ties keeping what's stored.
///
/// A delete winning regardless of timestamps is deliberate: the alternative
/// lets a device that edited a habit before learning it was deleted bring it
/// back, which for sensitive data (a deleted "Periods" log) is the worse
/// failure.
pub(crate) fn lww_decision(
    existing: Option<(bool, &str)>,
    incoming_deleted: bool,
    incoming_updated_at: &str,
) -> LwwDecision {
    match existing {
        None => LwwDecision::Insert,
        Some((true, _)) => LwwDecision::Skip,
        Some(_) if incoming_deleted => LwwDecision::Overwrite,
        Some((false, existing_updated_at)) => {
            if timestamp_is_newer(incoming_updated_at, existing_updated_at) {
                LwwDecision::Overwrite
            } else {
                LwwDecision::Skip
            }
        }
    }
}

/// RFC3339 comparison, falling back to string order only for a value that
/// doesn't parse (both sides normally come from JS `toISOString()`, where the
/// two agree anyway).
fn timestamp_is_newer(candidate: &str, current: &str) -> bool {
    match (
        chrono::DateTime::parse_from_rfc3339(candidate),
        chrono::DateTime::parse_from_rfc3339(current),
    ) {
        (Ok(a), Ok(b)) => a > b,
        _ => candidate > current,
    }
}

fn now_iso_millis() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

enum PlainValue {
    Text(String),
    Int(i64),
}

/// One row headed for `habit` or `habit_log`, flattened so both tables share
/// `import_lww_rows`.
struct LwwRow {
    id: String,
    deleted: bool,
    created_at: String,
    updated_at: String,
    /// Content columns, in the caller's `encrypted_cols` order. Stored
    /// blank (plain '', never ciphertext) on a tombstone.
    encrypted: Vec<String>,
    /// Structural columns, in the caller's `plain_cols` order.
    plain: Vec<PlainValue>,
}

/// Merges `rows` into `table` by id. Returns how many were skipped (stale, or
/// hitting an existing tombstone).
///
/// Unlike `import_bulk_edit_presets`, `updated_at` is ciphertext here, so the
/// LWW comparison can't run in SQL: the stored rows' timestamps are fetched
/// and decrypted in one batch, compared in Rust, and the incoming side is
/// encrypted in one batch. Duplicate ids within `rows` are folded first with
/// the same rule, so a batch can't trip the primary key.
async fn import_lww_rows(
    tx: &mut Transaction<'_, Sqlite>,
    cipher: &FieldCipher,
    table: &str,
    encrypted_cols: &[&str],
    plain_cols: &[&str],
    rows: Vec<LwwRow>,
    mode: ImportMode,
) -> Result<usize, String> {
    if rows.is_empty() {
        return Ok(0);
    }

    // Fold duplicate ids among the incoming rows, keeping first-seen order.
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, LwwRow> = HashMap::new();
    let mut stale = 0usize;
    for row in rows {
        let decision = by_id
            .get(&row.id)
            .map(|kept| lww_decision(Some((kept.deleted, &kept.updated_at)), row.deleted, &row.updated_at));
        match decision {
            None => {
                order.push(row.id.clone());
                by_id.insert(row.id.clone(), row);
            }
            Some(decision) => {
                if decision == LwwDecision::Overwrite {
                    by_id.insert(row.id.clone(), row);
                }
                stale += 1;
            }
        }
    }

    // What's already stored, decrypted in one batch. Replace mode just wiped
    // the table, so there's nothing to look up.
    let mut existing: HashMap<String, (bool, String)> = HashMap::new();
    if mode == ImportMode::Merge {
        let mut found: Vec<(String, bool, String)> = Vec::new();
        for id in &order {
            let row: Option<(i64, String)> =
                sqlx::query_as(&format!("SELECT deleted, updated_at FROM {table} WHERE id = ?"))
                    .bind(id)
                    .fetch_optional(&mut **tx)
                    .await
                    .map_err(|e| e.to_string())?;
            if let Some((deleted, updated_at)) = row {
                found.push((id.clone(), deleted != 0, updated_at));
            }
        }
        let decrypted =
            cipher.decrypt_many(&found.iter().map(|(_, _, u)| u.clone()).collect::<Vec<_>>()).await?;
        for ((id, deleted, _), updated_at) in found.into_iter().zip(decrypted) {
            existing.insert(id, (deleted, updated_at));
        }
    }

    let mut writes: Vec<(LwwDecision, LwwRow)> = Vec::new();
    for id in order {
        let row = by_id.remove(&id).expect("every ordered id was inserted");
        let decision = lww_decision(
            existing.get(&id).map(|(d, u)| (*d, u.as_str())),
            row.deleted,
            &row.updated_at,
        );
        if decision == LwwDecision::Skip {
            stale += 1;
        } else {
            writes.push((decision, row));
        }
    }
    if writes.is_empty() {
        return Ok(stale);
    }

    // One encrypt batch: every content column plus both timestamps, per row.
    let per_row = encrypted_cols.len() + 2;
    let flat: Vec<String> = writes
        .iter()
        .flat_map(|(_, r)| {
            r.encrypted.iter().cloned().chain([r.created_at.clone(), r.updated_at.clone()])
        })
        .collect();
    let encrypted = cipher.encrypt_many(&flat).await?;

    let insert_cols: Vec<&str> = std::iter::once("id")
        .chain(encrypted_cols.iter().copied())
        .chain(plain_cols.iter().copied())
        .chain(["deleted", "created_at", "updated_at"])
        .collect();
    let insert_sql = format!(
        "INSERT INTO {table} ({}) VALUES ({})",
        insert_cols.join(", "),
        vec!["?"; insert_cols.len()].join(", ")
    );
    let update_sql = format!(
        "UPDATE {table} SET {} WHERE id = ?",
        insert_cols[1..].iter().map(|c| format!("{c} = ?")).collect::<Vec<_>>().join(", ")
    );

    for (i, (decision, row)) in writes.into_iter().enumerate() {
        let enc = &encrypted[i * per_row..(i + 1) * per_row];
        let content_cols = encrypted_cols.len();
        let sql = if decision == LwwDecision::Insert { &insert_sql } else { &update_sql };
        let mut query = sqlx::query(sql);
        if decision == LwwDecision::Insert {
            query = query.bind(row.id.clone());
        }
        for value in &enc[..content_cols] {
            // A tombstone's content is stored as plain '' -- there's nothing
            // left to protect, and readers never decrypt deleted rows.
            query = query.bind(if row.deleted { String::new() } else { value.clone() });
        }
        for value in row.plain {
            query = match value {
                PlainValue::Text(t) => query.bind(t),
                PlainValue::Int(n) => query.bind(n),
            };
        }
        query = query
            .bind(row.deleted as i64)
            .bind(enc[content_cols].clone())
            .bind(enc[content_cols + 1].clone());
        if decision == LwwDecision::Overwrite {
            query = query.bind(row.id.clone());
        }
        query.execute(&mut **tx).await.map_err(|e| e.to_string())?;
    }
    Ok(stale)
}

/// Tombstones every live log whose habit is deleted. Covers a log the
/// sending device never had (logged here before the delete arrived), which
/// the sender's own cascade couldn't reach. The rewrite advances `rev`, so
/// these tombstones forward on to other peers too.
async fn cascade_habit_tombstones(tx: &mut Transaction<'_, Sqlite>, cipher: &FieldCipher) -> Result<(), String> {
    let orphaned: Vec<String> = sqlx::query_scalar(
        "SELECT l.id FROM habit_log l JOIN habit h ON h.id = l.habit_id
         WHERE h.deleted = 1 AND l.deleted = 0",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| e.to_string())?;
    if orphaned.is_empty() {
        return Ok(());
    }
    let stamps = cipher.encrypt_many(&vec![now_iso_millis(); orphaned.len()]).await?;
    for (id, updated_at) in orphaned.iter().zip(stamps) {
        sqlx::query(
            "UPDATE habit_log SET deleted = 1, log_date = '', log_time = '', note = '', updated_at = ? WHERE id = ?",
        )
        .bind(updated_at)
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Imports both habit tables (habits first, so the cascade sees them) and
/// then applies the delete cascade. Shared by the file import and P2P sync's
/// `apply_payload`. Returns the number of rows skipped as stale.
pub(crate) async fn import_habit_data(
    tx: &mut Transaction<'_, Sqlite>,
    cipher: &FieldCipher,
    habits: &[ImportHabitRow],
    logs: &[ImportHabitLogRow],
    mode: ImportMode,
) -> Result<usize, String> {
    if habits.is_empty() && logs.is_empty() {
        return Ok(0);
    }
    let habit_rows = habits
        .iter()
        .map(|h| LwwRow {
            id: h.id.clone(),
            deleted: h.deleted,
            created_at: h.created_at.clone(),
            updated_at: h.updated_at.clone(),
            encrypted: vec![h.name.clone(), h.emoji.clone(), h.color.clone(), h.target_days.clone()],
            plain: vec![PlainValue::Int(h.sort_order), PlainValue::Int(h.archived as i64)],
        })
        .collect();
    let mut stale = import_lww_rows(
        tx,
        cipher,
        "habit",
        &["name", "emoji", "color", "target_days"],
        &["sort_order", "archived"],
        habit_rows,
        mode,
    )
    .await?;

    let log_rows = logs
        .iter()
        .map(|l| LwwRow {
            id: l.id.clone(),
            deleted: l.deleted,
            created_at: l.created_at.clone(),
            updated_at: l.updated_at.clone(),
            encrypted: vec![l.log_date.clone(), l.log_time.clone(), l.note.clone()],
            plain: vec![PlainValue::Text(l.habit_id.clone())],
        })
        .collect();
    stale += import_lww_rows(
        tx,
        cipher,
        "habit_log",
        &["log_date", "log_time", "note"],
        &["habit_id"],
        log_rows,
        mode,
    )
    .await?;

    cascade_habit_tombstones(tx, cipher).await?;
    Ok(stale)
}

#[tauri::command]
pub async fn import_data(app: AppHandle, data: ImportData, mode: ImportMode, include_settings: bool) -> Result<ImportResult, String> {
    let pool = db::open_direct_pool(&app).await?;
    // Resolved once for the whole import rather than per row -- see
    // crypto::FieldCipher. Deliberately before the transaction opens: if the
    // key can't be resolved at all, fail before touching the database rather
    // than partway through a replace-mode wipe.
    let cipher = FieldCipher::resolve(&app).await?;
    let mut tx = pool.begin().await.map_err(|e| format!("failed to start import transaction: {e}"))?;

    if mode == ImportMode::Replace {
        // Order no longer matters for FK reasons (wellness_check.slot_start_at,
        // it replaced the reflection_id FK) -- kept in the same
        // order as before purely because there's no reason to change it.
        sqlx::query("DELETE FROM wellness_check").execute(&mut *tx).await.map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM reflection").execute(&mut *tx).await.map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM daily_task_list").execute(&mut *tx).await.map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM not_to_do_list").execute(&mut *tx).await.map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM screen_time_session").execute(&mut *tx).await.map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM bulk_edit_preset").execute(&mut *tx).await.map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM habit_log").execute(&mut *tx).await.map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM habit").execute(&mut *tx).await.map_err(|e| e.to_string())?;
        if include_settings {
            // Device-local settings survive a replace-mode wipe: the key's
            // location (key_store::LOCATION_SETTING) and the app lock PIN,
            // recovery code and their attempt counters
            // (app_lock::DEVICE_LOCAL_SETTINGS).
            // The calendar source list holds secret iCal URLs, also device-local.
            let kept: Vec<&str> = std::iter::once(crate::key_store::LOCATION_SETTING)
                .chain(std::iter::once(crate::calendar::SOURCES_KEY))
                .chain(crate::app_lock::DEVICE_LOCAL_SETTINGS)
                .collect();
            let placeholders = vec!["?"; kept.len()].join(", ");
            let wipe_sql = format!("DELETE FROM app_setting WHERE key NOT IN ({placeholders})");
            let mut wipe = sqlx::query(&wipe_sql);
            for key in &kept {
                wipe = wipe.bind(*key);
            }
            wipe.execute(&mut *tx).await.map_err(|e| e.to_string())?;
        }
    }

    let merged_slot_count = import_reflections(&mut tx, &cipher, &data.reflection, mode).await?;
    let wellness_check_duplicate_count = import_wellness_checks(&mut tx, &cipher, &data.wellness_check, mode).await?;

    let daily_task_rows: Vec<(&str, &str, &str)> = data
        .daily_task_list
        .iter()
        .map(|r| (r.date.as_str(), r.content.as_str(), r.updated_at.as_str()))
        .collect();
    merge_import_day_rows(&mut tx, &cipher, "daily_task_list", &daily_task_rows, mode).await?;

    let not_to_do_rows: Vec<(&str, &str, &str)> = data
        .not_to_do_list
        .iter()
        .map(|r| (r.date.as_str(), r.content.as_str(), r.updated_at.as_str()))
        .collect();
    merge_import_day_rows(&mut tx, &cipher, "not_to_do_list", &not_to_do_rows, mode).await?;

    let screen_time_duplicate_count = import_screen_time_sessions(&mut tx, &cipher, &data.screen_time_session).await?;
    let bulk_edit_preset_stale_count =
        import_bulk_edit_presets(&mut tx, &cipher, &data.bulk_edit_preset, mode).await?;
    import_habit_data(&mut tx, &cipher, &data.habit, &data.habit_log, mode).await?;

    if include_settings {
        // Where this device's encryption key lives is never another
        // device's call (see key_store::LOCATION_SETTING).
        // Nor is this device's app lock PIN (app_lock::DEVICE_LOCAL_SETTINGS).
        for row in data.app_setting.iter().filter(|r| {
            r.key != crate::key_store::LOCATION_SETTING
                && r.key != crate::calendar::SOURCES_KEY
                && !crate::app_lock::DEVICE_LOCAL_SETTINGS.contains(&r.key.as_str())
        }) {
            let sql = if mode == ImportMode::Merge {
                "INSERT INTO app_setting (key, value) VALUES (?, ?)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value"
            } else {
                "INSERT INTO app_setting (key, value) VALUES (?, ?)"
            };
            sqlx::query(sql)
                .bind(&row.key)
                .bind(&row.value)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }
    }

    // Same staleness gap as p2p_sync.rs's apply_payload, and the same fix:
    // saveTaskList/saveNotToDoList (db.ts) broadcast tasklist://updated/
    // nottodolist://updated after every write so an already-open window
    // (most notably the break overlay, precreated once and potentially still
    // mounted from hours earlier) picks up the change live, but a file import
    // writes these tables directly from Rust with no such broadcast. Only
    // today's row matters, since that's the only date any open window holds
    // in memory; read the post-write content back inside the same
    // transaction so the broadcast can't race a concurrent write to the same
    // row. Correct under both modes: Replace's fresh insert and Merge's
    // line-merge both already landed in the table by this point.
    let today = Local::now().format("%Y-%m-%d").to_string();
    let today_task_list = if data.daily_task_list.iter().any(|r| r.date == today) {
        let content: Option<String> = sqlx::query_scalar("SELECT content FROM daily_task_list WHERE date = ?")
            .bind(&today)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        match content {
            Some(c) => Some(cipher.decrypt(&c).await?),
            None => None,
        }
    } else {
        None
    };
    let today_not_to_do = if data.not_to_do_list.iter().any(|r| r.date == today) {
        let content: Option<String> = sqlx::query_scalar("SELECT content FROM not_to_do_list WHERE date = ?")
            .bind(&today)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        match content {
            Some(c) => Some(cipher.decrypt(&c).await?),
            None => None,
        }
    } else {
        None
    };

    tx.commit().await.map_err(|e| format!("failed to commit import transaction: {e}"))?;

    // Same event name/shape saveTaskList/saveNotToDoList use (see db.ts's
    // TaskListUpdate/NotToDoUpdate), so the existing
    // listenForTaskListUpdates/listenForNotToDoListUpdates listeners in every
    // window apply it unchanged. sourceLabel is a value no real window label
    // can equal, so every window applies the update, including the one that
    // triggered the import (Settings' own task-list state, if it's ever
    // rendered there, should reflect the import too).
    if let Some(content) = today_task_list {
        let _ = app.emit(
            "tasklist://updated",
            serde_json::json!({ "date": today, "content": content, "sourceLabel": "" }),
        );
    }
    if let Some(content) = today_not_to_do {
        let _ = app.emit(
            "nottodolist://updated",
            serde_json::json!({ "date": today, "content": content, "sourceLabel": "" }),
        );
    }

    Ok(ImportResult {
        reflection_count: data.reflection.len(),
        task_list_count: data.daily_task_list.len(),
        not_to_do_list_count: data.not_to_do_list.len(),
        setting_count: if include_settings { data.app_setting.len() } else { 0 },
        wellness_check_count: data.wellness_check.len(),
        screen_time_session_count: data.screen_time_session.len(),
        merged_slot_count,
        screen_time_duplicate_count,
        wellness_check_duplicate_count,
        bulk_edit_preset_count: data.bulk_edit_preset.len(),
        bulk_edit_preset_stale_count,
        habit_count: data.habit.len(),
        habit_log_count: data.habit_log.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(strs: &[&str]) -> Vec<String> {
        strs.iter().map(|s| s.to_string()).collect()
    }

    /// Fixed-key cipher so these tests never touch the real OS credential
    /// store (and don't need an `AppHandle` to get one).
    fn cipher() -> FieldCipher {
        FieldCipher::test_fixed()
    }

    /// Every `text`/`content` value these tests assert on is ciphertext at
    /// rest now, so reading one back means decrypting it (see crypto.rs).
    async fn read_decrypted(pool: &sqlx::SqlitePool, sql: &str) -> String {
        let stored: String = sqlx::query_scalar(sql).fetch_one(pool).await.unwrap();
        assert!(stored.starts_with("enc1:"), "value should have been stored encrypted, got: {stored}");
        cipher().decrypt(&stored).await.unwrap()
    }

    #[test]
    fn fresh_lines_with_no_existing_row() {
        let result = merge_reflection_lines(&[], &lines(&["A", "B"]));
        assert_eq!(result, lines(&["A", "B"]));
    }

    #[test]
    fn case_insensitive_dedupe_against_existing() {
        let existing = lines(&["A", "B"]);
        let result = merge_reflection_lines(&existing, &lines(&["a", "B"]));
        assert_eq!(result, lines(&["A", "B"]));
    }

    #[test]
    fn skip_line_removed_when_real_content_arrives() {
        let existing = lines(&["Skip"]);
        let result = merge_reflection_lines(&existing, &lines(&["Went for a walk"]));
        assert_eq!(result, lines(&["Went for a walk"]));
    }

    // Characterizes `merge_reflection_lines` in isolation -- an all-skip
    // `incoming` is no longer reachable through the real `import_reflections`
    // path, since `is_ignorable_entry` now drops a skip/empty-only row
    // before it's ever handed to this function (see
    // `empty_or_skip_only_incoming_leaves_existing_row_untouched` below for
    // the actual end-to-end behavior: the existing row is left untouched,
    // not appended to).
    #[test]
    fn existing_skip_untouched_and_incoming_skip_appended_when_not_present() {
        let existing = lines(&["Did yoga"]);
        let result = merge_reflection_lines(&existing, &lines(&["Skip"]));
        assert_eq!(result, lines(&["Did yoga", "Skip"]));
    }

    #[test]
    fn existing_skip_left_alone_when_incoming_is_skip_only_and_already_present() {
        let existing = lines(&["Skip"]);
        let result = merge_reflection_lines(&existing, &lines(&["skip"]));
        assert_eq!(result, lines(&["Skip"]));
    }

    #[test]
    fn dedupe_across_duplicate_existing_rows() {
        let raw: Vec<String> = ["A", "A", "B"].iter().map(|s| s.to_string()).collect();
        assert_eq!(dedupe_first_seen_ci(raw), lines(&["A", "B"]));
    }

    #[test]
    fn multiple_imported_rows_collapse_into_one_new_slot() {
        let incoming: Vec<String> = ["A", "A", "C"].iter().map(|s| s.to_string()).collect();
        let result = merge_reflection_lines(&[], &incoming);
        assert_eq!(result, lines(&["A", "C"]));
    }

    #[test]
    fn blank_lines_are_discarded() {
        assert_eq!(line_split_trim("A\n\n  \nB\n"), lines(&["A", "B"]));
    }

    #[test]
    fn entries_that_are_only_skip_or_empty_are_ignorable() {
        assert!(is_ignorable_entry(""));
        assert!(is_ignorable_entry("   \n  \n"));
        assert!(is_ignorable_entry("Skip"));
        assert!(is_ignorable_entry("skip\n\nSKIP"));
        assert!(!is_ignorable_entry("Skip\nWent for a walk"));
        assert!(!is_ignorable_entry("Went for a walk"));
    }

    #[test]
    fn skip_check_is_case_insensitive() {
        assert!(is_skip_line("Skip"));
        assert!(is_skip_line("  SKIP  ".trim()));
        assert!(!is_skip_line("Skipped lunch"));
    }

    // --- DB-backed integration test -------------------------------------
    //
    // The unit tests above only exercise the pure `merge_reflection_lines`
    // algorithm. This one drives `import_reflections` against a real
    // in-memory SQLite DB to confirm the surrounding DB logic -- duplicate
    // pre-existing rows collapsing into the earliest-id survivor -- actually
    // holds together, not just the line merge.

    async fn test_pool() -> sqlx::SqlitePool {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query(
            "CREATE TABLE reflection (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                created_at TEXT NOT NULL,
                slot_start_at TEXT NOT NULL,
                text TEXT NOT NULL,
                updated_at TEXT
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            // TEXT columns so they can hold 'enc1:' ciphertext
            // -- see crypto.rs's ENCRYPTED_COLUMNS.
            "CREATE TABLE wellness_check (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                slot_start_at TEXT NOT NULL DEFAULT '',
                relaxed_eyes TEXT NOT NULL DEFAULT '1',
                exercise TEXT NOT NULL DEFAULT '1',
                drank_water TEXT NOT NULL DEFAULT '1',
                washroom TEXT NOT NULL DEFAULT '0',
                created_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            // Migration 24's shape (app_id_hash added).
            "CREATE TABLE screen_time_session (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                app_id TEXT NOT NULL,
                display_name TEXT NOT NULL DEFAULT '',
                app_id_hash TEXT NOT NULL DEFAULT '',
                platform TEXT NOT NULL,
                device_name TEXT NOT NULL DEFAULT '',
                started_at TEXT NOT NULL,
                ended_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE daily_task_list (
                date TEXT PRIMARY KEY,
                content TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE not_to_do_list (
                date TEXT PRIMARY KEY,
                content TEXT NOT NULL DEFAULT '',
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE bulk_edit_preset (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                start_time TEXT NOT NULL,
                end_time TEXT NOT NULL,
                text TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE habit (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                emoji TEXT NOT NULL DEFAULT '',
                color TEXT NOT NULL DEFAULT '',
                target_days TEXT NOT NULL DEFAULT '',
                sort_order INTEGER NOT NULL DEFAULT 0,
                archived INTEGER NOT NULL DEFAULT 0,
                deleted INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE habit_log (
                id TEXT PRIMARY KEY,
                habit_id TEXT NOT NULL,
                log_date TEXT NOT NULL,
                log_time TEXT NOT NULL DEFAULT '',
                note TEXT NOT NULL DEFAULT '',
                deleted INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn collapses_duplicate_existing_rows_into_earliest_survivor() {
        let pool = test_pool().await;

        // Two pre-existing duplicate rows for the same slot -- id 1 (older,
        // "Skip") and id 2 (newer, real content).
        sqlx::query(
            "INSERT INTO reflection (id, created_at, slot_start_at, text)
             VALUES (1, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', 'Skip')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO reflection (id, created_at, slot_start_at, text)
             VALUES (2, '2026-01-01T00:05:00.000Z', '2026-01-01T00:00:00.000Z', 'Did laundry')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let imported = vec![ImportReflectionRow {
            created_at: "2026-01-01T00:10:00.000Z".to_string(),
            slot_start_at: "2026-01-01T00:00:00.000Z".to_string(),
            text: "Went for a walk".to_string(),
            updated_at: None,
        }];

        let mut tx = pool.begin().await.unwrap();
        let merged_slot_count = import_reflections(&mut tx, &cipher(), &imported, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(merged_slot_count, 1);

        let remaining = sqlx::query("SELECT id, text FROM reflection ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(remaining.len(), 1, "duplicate row (id 2) should have been deleted");
        let id: i64 = remaining[0].try_get("id").unwrap();
        assert_eq!(id, 1, "the earliest existing id survives");
        let text = read_decrypted(&pool, "SELECT text FROM reflection WHERE id = 1").await;
        // Rule 2 fired ("Went for a walk" is non-skip) so existing "Skip" was
        // dropped; "Did laundry" survived from the other duplicate row; the
        // incoming line was appended last.
        assert_eq!(text, "Did laundry\nWent for a walk");
    }

    /// The steady-state path once the one-time migration has run: the
    /// existing row is already ciphertext, so the merge only works at all if
    /// it decrypts on the way in and re-encrypts on the way out. The tests
    /// above seed plaintext, which exercises crypto.rs's passthrough for
    /// not-yet-migrated rows instead -- both paths need covering, since a
    /// database can be in either state.
    #[tokio::test]
    async fn merges_against_an_already_encrypted_existing_row() {
        let pool = test_pool().await;

        let stored = cipher().encrypt("Did laundry").await.unwrap();
        sqlx::query(
            "INSERT INTO reflection (id, created_at, slot_start_at, text)
             VALUES (1, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', ?)",
        )
        .bind(&stored)
        .execute(&pool)
        .await
        .unwrap();

        let imported = vec![ImportReflectionRow {
            created_at: "2026-01-01T00:10:00.000Z".to_string(),
            slot_start_at: "2026-01-01T00:00:00.000Z".to_string(),
            text: "Went for a walk".to_string(),
            updated_at: None,
        }];

        let mut tx = pool.begin().await.unwrap();
        import_reflections(&mut tx, &cipher(), &imported, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        let text = read_decrypted(&pool, "SELECT text FROM reflection WHERE id = 1").await;
        assert_eq!(text, "Did laundry\nWent for a walk", "the encrypted existing line must survive the merge");
    }

    /// The merge branch writes `updated_at` on the surviving row; like
    /// created_at on the insert branch, it has to land as ciphertext rather
    /// than the plaintext value that arrived in the payload.
    #[tokio::test]
    async fn merge_stores_updated_at_encrypted() {
        let pool = test_pool().await;

        let stored = cipher().encrypt("Did laundry").await.unwrap();
        sqlx::query(
            "INSERT INTO reflection (id, created_at, slot_start_at, text)
             VALUES (1, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', ?)",
        )
        .bind(&stored)
        .execute(&pool)
        .await
        .unwrap();

        let imported = vec![ImportReflectionRow {
            created_at: "2026-01-01T00:10:00.000Z".to_string(),
            slot_start_at: "2026-01-01T00:00:00.000Z".to_string(),
            text: "Went for a walk".to_string(),
            updated_at: Some("2026-01-02T08:00:00.000Z".to_string()),
        }];

        let mut tx = pool.begin().await.unwrap();
        import_reflections(&mut tx, &cipher(), &imported, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        let raw: String =
            sqlx::query_scalar("SELECT updated_at FROM reflection WHERE id = 1").fetch_one(&pool).await.unwrap();
        assert!(raw.starts_with("enc1:"), "updated_at should be stored encrypted: {raw}");
        let updated = read_decrypted(&pool, "SELECT updated_at FROM reflection WHERE id = 1").await;
        assert_eq!(updated, "2026-01-02T08:00:00.000Z", "the latest incoming updated_at should win, decrypted intact");
    }

    #[tokio::test]
    async fn no_existing_row_is_a_plain_insert_with_no_merge() {
        let pool = test_pool().await;

        let imported = vec![ImportReflectionRow {
            created_at: "2026-02-01T00:00:00.000Z".to_string(),
            slot_start_at: "2026-02-01T00:00:00.000Z".to_string(),
            text: "Fresh slot".to_string(),
            updated_at: None,
        }];

        let mut tx = pool.begin().await.unwrap();
        let merged_slot_count = import_reflections(&mut tx, &cipher(), &imported, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(merged_slot_count, 0, "a single fresh row with nothing to merge against shouldn't count as merged");

        // created_at arrives plaintext (an export file is plaintext by
        // design, and a P2P payload was decrypted by the sender) and must be
        // stored encrypted, like every other encrypted column here.
        let stored_created_at: String =
            sqlx::query_scalar("SELECT created_at FROM reflection WHERE slot_start_at = '2026-02-01T00:00:00.000Z'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(stored_created_at.starts_with("enc1:"), "created_at should be stored encrypted: {stored_created_at}");
        let created_at =
            read_decrypted(&pool, "SELECT created_at FROM reflection WHERE slot_start_at = '2026-02-01T00:00:00.000Z'")
                .await;
        assert_eq!(created_at, "2026-02-01T00:00:00.000Z");
        let text =
            read_decrypted(&pool, "SELECT text FROM reflection WHERE slot_start_at = '2026-02-01T00:00:00.000Z'").await;
        assert_eq!(text, "Fresh slot");
    }

    #[tokio::test]
    async fn skip_only_row_for_a_new_slot_creates_nothing() {
        let pool = test_pool().await;

        let imported = vec![ImportReflectionRow {
            created_at: "2026-03-01T00:00:00.000Z".to_string(),
            slot_start_at: "2026-03-01T00:00:00.000Z".to_string(),
            text: "Skip".to_string(),
            updated_at: None,
        }];

        let mut tx = pool.begin().await.unwrap();
        let merged_slot_count = import_reflections(&mut tx, &cipher(), &imported, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(merged_slot_count, 0);

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM reflection")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "a skip-only row for a brand-new slot must not create a row at all");
    }

    #[tokio::test]
    async fn empty_or_skip_only_incoming_leaves_existing_row_untouched() {
        let pool = test_pool().await;

        sqlx::query(
            "INSERT INTO reflection (id, created_at, slot_start_at, text)
             VALUES (1, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', 'Did yoga')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let imported = vec![
            ImportReflectionRow {
                created_at: "2026-01-01T00:10:00.000Z".to_string(),
                slot_start_at: "2026-01-01T00:00:00.000Z".to_string(),
                text: "Skip".to_string(),
                updated_at: None,
            },
            ImportReflectionRow {
                created_at: "2026-01-01T00:10:00.000Z".to_string(),
                slot_start_at: "2026-01-01T00:00:00.000Z".to_string(),
                text: "   \n  ".to_string(),
                updated_at: None,
            },
        ];

        let mut tx = pool.begin().await.unwrap();
        let merged_slot_count = import_reflections(&mut tx, &cipher(), &imported, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(merged_slot_count, 0);

        // Untouched means untouched -- still the original plaintext, not
        // re-encrypted, since the merge never ran for this slot at all.
        let text: String =
            sqlx::query_scalar("SELECT text FROM reflection WHERE id = 1").fetch_one(&pool).await.unwrap();
        assert_eq!(text, "Did yoga", "existing row must be left exactly as it was");
    }

    fn screen_time_row(
        app_id: &str,
        display_name: &str,
        platform: &str,
        device_name: &str,
        started_at: &str,
        ended_at: &str,
    ) -> ImportScreenTimeSessionRow {
        ImportScreenTimeSessionRow {
            app_id: app_id.to_string(),
            display_name: display_name.to_string(),
            platform: platform.to_string(),
            device_name: device_name.to_string(),
            started_at: started_at.to_string(),
            ended_at: ended_at.to_string(),
        }
    }

    /// Inserts a pre-existing row the way the real app would have it at
    /// rest post-migration-24: `app_id`/non-empty `display_name` encrypted,
    /// `app_id_hash` the deterministic blind index of the plaintext
    /// `app_id`. Tests below insert via this helper rather than raw
    /// plaintext SQL so the dedupe check (which now compares `app_id_hash`,
    /// not `app_id`) is exercised the way it actually runs in production.
    async fn insert_encrypted_screen_time_row(
        pool: &sqlx::SqlitePool,
        app_id: &str,
        display_name: &str,
        platform: &str,
        device_name: &str,
        started_at: &str,
        ended_at: &str,
    ) {
        let cipher = cipher();
        let encrypted_app_id = cipher.encrypt(app_id).await.unwrap();
        let encrypted_display_name =
            if display_name.is_empty() { String::new() } else { cipher.encrypt(display_name).await.unwrap() };
        let hash = cipher.blind_index_many(&[app_id.to_string()]).await.unwrap().remove(0);
        sqlx::query(
            "INSERT INTO screen_time_session (app_id, display_name, app_id_hash, platform, device_name, started_at, ended_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&encrypted_app_id)
        .bind(&encrypted_display_name)
        .bind(&hash)
        .bind(platform)
        .bind(device_name)
        .bind(started_at)
        .bind(ended_at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn screen_time_duplicate_is_skipped_not_duplicated() {
        let pool = test_pool().await;
        insert_encrypted_screen_time_row(
            &pool,
            "chrome.exe",
            "Google Chrome",
            "windows",
            "laptop-a",
            "2026-01-01T10:00:00.000Z",
            "2026-01-01T10:05:00.000Z",
        )
        .await;

        let imported = vec![screen_time_row(
            "chrome.exe",
            "Google Chrome",
            "windows",
            "laptop-a",
            "2026-01-01T10:00:00.000Z",
            "2026-01-01T10:05:00.000Z",
        )];

        let mut tx = pool.begin().await.unwrap();
        let duplicate_count = import_screen_time_sessions(&mut tx, &cipher(), &imported).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(duplicate_count, 1);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM screen_time_session")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1, "the duplicate must not have been inserted a second time");
    }

    #[tokio::test]
    async fn screen_time_display_name_difference_is_still_a_duplicate() {
        let pool = test_pool().await;
        insert_encrypted_screen_time_row(
            &pool,
            "chrome.exe",
            "",
            "windows",
            "laptop-a",
            "2026-01-01T10:00:00.000Z",
            "2026-01-01T10:05:00.000Z",
        )
        .await;

        // display_name is excluded from the dedupe key -- a resolved friendly
        // name arriving later for the same session must not be treated as a
        // new, distinct session.
        let imported = vec![screen_time_row(
            "chrome.exe",
            "Google Chrome",
            "windows",
            "laptop-a",
            "2026-01-01T10:00:00.000Z",
            "2026-01-01T10:05:00.000Z",
        )];

        let mut tx = pool.begin().await.unwrap();
        let duplicate_count = import_screen_time_sessions(&mut tx, &cipher(), &imported).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(duplicate_count, 1);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM screen_time_session")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn screen_time_distinct_sessions_are_all_inserted() {
        let pool = test_pool().await;

        let imported = vec![
            screen_time_row("chrome.exe", "Google Chrome", "windows", "laptop-a", "2026-01-01T10:00:00.000Z", "2026-01-01T10:05:00.000Z"),
            // Different started_at -- a genuinely different session for the
            // same app/platform/device.
            screen_time_row("chrome.exe", "Google Chrome", "windows", "laptop-a", "2026-01-01T11:00:00.000Z", "2026-01-01T11:05:00.000Z"),
            // Different device_name -- a genuinely different machine.
            screen_time_row("chrome.exe", "Google Chrome", "windows", "laptop-b", "2026-01-01T10:00:00.000Z", "2026-01-01T10:05:00.000Z"),
        ];

        let mut tx = pool.begin().await.unwrap();
        let duplicate_count = import_screen_time_sessions(&mut tx, &cipher(), &imported).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(duplicate_count, 0);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM screen_time_session")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 3);
    }

    /// The property that makes the whole `app_id_hash` design work: since
    /// `app_id` is random-nonce ciphertext (never equal to itself across two
    /// encryptions), a re-import of the exact same file must still be
    /// recognized as duplicates via the hash, not silently re-inserted.
    #[tokio::test]
    async fn screen_time_import_is_idempotent_across_encrypted_rows() {
        let pool = test_pool().await;

        let imported = vec![screen_time_row(
            "chrome.exe",
            "Google Chrome",
            "windows",
            "laptop-a",
            "2026-01-01T10:00:00.000Z",
            "2026-01-01T10:05:00.000Z",
        )];

        let mut tx = pool.begin().await.unwrap();
        let first_pass = import_screen_time_sessions(&mut tx, &cipher(), &imported).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(first_pass, 0, "first import of a new row is never a duplicate");

        let mut tx = pool.begin().await.unwrap();
        let second_pass = import_screen_time_sessions(&mut tx, &cipher(), &imported).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(second_pass, 1, "re-importing the same file must be recognized as a duplicate via app_id_hash");

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM screen_time_session").fetch_one(&pool).await.unwrap();
        assert_eq!(count, 1);
    }

    fn wellness_row(slot_start_at: &str, created_at: &str) -> ImportWellnessCheckRow {
        ImportWellnessCheckRow {
            slot_start_at: slot_start_at.to_string(),
            relaxed_eyes: 1,
            exercise: 1,
            drank_water: 1,
            washroom: 0,
            created_at: created_at.to_string(),
        }
    }

    #[tokio::test]
    async fn wellness_existing_row_wins_over_a_newer_incoming_duplicate() {
        let pool = test_pool().await;

        sqlx::query(
            "INSERT INTO wellness_check (id, slot_start_at, created_at)
             VALUES (1, '2026-01-01T00:00:00.000Z', '2026-01-01T00:05:00.000Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Incoming is newer than the existing row -- existing should win.
        let imported = vec![wellness_row("2026-01-01T00:00:00.000Z", "2026-01-01T00:10:00.000Z")];

        let mut tx = pool.begin().await.unwrap();
        let duplicate_count = import_wellness_checks(&mut tx, &cipher(), &imported, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(duplicate_count, 1);
        let rows = sqlx::query("SELECT id, created_at FROM wellness_check").fetch_all(&pool).await.unwrap();
        assert_eq!(rows.len(), 1, "the incoming duplicate must not have been inserted");
        let id: i64 = rows[0].try_get("id").unwrap();
        let created_at: String = rows[0].try_get("created_at").unwrap();
        assert_eq!(id, 1, "the existing row is untouched");
        assert_eq!(created_at, "2026-01-01T00:05:00.000Z");
    }

    #[tokio::test]
    async fn wellness_older_incoming_row_replaces_a_newer_existing_row() {
        let pool = test_pool().await;

        sqlx::query(
            "INSERT INTO wellness_check (id, slot_start_at, created_at)
             VALUES (1, '2026-01-01T00:00:00.000Z', '2026-01-01T00:10:00.000Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Incoming is older than the existing row -- incoming should win and
        // the existing (newer) row should be deleted.
        let imported = vec![wellness_row("2026-01-01T00:00:00.000Z", "2026-01-01T00:05:00.000Z")];

        let mut tx = pool.begin().await.unwrap();
        let duplicate_count = import_wellness_checks(&mut tx, &cipher(), &imported, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(duplicate_count, 0);
        let rows = sqlx::query("SELECT id, created_at, relaxed_eyes, exercise, drank_water, washroom FROM wellness_check")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "the superseded existing row must have been deleted");
        let id: i64 = rows[0].try_get("id").unwrap();
        let created_at: String = rows[0].try_get("created_at").unwrap();
        assert_ne!(id, 1, "a fresh row was inserted, not the old id reused");
        assert_eq!(created_at, "2026-01-01T00:05:00.000Z");

        // The incoming survivor's booleans must be encrypted at rest, not
        // written as plaintext.
        for column in ["relaxed_eyes", "exercise", "drank_water", "washroom"] {
            let stored: String = rows[0].try_get(column).unwrap();
            assert!(stored.starts_with("enc1:"), "{column} should have been stored encrypted, got: {stored}");
        }
        assert_eq!(cipher().decrypt(rows[0].try_get::<String, _>("relaxed_eyes").unwrap().as_str()).await.unwrap(), "1");
        assert_eq!(cipher().decrypt(rows[0].try_get::<String, _>("exercise").unwrap().as_str()).await.unwrap(), "1");
        assert_eq!(cipher().decrypt(rows[0].try_get::<String, _>("drank_water").unwrap().as_str()).await.unwrap(), "1");
        assert_eq!(cipher().decrypt(rows[0].try_get::<String, _>("washroom").unwrap().as_str()).await.unwrap(), "0");
    }

    #[tokio::test]
    async fn wellness_multiple_existing_duplicates_collapse_to_the_earliest_with_no_incoming_conflict() {
        let pool = test_pool().await;

        sqlx::query(
            "INSERT INTO wellness_check (id, slot_start_at, created_at)
             VALUES (1, '2026-01-01T00:00:00.000Z', '2026-01-01T00:05:00.000Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO wellness_check (id, slot_start_at, created_at)
             VALUES (2, '2026-01-01T00:00:00.000Z', '2026-01-01T00:07:00.000Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        // Like import_reflections, cleanup only runs for slots the import
        // actually touches -- an incoming row for this slot is what triggers
        // the pre-existing duplicate cleanup. This one is newer than both
        // existing rows, so it loses outright and is itself skipped, but its
        // mere presence still collapses the existing duplicates to the
        // earliest.
        let imported = vec![wellness_row("2026-01-01T00:00:00.000Z", "2026-01-01T00:10:00.000Z")];

        let mut tx = pool.begin().await.unwrap();
        let duplicate_count = import_wellness_checks(&mut tx, &cipher(), &imported, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(duplicate_count, 1, "the one incoming row lost and was skipped");
        let rows = sqlx::query("SELECT id FROM wellness_check").fetch_all(&pool).await.unwrap();
        assert_eq!(rows.len(), 1);
        let id: i64 = rows[0].try_get("id").unwrap();
        assert_eq!(id, 1, "the earliest existing row survives");
    }

    #[tokio::test]
    async fn wellness_multiple_incoming_rows_for_a_new_slot_collapse_to_the_earliest() {
        let pool = test_pool().await;

        let imported = vec![
            wellness_row("2026-02-01T00:00:00.000Z", "2026-02-01T00:10:00.000Z"),
            wellness_row("2026-02-01T00:00:00.000Z", "2026-02-01T00:05:00.000Z"),
            wellness_row("2026-02-01T00:00:00.000Z", "2026-02-01T00:15:00.000Z"),
        ];

        let mut tx = pool.begin().await.unwrap();
        let duplicate_count = import_wellness_checks(&mut tx, &cipher(), &imported, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(duplicate_count, 2);
        let rows = sqlx::query("SELECT created_at, relaxed_eyes FROM wellness_check").fetch_all(&pool).await.unwrap();
        assert_eq!(rows.len(), 1);
        let created_at: String = rows[0].try_get("created_at").unwrap();
        assert_eq!(created_at, "2026-02-01T00:05:00.000Z", "the earliest of the three incoming rows wins");
        let relaxed_eyes: String = rows[0].try_get("relaxed_eyes").unwrap();
        assert!(relaxed_eyes.starts_with("enc1:"), "should have been stored encrypted, got: {relaxed_eyes}");
        assert_eq!(cipher().decrypt(&relaxed_eyes).await.unwrap(), "1");
    }

    #[tokio::test]
    async fn wellness_exact_timestamp_tie_keeps_the_existing_row() {
        let pool = test_pool().await;

        sqlx::query(
            "INSERT INTO wellness_check (id, slot_start_at, created_at)
             VALUES (1, '2026-01-01T00:00:00.000Z', '2026-01-01T00:05:00.000Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let imported = vec![wellness_row("2026-01-01T00:00:00.000Z", "2026-01-01T00:05:00.000Z")];

        let mut tx = pool.begin().await.unwrap();
        let duplicate_count = import_wellness_checks(&mut tx, &cipher(), &imported, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(duplicate_count, 1);
        let rows = sqlx::query("SELECT id FROM wellness_check").fetch_all(&pool).await.unwrap();
        assert_eq!(rows.len(), 1);
        let id: i64 = rows[0].try_get("id").unwrap();
        assert_eq!(id, 1, "a tie favors the existing row rather than delete+reinsert");
    }

    #[tokio::test]
    async fn task_list_merge_preserves_both_existing_and_incoming_lines() {
        let pool = test_pool().await;

        sqlx::query(
            "INSERT INTO daily_task_list (date, content, updated_at)
             VALUES ('2026-01-01', 'Write report\nCall dentist', '2026-01-01T08:00:00.000Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let rows: Vec<(&str, &str, &str)> = vec![("2026-01-01", "Call dentist\nBuy groceries", "2026-01-01T09:00:00.000Z")];

        let mut tx = pool.begin().await.unwrap();
        merge_import_day_rows(&mut tx, &cipher(), "daily_task_list", &rows, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        let content = read_decrypted(&pool, "SELECT content FROM daily_task_list WHERE date = '2026-01-01'").await;
        let updated_at: String =
            sqlx::query_scalar("SELECT updated_at FROM daily_task_list WHERE date = '2026-01-01'")
                .fetch_one(&pool)
                .await
                .unwrap();
        // Existing lines kept in place; "Call dentist" (case-sensitively
        // identical, already present) isn't duplicated; the genuinely new
        // "Buy groceries" is appended.
        assert_eq!(content, "Write report\nCall dentist\nBuy groceries");
        assert_eq!(updated_at, "2026-01-01T09:00:00.000Z");
    }

    #[tokio::test]
    async fn task_list_merge_is_case_insensitive_and_no_op_when_fully_covered() {
        let pool = test_pool().await;

        sqlx::query(
            "INSERT INTO not_to_do_list (date, content, updated_at)
             VALUES ('2026-01-01', 'Check email before 10am', '2026-01-01T08:00:00.000Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let rows: Vec<(&str, &str, &str)> = vec![("2026-01-01", "check email before 10am", "2026-01-01T09:00:00.000Z")];

        let mut tx = pool.begin().await.unwrap();
        merge_import_day_rows(&mut tx, &cipher(), "not_to_do_list", &rows, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        let content = read_decrypted(&pool, "SELECT content FROM not_to_do_list WHERE date = '2026-01-01'").await;
        assert_eq!(content, "Check email before 10am", "the case-insensitively-identical incoming line adds nothing");
    }

    #[tokio::test]
    async fn task_list_no_existing_day_is_a_plain_insert() {
        let pool = test_pool().await;

        let rows: Vec<(&str, &str, &str)> = vec![("2026-03-01", "Plan trip", "2026-03-01T08:00:00.000Z")];

        let mut tx = pool.begin().await.unwrap();
        merge_import_day_rows(&mut tx, &cipher(), "daily_task_list", &rows, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        let content = read_decrypted(&pool, "SELECT content FROM daily_task_list WHERE date = '2026-03-01'").await;
        assert_eq!(content, "Plan trip");
    }

    #[tokio::test]
    async fn task_list_replace_mode_overwrites_instead_of_merging() {
        let pool = test_pool().await;

        sqlx::query(
            "INSERT INTO daily_task_list (date, content, updated_at)
             VALUES ('2026-01-01', 'Old task', '2026-01-01T08:00:00.000Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Replace mode wipes the table before this runs in the real
        // import_data flow -- simulated here directly since this test only
        // exercises merge_import_day_rows in isolation.
        sqlx::query("DELETE FROM daily_task_list").execute(&pool).await.unwrap();

        let rows: Vec<(&str, &str, &str)> = vec![("2026-01-01", "New task", "2026-01-01T09:00:00.000Z")];

        let mut tx = pool.begin().await.unwrap();
        merge_import_day_rows(&mut tx, &cipher(), "daily_task_list", &rows, ImportMode::Replace).await.unwrap();
        tx.commit().await.unwrap();

        let content = read_decrypted(&pool, "SELECT content FROM daily_task_list WHERE date = '2026-01-01'").await;
        assert_eq!(content, "New task");
    }

    // --- import_bulk_edit_presets: last-write-wins by updated_at ---------

    fn preset_row(id: &str, name: &str, start: &str, end: &str, text: &str, updated_at: &str) -> ImportBulkEditPresetRow {
        ImportBulkEditPresetRow {
            id: id.to_string(),
            name: name.to_string(),
            start_time: start.to_string(),
            end_time: end.to_string(),
            text: text.to_string(),
            created_at: updated_at.to_string(),
            updated_at: updated_at.to_string(),
        }
    }

    #[tokio::test]
    async fn preset_inserted_fresh_when_absent() {
        let pool = test_pool().await;

        let rows = vec![preset_row("p1", "Sleep", "00:00", "06:00", "Sleeping", "2026-01-01T00:00:00.000Z")];
        let mut tx = pool.begin().await.unwrap();
        let stale = import_bulk_edit_presets(&mut tx, &cipher(), &rows, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(stale, 0);
        let name: String = sqlx::query_scalar("SELECT name FROM bulk_edit_preset WHERE id = 'p1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(name, "Sleep");
        let text = read_decrypted(&pool, "SELECT text FROM bulk_edit_preset WHERE id = 'p1'").await;
        assert_eq!(text, "Sleeping");
    }

    #[tokio::test]
    async fn preset_newer_incoming_overwrites_existing() {
        let pool = test_pool().await;
        let existing_text = cipher().encrypt("Sleeping").await.unwrap();
        sqlx::query(
            "INSERT INTO bulk_edit_preset (id, name, start_time, end_time, text, created_at, updated_at)
             VALUES ('p1', 'Sleep', '00:00', '06:00', ?, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(&existing_text)
        .execute(&pool)
        .await
        .unwrap();

        let rows =
            vec![preset_row("p1", "Sleep (renamed)", "00:00", "07:00", "Sleeping in", "2026-01-02T00:00:00.000Z")];
        let mut tx = pool.begin().await.unwrap();
        let stale = import_bulk_edit_presets(&mut tx, &cipher(), &rows, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(stale, 0);
        let name: String = sqlx::query_scalar("SELECT name FROM bulk_edit_preset WHERE id = 'p1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(name, "Sleep (renamed)");
        let text = read_decrypted(&pool, "SELECT text FROM bulk_edit_preset WHERE id = 'p1'").await;
        assert_eq!(text, "Sleeping in");
    }

    #[tokio::test]
    async fn preset_older_incoming_is_skipped_as_stale() {
        let pool = test_pool().await;
        let existing_text = cipher().encrypt("Sleeping").await.unwrap();
        sqlx::query(
            "INSERT INTO bulk_edit_preset (id, name, start_time, end_time, text, created_at, updated_at)
             VALUES ('p1', 'Sleep', '00:00', '06:00', ?, '2026-01-02T00:00:00.000Z', '2026-01-02T00:00:00.000Z')",
        )
        .bind(&existing_text)
        .execute(&pool)
        .await
        .unwrap();

        // Older updated_at than what's already stored.
        let rows = vec![preset_row("p1", "Stale name", "00:00", "05:00", "Stale text", "2026-01-01T00:00:00.000Z")];
        let mut tx = pool.begin().await.unwrap();
        let stale = import_bulk_edit_presets(&mut tx, &cipher(), &rows, ImportMode::Merge).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(stale, 1);
        let name: String = sqlx::query_scalar("SELECT name FROM bulk_edit_preset WHERE id = 'p1'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(name, "Sleep", "the newer existing row must survive untouched");
    }

    #[tokio::test]
    async fn preset_replace_mode_always_inserts_fresh() {
        let pool = test_pool().await;

        // Replace mode wipes the table before this runs in the real
        // import_data flow -- the table starts empty here since test_pool()
        // never seeds it.
        let rows = vec![preset_row("p1", "Lunch", "13:00", "14:00", "Lunch break", "2026-01-01T00:00:00.000Z")];
        let mut tx = pool.begin().await.unwrap();
        let stale = import_bulk_edit_presets(&mut tx, &cipher(), &rows, ImportMode::Replace).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(stale, 0);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM bulk_edit_preset").fetch_one(&pool).await.unwrap();
        assert_eq!(count, 1);
    }

    // --- Habits ------------------------------------------------------------

    #[test]
    fn lww_decision_rules() {
        let old = "2026-01-01T00:00:00.000Z";
        let new = "2026-01-02T00:00:00.000Z";
        assert_eq!(lww_decision(None, false, old), LwwDecision::Insert);
        assert_eq!(lww_decision(None, true, old), LwwDecision::Insert, "tombstones keep travelling");
        assert_eq!(lww_decision(Some((false, old)), false, new), LwwDecision::Overwrite);
        assert_eq!(lww_decision(Some((false, new)), false, old), LwwDecision::Skip);
        assert_eq!(lww_decision(Some((false, old)), false, old), LwwDecision::Skip, "ties keep the stored row");
        assert_eq!(lww_decision(Some((false, new)), true, old), LwwDecision::Overwrite, "a delete beats a newer edit");
        assert_eq!(lww_decision(Some((true, old)), false, new), LwwDecision::Skip, "deletes are final");
        // Same instants written with different offsets compare as instants, not text.
        assert_eq!(
            lww_decision(Some((false, "2026-01-01T10:25:00Z")), false, "2026-01-01T12:26:00+02:00"),
            LwwDecision::Overwrite
        );
    }

    fn habit_row(id: &str, name: &str, updated_at: &str, deleted: bool) -> ImportHabitRow {
        ImportHabitRow {
            id: id.into(),
            name: if deleted { String::new() } else { name.into() },
            emoji: String::new(),
            color: "rose".into(),
            target_days: "28".into(),
            sort_order: 0,
            archived: false,
            deleted,
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: updated_at.into(),
        }
    }

    fn log_row(id: &str, habit_id: &str, date: &str, updated_at: &str) -> ImportHabitLogRow {
        ImportHabitLogRow {
            id: id.into(),
            habit_id: habit_id.into(),
            log_date: date.into(),
            log_time: "08:00".into(),
            note: "note".into(),
            deleted: false,
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: updated_at.into(),
        }
    }

    async fn run_habit_import(
        pool: &sqlx::SqlitePool,
        habits: &[ImportHabitRow],
        logs: &[ImportHabitLogRow],
        mode: ImportMode,
    ) -> usize {
        let mut tx = pool.begin().await.unwrap();
        let stale = import_habit_data(&mut tx, &cipher(), habits, logs, mode).await.unwrap();
        tx.commit().await.unwrap();
        stale
    }

    async fn habit_name(pool: &sqlx::SqlitePool, id: &str) -> (String, i64) {
        let (name, deleted): (String, i64) = sqlx::query_as("SELECT name, deleted FROM habit WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        (cipher().decrypt(&name).await.unwrap(), deleted)
    }

    #[tokio::test]
    async fn habit_import_encrypts_and_merges_last_write_wins() {
        let pool = test_pool().await;
        run_habit_import(&pool, &[habit_row("h1", "Periods", "2026-01-02T00:00:00.000Z", false)], &[], ImportMode::Merge)
            .await;

        let raw: (String, String, String) =
            sqlx::query_as("SELECT name, target_days, updated_at FROM habit WHERE id = 'h1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(raw.0.starts_with("enc1:") && raw.1.starts_with("enc1:") && raw.2.starts_with("enc1:"));

        let stale = run_habit_import(
            &pool,
            &[habit_row("h1", "Older name", "2026-01-01T00:00:00.000Z", false)],
            &[],
            ImportMode::Merge,
        )
        .await;
        assert_eq!(stale, 1);
        assert_eq!(habit_name(&pool, "h1").await, ("Periods".to_string(), 0));

        run_habit_import(&pool, &[habit_row("h1", "Cycle", "2026-01-03T00:00:00.000Z", false)], &[], ImportMode::Merge)
            .await;
        assert_eq!(habit_name(&pool, "h1").await, ("Cycle".to_string(), 0));
    }

    #[tokio::test]
    async fn habit_tombstone_wins_and_cascades_to_logs() {
        let pool = test_pool().await;
        run_habit_import(
            &pool,
            &[habit_row("h1", "Periods", "2026-01-05T00:00:00.000Z", false)],
            &[log_row("l1", "h1", "2026-01-04", "2026-01-05T00:00:00.000Z")],
            ImportMode::Merge,
        )
        .await;

        // An older-stamped tombstone still wins over the newer live row.
        run_habit_import(&pool, &[habit_row("h1", "", "2026-01-01T00:00:00.000Z", true)], &[], ImportMode::Merge).await;
        assert_eq!(habit_name(&pool, "h1").await, (String::new(), 1));

        let (deleted, date, note): (i64, String, String) =
            sqlx::query_as("SELECT deleted, log_date, note FROM habit_log WHERE id = 'l1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            (deleted, date.as_str(), note.as_str()),
            (1, "", ""),
            "a deleted habit's logs are tombstoned with their content gone"
        );

        // A later live copy can't resurrect either of them.
        let stale = run_habit_import(
            &pool,
            &[habit_row("h1", "Periods", "2027-01-01T00:00:00.000Z", false)],
            &[log_row("l1", "h1", "2026-01-04", "2027-01-01T00:00:00.000Z")],
            ImportMode::Merge,
        )
        .await;
        assert_eq!(stale, 2);
        assert_eq!(habit_name(&pool, "h1").await, (String::new(), 1));
    }

    #[tokio::test]
    async fn habit_import_is_idempotent_and_folds_duplicate_ids() {
        let pool = test_pool().await;
        let logs = vec![
            log_row("l1", "h1", "2026-01-04", "2026-01-05T00:00:00.000Z"),
            log_row("l1", "h1", "2026-01-06", "2026-01-07T00:00:00.000Z"),
        ];
        let habits = vec![habit_row("h1", "Hair wash", "2026-01-05T00:00:00.000Z", false)];
        run_habit_import(&pool, &habits, &logs, ImportMode::Merge).await;
        run_habit_import(&pool, &habits, &logs, ImportMode::Merge).await;

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM habit_log").fetch_one(&pool).await.unwrap();
        assert_eq!(count, 1);
        let date: String =
            sqlx::query_scalar("SELECT log_date FROM habit_log WHERE id = 'l1'").fetch_one(&pool).await.unwrap();
        assert_eq!(cipher().decrypt(&date).await.unwrap(), "2026-01-06", "the newer duplicate wins");
    }

    #[tokio::test]
    async fn habit_replace_mode_inserts_fresh() {
        let pool = test_pool().await;
        let stale = run_habit_import(
            &pool,
            &[habit_row("h1", "Meds", "2026-01-05T00:00:00.000Z", false)],
            &[log_row("l1", "h1", "2026-01-04", "2026-01-05T00:00:00.000Z")],
            ImportMode::Replace,
        )
        .await;
        assert_eq!(stale, 0);
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM habit_log WHERE deleted = 0").fetch_one(&pool).await.unwrap();
        assert_eq!(count, 1);
    }
}
