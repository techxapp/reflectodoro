use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::TimeZone;
use serde_json::Value;
use tauri::{AppHandle, Emitter, State};
#[cfg(mobile)]
use tauri::Manager;
#[cfg(desktop)]
use tauri_plugin_autostart::ManagerExt;

use crate::breakit;
use crate::crypto;
use crate::overlay;
use crate::screen_time;
use crate::state::{AppState, OverlayState};
use crate::{
    apply_pomodoro_enabled, BREAK_NOTIFICATION_PERSISTENT_ENABLED, FORCE_CLOSE_SHORTCUT_ENABLED,
    HIDE_OVERLAY_ON_CALL_ENABLED,
    LAST_MEDIA_TOGGLE_AT, MACOS_HIDE_MENU_BAR_DOCK_ENABLED, MACOS_MEDIA_KEY_FALLBACK_ENABLED,
    MEDIA_PAUSE_ON_BREAK_ENABLED, OVERLAY_AUTO_CLOSE_MINUTES, POMODORO_ENABLED,
    POMODORO_SNOOZE_MINUTES, POMODORO_SNOOZE_UNTIL_MS, SCREEN_TIME_TRACKING_ENABLED,
    SNOOZE_MAX_MINUTES, SNOOZE_MIN_MINUTES,
};

#[tauri::command]
pub fn get_overlay_state(state: State<AppState>) -> OverlayState {
    state.overlay.lock().unwrap().clone()
}

#[tauri::command]
pub fn is_dev_mode(state: State<AppState>) -> bool {
    state.dev_mode
}

/// Lets the frontend render OS-appropriate shortcut text (e.g. the force-close
/// kill switch is Ctrl+Alt+Shift+F12 on Windows but Cmd+Option+Shift+F12 on
/// macOS -- see setup_dev_kill_switch in lib.rs).
#[tauri::command]
pub fn current_os() -> &'static str {
    std::env::consts::OS
}

/// The frontend's half of encryption at rest (see crypto.rs): db.ts encrypts
/// every value it's about to write to `reflection.text`/
/// `daily_task_list.content`/`not_to_do_list.content` and decrypts every one
/// it reads back, keeping all key material and cipher work in Rust (and, on
/// Android, inside the Keystore) rather than exposing either to the webview.
///
/// Batched rather than one value per call because the read side is inherently
/// list-shaped -- a day's Entries view decrypts up to 48 rows, and an export
/// decrypts the entire history -- and each `invoke` is its own IPC round trip.
/// Resolving the cipher once per batch also means one credential-store lookup
/// (a D-Bus round trip on Linux) instead of one per row.
#[tauri::command]
pub async fn encrypt_fields(app: AppHandle, values: Vec<String>) -> Result<Vec<String>, String> {
    if values.is_empty() {
        return Ok(Vec::new());
    }
    crypto::FieldCipher::resolve(&app).await?.encrypt_many(&values).await
}

/// Counterpart to `encrypt_fields`. Values without the `enc1:` marker come
/// back untouched, so a database the one-time migration hasn't finished (or
/// hasn't started) still reads correctly -- see crypto.rs.
#[tauri::command]
pub async fn decrypt_fields(app: AppHandle, values: Vec<String>) -> Result<Vec<String>, String> {
    if values.is_empty() {
        return Ok(Vec::new());
    }
    crypto::FieldCipher::resolve(&app).await?.decrypt_many(&values).await
}

/// The frontend's half of `screen_time_session.app_id_hash` (see crypto.rs's
/// "Encryption at rest" / `FieldCipher::blind_index_many`): db.ts calls this
/// alongside `encrypt_fields` whenever it writes or imports a session, and
/// uses the result to `GROUP BY`/dedupe in SQL instead of the ciphertext
/// `app_id` column, which never repeats for the same plaintext. Deterministic
/// by design (unlike `encrypt_fields`) -- that's the whole point of a blind
/// index -- so, unlike encryption, calling this twice on the same value is
/// expected to return the same hash both times.
#[tauri::command]
pub async fn hash_app_ids(app: AppHandle, values: Vec<String>) -> Result<Vec<String>, String> {
    if values.is_empty() {
        return Ok(Vec::new());
    }
    crypto::FieldCipher::resolve(&app).await?.blind_index_many(&values).await
}

/// Pushes the breakit challenge length/charset (loaded by the frontend from
/// app_setting) into Rust state. Called once on app boot and again whenever
/// Settings saves, so SQLite stays the source of truth while the scheduler
/// still has a fast in-memory copy to use when it spawns a fresh overlay.
#[tauri::command]
pub fn sync_breakit_config(
    app: AppHandle,
    state: State<AppState>,
    length: u32,
    include_special: bool,
    max_per_day: u32,
) {
    let (len, include_special, max_per_day, shape_changed) = {
        let mut cfg = state.breakit_config.lock().unwrap();
        let new_len = length.clamp(4, 64);
        // Only length/charset decide what a challenge looks like. When they
        // already match (run_scheduler now loads them from the DB before the
        // first break -- load_saved_breakit_config), the challenge on screen
        // is already right, and replacing it would just change the code under
        // a user who may have started typing it.
        let shape_changed = cfg.length != new_len || cfg.include_special != include_special;
        cfg.length = new_len;
        cfg.include_special = include_special;
        cfg.max_per_day = max_per_day.max(1);
        (cfg.length, cfg.include_special, cfg.max_per_day, shape_changed)
    };
    log::info!("sync_breakit_config: length={len} include_special={include_special} max_per_day={max_per_day}");

    // Cold-start config race (see run_scheduler's Break arm, lib.rs): this
    // sync can still land after a break has already opened and shown a
    // challenge generated from the pre-sync default -- run_scheduler's own
    // post-warmup regeneration narrows that window but can't close it
    // outright (confirmed live: a real device's frontend boot took ~7.5s,
    // past the 6s warmup). Rather than widen that window further, correct
    // any already-open, not-yet-solved overlay in place the moment the real
    // config finally arrives, however late. Lock ordering: `breakit_config`
    // above is already released before `overlay` is taken below -- never
    // nest them the other way, since run_scheduler nests overlay-then-
    // breakit_config (opened_for/generate_breakit_challenge) and holding
    // both at once in opposite orders across two threads is a deadlock.
    let corrected = {
        let mut overlay = state.overlay.lock().unwrap();
        if shape_changed && overlay.open && !overlay.breakit_matched {
            overlay.breakit_challenge = breakit::generate_challenge(len, include_special);
            true
        } else {
            false
        }
    };
    if corrected {
        log::info!("sync_breakit_config: corrected already-open overlay's challenge");
        overlay::emit_state(&app);
    }
}

#[tauri::command]
pub fn mark_reflection_entered(app: AppHandle, state: State<AppState>) -> OverlayState {
    {
        let mut overlay = state.overlay.lock().unwrap();
        overlay.reflection_entered = true;
    }
    overlay::try_close_if_unlocked(&app);
    state.overlay.lock().unwrap().clone()
}

/// How many consecutive `report_reflection_save_failure` calls (for this one
/// overlay occurrence) it takes before `close_after_save_failure` actually
/// closes the overlay.
const SAVE_FAILURE_ESCAPE_THRESHOLD: u32 = 2;

/// Called by the overlay page each time its own reflection-save attempt
/// (saveReflection, or the follow-up mark_reflection_entered invoke) rejects
/// -- i.e. the DB genuinely won't accept the write. Returns the new count so
/// the frontend knows when to reveal `close_after_save_failure`'s escape
/// hatch, without the frontend itself being the one deciding when that
/// threshold is met -- see `OverlayState::save_failure_count`'s doc comment
/// for why that server-side counter matters. A no-op (returns 0) if the
/// overlay isn't even open -- nothing to report a failure against.
#[tauri::command]
pub fn report_reflection_save_failure(state: State<AppState>) -> u32 {
    let mut overlay = state.overlay.lock().unwrap();
    if !overlay.open {
        return 0;
    }
    overlay.save_failure_count += 1;
    overlay.save_failure_count
}

/// Last-resort escape from the break overlay when the reflection genuinely
/// can't be saved (a locked or full DB, most concretely) -- gated on at
/// least `SAVE_FAILURE_ESCAPE_THRESHOLD` reported failures for *this*
/// occurrence (see `report_reflection_save_failure`), not callable outright:
/// a break the user simply doesn't want to do can't be talked out of by
/// invoking this once, only by first hitting real, repeated save failures.
/// Bypasses the unlock formula the same way the F12 kill switch and dev
/// force-close already do -- no reflection is recorded for this slot, so no
/// wellness check-in opens either (see `close_overlay`).
#[tauri::command]
pub fn close_after_save_failure(app: AppHandle, state: State<AppState>) -> Result<(), String> {
    let count = state.overlay.lock().unwrap().save_failure_count;
    if count < SAVE_FAILURE_ESCAPE_THRESHOLD {
        return Err(format!(
            "not enough reported save failures yet ({count}/{SAVE_FAILURE_ESCAPE_THRESHOLD})"
        ));
    }
    overlay::close_overlay(&app);
    Ok(())
}

/// "Skip" on the encryption-key prompt shown over the break screen
/// (KeyUnlockModal.svelte): closes the break without a reflection, because
/// none can be saved while the key is locked. Gated server-side on the key
/// actually being locked (key_store::is_locked), so this is never a general
/// break skip -- once the key is unlocked the normal unlock formula applies
/// again. Chosen by the user over "wait out the break first"; the accepted
/// cost is that someone who never unlocks can skip every break this way.
/// Same effect as `close_after_save_failure`: nothing recorded for the slot,
/// so no wellness check-in opens.
#[tauri::command]
pub fn close_overlay_key_locked(app: AppHandle, state: State<AppState>) -> Result<(), String> {
    if !crate::key_store::is_locked() {
        return Err("the encryption key isn't locked".into());
    }
    if !state.overlay.lock().unwrap().open {
        return Ok(());
    }
    log::info!("overlay: closed via Skip on the locked-key prompt (no reflection recorded)");
    overlay::close_overlay(&app);
    Ok(())
}

/// Server-side choke point for the breakit early-exit, shared by both
/// desktop (invoked directly from overlay/+page.svelte) and Android
/// (native_overlay.rs's BreakitAttempt event, which has no other path into
/// Rust) -- enforcing the daily quota here covers both platforms from one
/// place rather than duplicating the check per-platform. Async because it
/// needs to read/write `breakit_daily_use` (see breakit::uses_today /
/// increment_daily_use) via a direct DB connection.
#[tauri::command]
pub async fn breakit_attempt(app: AppHandle, state: State<'_, AppState>, input: String) -> Result<OverlayState, String> {
    let matches = {
        let overlay = state.overlay.lock().unwrap();
        overlay.open && !overlay.breakit_matched && input == overlay.breakit_challenge
    };

    if matches {
        let max_per_day = state.breakit_config.lock().unwrap().max_per_day;
        let used = breakit::uses_today(&app).await.unwrap_or(0);
        if used < max_per_day {
            breakit::increment_daily_use(&app).await.ok();
            let mut overlay = state.overlay.lock().unwrap();
            // Re-check open/breakit_matched -- the overlay could have closed
            // or already been matched by a concurrent call while the DB
            // round-trip above was in flight.
            if overlay.open && !overlay.breakit_matched {
                overlay.breakit_matched = true;
            }
        } else {
            let mut overlay = state.overlay.lock().unwrap();
            if overlay.open {
                overlay.breakit_limit_reached = true;
            }
        }
    }

    overlay::try_close_if_unlocked(&app);
    Ok(state.overlay.lock().unwrap().clone())
}

#[tauri::command]
pub fn get_enabled() -> bool {
    POMODORO_ENABLED.load(Ordering::SeqCst)
}

#[tauri::command]
pub fn set_enabled(app: AppHandle, enabled: bool) {
    apply_pomodoro_enabled(&app, enabled);
}

/// Reads `app_setting.pomodoro_mode` directly (used by `run_scheduler` before
/// the frontend has synced). A missing row or unknown value means Normal.
pub(crate) async fn load_saved_pomodoro_mode(app: &AppHandle) -> Result<crate::grid::Mode, String> {
    let pool = crate::db::open_direct_pool(app).await?;
    let value = sqlx::query_scalar::<_, String>("SELECT value FROM app_setting WHERE key = 'pomodoro_mode'")
        .fetch_optional(&pool)
        .await
        .map_err(|e| format!("failed to read pomodoro_mode: {e}"))?;
    Ok(value.map(|v| crate::grid::Mode::parse(&v)).unwrap_or_default())
}

/// Reads the saved breakit settings straight from `app_setting` into
/// `AppState.breakit_config`, for `run_scheduler` to call before its first
/// iteration -- the same cold-start reason as `load_saved_pomodoro_mode`.
/// Without it, a break opened by a cold process start (Android's alarm
/// recovery) showed a challenge built from the hardcoded default until the
/// frontend's `sync_breakit_config` arrived and swapped it for a different one.
/// Missing or unparseable rows keep whatever is already in state. Same clamps
/// as `sync_breakit_config`.
pub(crate) async fn load_saved_breakit_config(app: &AppHandle) -> Result<(), String> {
    let pool = crate::db::open_direct_pool(app).await?;
    let rows = sqlx::query_as::<_, (String, String)>(
        "SELECT key, value FROM app_setting WHERE key IN ('breakit_length', 'breakit_include_special', 'breakit_max_per_day')",
    )
    .fetch_all(&pool)
    .await
    .map_err(|e| format!("failed to read breakit settings: {e}"))?;
    use tauri::Manager as _;
    let state = app.state::<AppState>();
    let mut cfg = state.breakit_config.lock().unwrap();
    for (key, value) in rows {
        match key.as_str() {
            "breakit_length" => {
                if let Ok(n) = value.trim().parse::<u32>() {
                    cfg.length = n.clamp(4, 64);
                }
            }
            "breakit_include_special" => cfg.include_special = value.trim() == "true",
            "breakit_max_per_day" => {
                if let Ok(n) = value.trim().parse::<u32>() {
                    cfg.max_per_day = n.max(1);
                }
            }
            _ => {}
        }
    }
    log::info!(
        "load_saved_breakit_config: length={} include_special={} max_per_day={}",
        cfg.length,
        cfg.include_special,
        cfg.max_per_day
    );
    Ok(())
}

#[tauri::command]
pub fn get_pomodoro_mode() -> &'static str {
    crate::current_mode().as_str()
}

/// Sets the schedule mode ("normal" / "concentration"); the frontend also
/// persists it to `app_setting.pomodoro_mode`. Wakes the scheduler so the new
/// grid applies immediately.
#[tauri::command]
pub fn set_pomodoro_mode(app: AppHandle, mode: String) -> &'static str {
    let parsed = crate::grid::Mode::parse(&mode);
    crate::store_mode(parsed);
    crate::MODE_CHANGED.notify_one();
    // iOS's scheduler sleeps on its own notify, not MODE_CHANGED, and has
    // already handed the old grid's break times to the OS as notifications --
    // so it has to re-push them now rather than at the next poll.
    #[cfg(target_os = "ios")]
    crate::ios_schedule::wake();
    #[cfg(target_os = "android")]
    {
        let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
        if let Err(e) = bridge.persist_pomodoro_mode(parsed.as_str()) {
            log::error!("failed to persist pomodoro mode preference: {e:?}");
        }
    }
    let _ = app.emit("pomodoro://mode-changed", parsed.as_str());
    parsed.as_str()
}

/// A pending "snooze" (Pomodoro mode temporarily paused from the main
/// window's dropdown, auto-resuming on its own -- see `snooze_pomodoro`).
/// Snake_case fields, no camelCase rename: matches `OverlayState`'s existing
/// convention, read directly (e.g. `current_slot_start`) on the frontend.
#[derive(Clone, serde::Serialize)]
pub struct SnoozeInfo {
    pub resume_at: String,
    pub minutes: u32,
}

/// Pauses Pomodoro mode for `minutes` (clamped to `[SNOOZE_MIN_MINUTES,
/// SNOOZE_MAX_MINUTES]`), auto-resuming on its own once that time passes --
/// see `run_scheduler`'s wall-clock poll of `POMODORO_SNOOZE_UNTIL_MS` in
/// lib.rs for why this is a poll rather than a timer. Returns the resolved
/// `SnoozeInfo` so the caller doesn't have to race the
/// `pomodoro://snooze-changed` event for its own same-window update (see
/// best_practices.md on preferring command return values).
///
/// Android-specific and load-bearing: unlike a permanent Off
/// (`apply_pomodoro_enabled`), this deliberately never calls
/// `stop_foreground_service` -- stopping it is what lets Android reclaim
/// (kill) the process while backgrounded, which would leave nothing running
/// to notice the snooze expiring. It also persists the boot-recovery
/// preference as `true`, not `false`: the durable preference stays "on"
/// through a snooze, and only a real permanent Off should persist `false`.
/// Also persists the resume-at timestamp itself (`persist_pomodoro_snooze_until`)
/// so a process killed while backgrounded (some OEM skins kill a
/// foreground-service process outright on a Recent-Apps swipe) picks the
/// pause back up on relaunch via `setup()`'s restore step, instead of
/// silently resetting to enabled. Known accepted limitation: nothing
/// proactively flips things back if the process is never relaunched before
/// the resume time passes -- it's corrected lazily, next process start (see
/// docs/dev/android.md's Android section).
#[tauri::command]
pub fn snooze_pomodoro(app: AppHandle, minutes: u32) -> SnoozeInfo {
    let minutes = minutes.clamp(SNOOZE_MIN_MINUTES, SNOOZE_MAX_MINUTES);
    let resume_at = chrono::Local::now() + chrono::Duration::minutes(minutes as i64);
    arm_snooze(&app, resume_at)
}

/// Arms a pause that auto-resumes at `resume_at`, shared by
/// `snooze_pomodoro` (the user picking a duration from the main window's
/// dropdown) and by `run_scheduler`'s night-pause trigger (the scheduler
/// arming one for the user at the start of their configured overnight
/// window -- see docs/dev/android.md's "Android" / Night pause). Night pause
/// deliberately reuses this whole mechanism rather than having its own:
/// the wall-clock auto-resume poll, the main window's dropdown/"Resumes at"
/// hint, the Android SharedPreferences persistence, and `.setup()`'s
/// cold-start restore then all apply to it with no extra code.
///
/// `resume_at` is an absolute instant rather than a duration because night
/// pause's is a wall-clock target (the window's end); `SnoozeInfo.minutes`
/// is derived from it purely for display. Note `snooze_pomodoro`'s
/// `[SNOOZE_MIN_MINUTES, SNOOZE_MAX_MINUTES]` clamp stays on the user-facing
/// command only -- a night-pause window can legitimately be far longer than
/// any dropdown option.
pub(crate) fn arm_snooze(app: &AppHandle, resume_at: chrono::DateTime<chrono::Local>) -> SnoozeInfo {
    let minutes = (resume_at - chrono::Local::now()).num_minutes().max(0) as u32;
    let resume_at_iso = resume_at.to_rfc3339();

    POMODORO_ENABLED.store(false, Ordering::SeqCst);
    POMODORO_SNOOZE_UNTIL_MS.store(resume_at.timestamp_millis(), Ordering::SeqCst);
    POMODORO_SNOOZE_MINUTES.store(minutes, Ordering::SeqCst);

    let info = SnoozeInfo {
        resume_at: resume_at_iso,
        minutes,
    };
    log::info!("arm_snooze: pausing for {minutes} min, resuming at {}", info.resume_at);

    let _ = app.emit("pomodoro://enabled-changed", false);
    let _ = app.emit("pomodoro://snooze-changed", Some(info.clone()));

    #[cfg(target_os = "android")]
    {
        let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
        if let Err(e) = bridge.start_foreground_service() {
            log::error!("failed to (re)start Android foreground service for snooze: {e:?}");
        }
        if let Err(e) = bridge.persist_pomodoro_enabled(true) {
            log::error!("failed to persist pomodoro-enabled preference during snooze: {e:?}");
        }
        if let Err(e) = bridge.persist_pomodoro_snooze_until(resume_at.timestamp_millis(), minutes) {
            log::error!("failed to persist snooze-until: {e:?}");
        }
    }

    // Same shape as Android's: the durable preference stays "on" through a
    // transient pause, and the resume time survives the process being killed.
    #[cfg(target_os = "ios")]
    {
        let bridge = app.state::<crate::ios_bridge::IosBridge<tauri::Wry>>();
        if let Err(e) = bridge.persist_pomodoro_enabled(true) {
            log::error!("failed to persist pomodoro-enabled preference during snooze: {e:?}");
        }
        if let Err(e) = bridge.persist_pomodoro_snooze_until(resume_at.timestamp_millis(), minutes) {
            log::error!("failed to persist snooze-until: {e:?}");
        }
        crate::ios_schedule::wake();
    }

    info
}

/// Read by the main window on boot to restore a snooze already in progress
/// (e.g. after a page reload) -- see `snooze_pomodoro`.
#[tauri::command]
pub fn get_snooze_until() -> Option<SnoozeInfo> {
    let until_ms = POMODORO_SNOOZE_UNTIL_MS.load(Ordering::SeqCst);
    if until_ms == 0 {
        return None;
    }
    let resume_at = chrono::Local.timestamp_millis_opt(until_ms).single()?;
    Some(SnoozeInfo {
        resume_at: resume_at.to_rfc3339(),
        minutes: POMODORO_SNOOZE_MINUTES.load(Ordering::SeqCst),
    })
}

/// Mobile only (`+layout.svelte`): returns the slot of a check-in that was
/// requested but not yet routed to, and clears the pending flag so only one
/// caller (the `checkin://slot` listener or a resume/focus re-check) navigates.
/// Desktop never calls this -- its check-in is a separate window Rust shows.
#[tauri::command]
pub fn take_pending_checkin(state: State<AppState>) -> Option<String> {
    let mut pending = state.checkin_pending.lock().unwrap();
    if !*pending {
        return None;
    }
    *pending = false;
    let slot = state.checkin_slot.lock().unwrap().clone();
    log::info!("take_pending_checkin -> {slot:?}");
    slot
}

/// Read by the check-in window on mount to learn which slot triggered it.
#[tauri::command]
pub fn get_checkin_slot(state: State<AppState>) -> Option<String> {
    let slot = state.checkin_slot.lock().unwrap().clone();
    log::info!("get_checkin_slot -> {slot:?}");
    slot
}

/// Rejects anything without a `.json` extension. The path is only ever
/// expected to come from the export/import dialog pickers, which already
/// filter to JSON -- this is a second, server-side check so these two
/// commands can't be repurposed into a generic "read/write any file the
/// process can touch" primitive by whatever calls `invoke` directly (a
/// future `{@html}`/`innerHTML` mistake, most concretely -- see these
/// commands' own doc comment for why that combination matters here).
fn require_json_extension(path: &str) -> Result<(), String> {
    let has_json_ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    if has_json_ext {
        Ok(())
    } else {
        Err("only .json files are supported".into())
    }
}

/// Backs the Settings "Data" export/import feature. Plain `std::fs` rather
/// than tauri-plugin-fs: app-defined commands need no capability entry at
/// all, sidestepping that plugin's path-scope config entirely (the same
/// class of silent-permission trap already hit twice with sql/window
/// capabilities -- see docs/dev/gotchas.md). The path always comes from the native
/// dialog picker, not arbitrary user text input -- but that's a frontend
/// convention, not something enforced here structurally, and this
/// deliberately sidesteps tauri-plugin-fs's own path scoping. Combined with
/// this app's null CSP and `sql:allow-execute`, an unscoped file read/write
/// would turn any future script-injection bug into read-any-file-plus-
/// arbitrary-SQL; the `.json`-extension check above is the cheap mitigation
/// available without knowing the picker's chosen directory ahead of time.
#[tauri::command]
pub fn read_text_file(path: String) -> Result<String, String> {
    require_json_extension(&path)?;
    std::fs::read_to_string(&path).map_err(|e| format!("failed to read {path}: {e}"))
}

#[tauri::command]
pub fn write_text_file(path: String, contents: String) -> Result<(), String> {
    require_json_extension(&path)?;
    std::fs::write(&path, contents).map_err(|e| format!("failed to write {path}: {e}"))
}

/// Reflects the actual OS registration state (Windows Run registry key /
/// equivalent elsewhere) -- this is the single source of truth for on/off,
/// not anything stored in app_setting. See `ensureDefaultAutostart` in
/// db.ts for why a *separate* DB flag exists to track whether the user has
/// ever made an explicit choice at all.
///
/// No Android implementation: `tauri-plugin-autostart` isn't linked on
/// mobile at all (see Cargo.toml's target-gated dependencies), so this
/// always reports/no-ops there rather than being omitted -- the frontend
/// calls these unconditionally and shouldn't need a platform check just to
/// avoid an invoke error.
#[cfg(desktop)]
#[tauri::command]
pub fn get_autostart_enabled(app: AppHandle) -> bool {
    app.autolaunch().is_enabled().unwrap_or(false)
}

#[cfg(not(desktop))]
#[tauri::command]
pub fn get_autostart_enabled(_app: AppHandle) -> bool {
    false
}

#[cfg(desktop)]
#[tauri::command]
pub fn set_autostart_enabled(app: AppHandle, enabled: bool) -> Result<(), String> {
    let auto = app.autolaunch();
    let result = if enabled { auto.enable() } else { auto.disable() };
    result.map_err(|e| e.to_string())
}

#[cfg(not(desktop))]
#[tauri::command]
pub fn set_autostart_enabled(_app: AppHandle, _enabled: bool) -> Result<(), String> {
    Err("autostart is not supported on this platform currently.".into())
}

/// Mirrors app_setting.force_close_shortcut_enabled -- loaded and pushed here
/// by the frontend on boot and on every Settings save (see
/// loadAndSyncForceCloseShortcutSetting in db.ts).
#[tauri::command]
pub fn get_force_close_shortcut_enabled() -> bool {
    FORCE_CLOSE_SHORTCUT_ENABLED.load(Ordering::SeqCst)
}

#[tauri::command]
pub fn set_force_close_shortcut_enabled(enabled: bool) {
    FORCE_CLOSE_SHORTCUT_ENABLED.store(enabled, Ordering::SeqCst);
}

/// Mirrors app_setting.overlay_auto_close_minutes -- loaded and pushed here
/// by the frontend on boot and on every Settings save (see
/// loadAndSyncOverlayAutoClose in db.ts).
#[tauri::command]
pub fn get_overlay_auto_close_minutes() -> u32 {
    OVERLAY_AUTO_CLOSE_MINUTES.load(Ordering::SeqCst)
}

/// Upper bound mirrors the one already enforced for breakit_length just above
/// this pattern (sync_breakit_config's `clamp(4, 64)`): without one, `u32::MAX`
/// minutes (~8,100 years) silently defeats the documented last-resort
/// force-close, since nothing ever waits that long. 60 (1h) is generous
/// grace for an overlay whose nominal break is 5 minutes.
#[tauri::command]
pub fn set_overlay_auto_close_minutes(minutes: u32) {
    OVERLAY_AUTO_CLOSE_MINUTES.store(minutes.clamp(1, 60), Ordering::SeqCst);
}

/// Mirrors app_setting.media_pause_on_break_enabled -- loaded and pushed here
/// by the frontend on boot and on every Settings save (see
/// loadAndSyncMediaPauseOnBreakSetting in db.ts).
#[tauri::command]
pub fn get_media_pause_on_break_enabled() -> bool {
    MEDIA_PAUSE_ON_BREAK_ENABLED.load(Ordering::SeqCst)
}

#[tauri::command]
pub fn set_media_pause_on_break_enabled(enabled: bool) {
    MEDIA_PAUSE_ON_BREAK_ENABLED.store(enabled, Ordering::SeqCst);
}

/// Mirrors app_setting.macos_hide_menu_bar_dock_enabled -- loaded and pushed
/// here by the frontend on boot and on every Settings save (see
/// loadAndSyncMacosHideMenuBarDockSetting in db.ts). This only gates menu
/// bar/Dock hiding; Space-following and the Cmd+Tab block are always on (see
/// macos_overlay.rs's module doc). Registered unconditionally (not
/// `#[cfg(target_os = "macos")]`) so the frontend can call it on any platform
/// without a per-platform invoke gate; the flag itself is simply never read
/// on non-macOS (see overlay.rs's spawn_or_update_overlay).
#[tauri::command]
pub fn get_macos_hide_menu_bar_dock_enabled() -> bool {
    MACOS_HIDE_MENU_BAR_DOCK_ENABLED.load(Ordering::SeqCst)
}

#[tauri::command]
pub fn set_macos_hide_menu_bar_dock_enabled(enabled: bool) {
    MACOS_HIDE_MENU_BAR_DOCK_ENABLED.store(enabled, Ordering::SeqCst);
}

/// Pushes the macOS media-toggle guard's persisted `app_setting.last_toggle_time`
/// (see media.rs) into Rust state, on main-window boot and after a settings import.
#[tauri::command]
pub fn sync_media_toggle_guard(last_toggle_at: Option<String>) {
    *LAST_MEDIA_TOGGLE_AT.lock().unwrap() = last_toggle_at;
}

/// Always `true` off macOS -- see media.rs's macos_impl.
#[tauri::command]
pub fn get_media_key_permission_granted() -> bool {
    crate::media::media_key_permission_granted()
}

/// Async so a TCC prompt or the `open` call can't stall the main thread.
#[tauri::command]
pub async fn request_media_key_permission() {
    crate::media::request_media_key_permission();
}

/// Mirrors app_setting.macos_media_key_fallback_enabled -- loaded and pushed
/// here by the frontend on boot and on every Settings save (see
/// loadAndSyncMacosMediaKeyFallbackSetting in db.ts). Registered
/// unconditionally (not `#[cfg(target_os = "macos")]`) so the frontend can
/// call it on any platform without a per-platform invoke gate; the flag is
/// simply never read off macOS (see media.rs).
#[tauri::command]
pub fn get_macos_media_key_fallback_enabled() -> bool {
    MACOS_MEDIA_KEY_FALLBACK_ENABLED.load(Ordering::SeqCst)
}

#[tauri::command]
pub fn set_macos_media_key_fallback_enabled(enabled: bool) {
    MACOS_MEDIA_KEY_FALLBACK_ENABLED.store(enabled, Ordering::SeqCst);
}

/// What a break would actually do to pause media right now.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaPauseStatus {
    /// "mediaremote" | "media_key" | "other" (every non-macOS platform).
    pub backend: &'static str,
    /// macOS: whether MRMediaRemoteSendCommand resolved at all.
    pub media_remote_available: bool,
    /// macOS post-event (Accessibility) access; always true elsewhere, since
    /// no other platform gates media pause on a permission.
    pub post_event_granted: bool,
}

/// Deliberately recomputed on every call rather than cached: the Settings
/// fallback toggle changes `backend` at runtime, and the main window uses this
/// to decide whether to show the Accessibility grant button at all.
#[tauri::command]
pub fn get_media_pause_status() -> MediaPauseStatus {
    MediaPauseStatus {
        backend: crate::media::pause_backend(),
        media_remote_available: crate::media::media_remote_available(),
        post_event_granted: crate::media::media_key_permission_granted(),
    }
}

/// Break-screen media controls (macOS only in practice -- everywhere else
/// these are stubs returning false, and the overlay hides the control).
///
/// Two narrow commands rather than one taking a raw command id: nothing should
/// let a webview hand an arbitrary integer to a private framework, and these
/// self-document at the call site. `true` means the command was dispatched,
/// NOT that playback actually changed -- that is unknowable (see media.rs).
#[tauri::command]
pub fn overlay_media_play() -> bool {
    crate::media::media_remote_play()
}

#[tauri::command]
pub fn overlay_media_pause() -> bool {
    crate::media::media_remote_pause()
}

/// Mirrors app_setting.screen_time_tracking_enabled -- loaded and pushed here
/// by the frontend on boot and on every Settings save (see
/// loadAndSyncScreenTimeTrackingSetting in db.ts).
#[tauri::command]
pub fn get_screen_time_tracking_enabled() -> bool {
    SCREEN_TIME_TRACKING_ENABLED.load(Ordering::SeqCst)
}

/// Switching this off closes out and flushes whatever session was in
/// progress right away (see screen_time::flush_now), rather than leaving it
/// stranded in memory until tracking is switched back on -- at which point
/// it would otherwise be recorded as one session spanning the entire
/// tracking-disabled period.
#[tauri::command]
pub fn set_screen_time_tracking_enabled(app: AppHandle, enabled: bool) {
    SCREEN_TIME_TRACKING_ENABLED.store(enabled, Ordering::SeqCst);
    if enabled {
        // Start attributing whatever is focused right now instead of waiting
        // for the next window switch.
        screen_time::resync_current_focus(&app);
    } else {
        screen_time::flush_now(&app);
    }
}

/// The app currently in focus and how long it's been focused, read straight
/// from memory -- nothing is written and no row is created. The Entries page
/// blends this into today's breakdown so the in-progress app shows a live
/// total without needing periodic DB writes (see screen_time.rs's module
/// doc). `None` when nothing is being tracked right now (tracking off, focus
/// on Reflectodoro itself, or no capture on this platform yet).
#[tauri::command]
pub fn get_current_session_snapshot() -> Option<CurrentSessionSnapshot> {
    screen_time::current_session_elapsed_ms().map(|(app_id, display_name, elapsed_ms)| {
        CurrentSessionSnapshot { app_id, display_name, elapsed_ms }
    })
}

#[derive(serde::Serialize)]
pub struct CurrentSessionSnapshot {
    pub app_id: String,
    pub display_name: String,
    pub elapsed_ms: i64,
}

/// This device's hostname, used to seed `app_setting.device_name` once on
/// first boot so screen-time rows carry which machine they came from (the
/// user can rename it in Settings afterwards). Read-only, same shape as
/// `current_os`.
///
/// Deliberately env/procfs based rather than pulling in a crate for it.
/// Returns "" where that isn't available -- an empty device name is a
/// perfectly fine state (the Entries breakdown just doesn't show a device
/// label), and the Settings field lets the user type one in.
#[cfg(desktop)]
#[tauri::command]
pub fn get_hostname() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        std::env::var("HOSTNAME").unwrap_or_default()
    }
}

/// Android has no traditional hostname -- `Settings.Global.DEVICE_NAME`
/// (falling back to `Build.MODEL`) is the closest equivalent, read via
/// `NativeBridgePlugin.kt::getDeviceName`. Previously always returned ""
/// here (no Android arm existed at all), which meant device_name stayed
/// empty forever on Android -- see p2p_sync.rs's "P2P LAN sync" section in
/// docs/dev/p2p-sync.md for where a blank device_name actually showed up (the paired
/// devices list falling back to a raw device_id).
#[cfg(target_os = "android")]
#[tauri::command]
pub fn get_hostname(app: AppHandle) -> String {
    let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
    match bridge.get_device_name() {
        Ok(v) => v.get("value").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
        Err(e) => {
            log::error!("get_hostname (Android) failed: {e:?}");
            String::new()
        }
    }
}

/// "iPhone"/"iPad": since iOS 16 the user-assigned device name needs a
/// restricted entitlement, so this is only a sensible default for Settings'
/// Device name field, which the user can rename.
#[cfg(target_os = "ios")]
#[tauri::command]
pub fn get_hostname(app: AppHandle) -> String {
    let bridge = app.state::<crate::ios_bridge::IosBridge<tauri::Wry>>();
    match bridge.get_device_name() {
        Ok(v) => v.get("name").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
        Err(e) => {
            log::error!("get_hostname (iOS) failed: {e:?}");
            String::new()
        }
    }
}

/// Whether the native break overlay (native_overlay.rs) can actually be
/// shown -- surfaced to onboarding/Settings so it only prompts for a grant
/// that's actually missing. When false, spawn_or_update_overlay's Android arm
/// falls back to a break notification instead (see trigger_break_screen's
/// Kotlin side).
#[cfg(target_os = "android")]
#[tauri::command]
pub fn can_draw_overlays(app: AppHandle) -> bool {
    let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
    match bridge.can_draw_overlays() {
        Ok(v) => v.get("value").and_then(|x| x.as_bool()).unwrap_or(false),
        Err(e) => {
            log::error!("can_draw_overlays failed: {e:?}");
            false
        }
    }
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn can_draw_overlays() -> bool {
    true
}

/// Opens the system settings screen for the grant -- there is no in-app
/// runtime-dialog form of this permission. No-op on desktop.
#[cfg(target_os = "android")]
#[tauri::command]
pub fn request_draw_overlays_permission(app: AppHandle) {
    let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
    if let Err(e) = bridge.request_draw_overlays_permission() {
        log::error!("request_draw_overlays_permission failed: {e:?}");
    }
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn request_draw_overlays_permission() {}

/// Whether the AlarmManager backup (BreakScheduling.kt's scheduleNextAlarm)
/// can use setAlarmClock's real-exact/foreground-launch-exempt path rather
/// than its degraded inexact fallback -- surfaced to onboarding/Settings so
/// it only prompts for a grant that's actually missing.
#[cfg(target_os = "android")]
#[tauri::command]
pub fn can_schedule_exact_alarms(app: AppHandle) -> bool {
    let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
    match bridge.can_schedule_exact_alarms() {
        Ok(v) => v.get("value").and_then(|x| x.as_bool()).unwrap_or(false),
        Err(e) => {
            log::error!("can_schedule_exact_alarms failed: {e:?}");
            false
        }
    }
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn can_schedule_exact_alarms() -> bool {
    true
}

/// Opens the system settings screen for the "Alarms & reminders" grant --
/// there is no in-app runtime-dialog form of this permission. No-op on
/// desktop.
#[cfg(target_os = "android")]
#[tauri::command]
pub fn request_schedule_exact_alarm_permission(app: AppHandle) {
    let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
    if let Err(e) = bridge.request_schedule_exact_alarm_permission() {
        log::error!("request_schedule_exact_alarm_permission failed: {e:?}");
    }
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn request_schedule_exact_alarm_permission() {}

/// Whether the special-access "Usage access" grant (`PACKAGE_USAGE_STATS`)
/// is on -- screen_time.rs's Android polling depends on it; surfaced to
/// Settings so it only prompts for a grant that's actually missing. Without
/// it, `screen_time_session` simply stays empty on Android.
#[cfg(target_os = "android")]
#[tauri::command]
pub fn can_query_usage_stats(app: AppHandle) -> bool {
    let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
    match bridge.can_query_usage_stats() {
        Ok(v) => v.get("value").and_then(|x| x.as_bool()).unwrap_or(false),
        Err(e) => {
            log::error!("can_query_usage_stats failed: {e:?}");
            false
        }
    }
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn can_query_usage_stats() -> bool {
    true
}

/// Opens the system Usage Access settings screen -- there is no in-app
/// runtime-dialog form of this permission. No-op on desktop.
#[cfg(target_os = "android")]
#[tauri::command]
pub fn request_usage_stats_permission(app: AppHandle) {
    let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
    if let Err(e) = bridge.request_usage_stats_permission() {
        log::error!("request_usage_stats_permission failed: {e:?}");
    }
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
pub fn request_usage_stats_permission() {}

/// Mirrors app_setting.break_notification_persistent_enabled -- loaded and
/// pushed here by the frontend on boot and on every Settings save (see
/// loadAndSyncBreakNotificationPersistentSetting in db.ts). Android only in
/// effect (see overlay.rs's spawn_or_update_overlay), but readable/settable
/// cross-platform like the other toggles so the Settings page doesn't need
/// its own platform branching just to read a stored value.
#[tauri::command]
pub fn get_break_notification_persistent_enabled() -> bool {
    BREAK_NOTIFICATION_PERSISTENT_ENABLED.load(Ordering::SeqCst)
}

#[tauri::command]
pub fn set_break_notification_persistent_enabled(enabled: bool) {
    BREAK_NOTIFICATION_PERSISTENT_ENABLED.store(enabled, Ordering::SeqCst);
}

/// Mirrors app_setting.hide_overlay_on_call_enabled -- same load/push
/// pattern as the break-notification toggle above (see
/// loadAndSyncHideOverlayOnCallSetting in db.ts). Android only in effect.
#[tauri::command]
pub fn get_hide_overlay_on_call_enabled() -> bool {
    HIDE_OVERLAY_ON_CALL_ENABLED.load(Ordering::SeqCst)
}

#[tauri::command]
pub fn set_hide_overlay_on_call_enabled(enabled: bool) {
    HIDE_OVERLAY_ON_CALL_ENABLED.store(enabled, Ordering::SeqCst);
}

/// Mirrors `app_setting.night_pause_enabled`/`night_pause_start_minutes`/
/// `night_pause_end_minutes` (see docs/dev/android.md's "Android" -- Night pause).
/// Snake_case fields, no camelCase rename -- matches `SnoozeInfo`'s
/// convention, read directly on the frontend.
#[derive(Clone, serde::Serialize)]
pub struct NightPauseConfig {
    pub enabled: bool,
    pub start_minutes: u32,
    pub end_minutes: u32,
}

#[tauri::command]
pub fn get_night_pause_config() -> NightPauseConfig {
    NightPauseConfig {
        enabled: crate::NIGHT_PAUSE_ENABLED.load(Ordering::SeqCst),
        start_minutes: crate::NIGHT_PAUSE_START_MINUTES.load(Ordering::SeqCst),
        end_minutes: crate::NIGHT_PAUSE_END_MINUTES.load(Ordering::SeqCst),
    }
}

/// Android only in effect -- `run_scheduler`'s night-pause trigger, the sole
/// consumer of these, is `#[cfg(target_os = "android")]`-gated. Nothing is
/// mirrored into SharedPreferences: night pause expresses itself purely
/// through the existing `POMODORO_ENABLED`/snooze state (see
/// `arm_snooze`), which Kotlin already persists and restores on its own.
#[tauri::command]
pub fn set_night_pause_config(enabled: bool, start_minutes: u32, end_minutes: u32) {
    crate::NIGHT_PAUSE_ENABLED.store(enabled, Ordering::SeqCst);
    crate::NIGHT_PAUSE_START_MINUTES.store(start_minutes, Ordering::SeqCst);
    crate::NIGHT_PAUSE_END_MINUTES.store(end_minutes, Ordering::SeqCst);
}

/// Mirrors `app_setting.auto_pause_on_wake_enabled`/`..._off_minutes`/
/// `..._remaining_minutes`/`..._pause_minutes` (see docs/dev/scheduling.md's "Auto-pause
/// on wake"). Snake_case fields, no camelCase rename -- same convention as
/// `NightPauseConfig`/`SnoozeInfo`, read directly on the frontend.
#[derive(Clone, serde::Serialize)]
pub struct AutoPauseOnWakeConfig {
    pub enabled: bool,
    pub off_minutes: u32,
    pub remaining_minutes: u32,
    pub pause_minutes: u32,
    pub include_screen_off: bool,
}

#[tauri::command]
pub fn get_auto_pause_on_wake_config() -> AutoPauseOnWakeConfig {
    AutoPauseOnWakeConfig {
        enabled: crate::AUTO_PAUSE_ON_WAKE_ENABLED.load(Ordering::SeqCst),
        off_minutes: crate::AUTO_PAUSE_ON_WAKE_OFF_MINUTES.load(Ordering::SeqCst),
        remaining_minutes: crate::AUTO_PAUSE_ON_WAKE_REMAINING_MINUTES.load(Ordering::SeqCst),
        pause_minutes: crate::AUTO_PAUSE_ON_WAKE_PAUSE_MINUTES.load(Ordering::SeqCst),
        include_screen_off: crate::AUTO_PAUSE_ON_WAKE_INCLUDE_SCREEN_OFF.load(Ordering::SeqCst),
    }
}

/// Desktop only in effect -- `run_scheduler`'s auto-pause-on-wake trigger,
/// the sole consumer of these, is
/// `#[cfg(not(any(target_os = "android", target_os = "ios")))]`-gated.
/// Clamped the same way `set_overlay_auto_close_minutes` clamps its own
/// value: an unbounded `off_minutes`/`remaining_minutes` would make the
/// feature impossible to trigger, and an unbounded `pause_minutes` would
/// pause Pomodoro mode for an absurd length of time from one wake event.
#[tauri::command]
pub fn set_auto_pause_on_wake_config(
    enabled: bool,
    off_minutes: u32,
    remaining_minutes: u32,
    pause_minutes: u32,
    include_screen_off: bool,
) {
    crate::AUTO_PAUSE_ON_WAKE_ENABLED.store(enabled, Ordering::SeqCst);
    crate::AUTO_PAUSE_ON_WAKE_INCLUDE_SCREEN_OFF.store(include_screen_off, Ordering::SeqCst);
    crate::AUTO_PAUSE_ON_WAKE_OFF_MINUTES.store(off_minutes.clamp(1, 180), Ordering::SeqCst);
    crate::AUTO_PAUSE_ON_WAKE_REMAINING_MINUTES.store(remaining_minutes.clamp(1, 60), Ordering::SeqCst);
    crate::AUTO_PAUSE_ON_WAKE_PAUSE_MINUTES.store(pause_minutes.clamp(5, 240), Ordering::SeqCst);
}

/// Only available when dev_mode is on -- bypasses the unlock formula entirely.
/// A permanent, non-dev-gated safety net also exists via the global shortcut
/// (see lib.rs) and the tray Quit item.
#[tauri::command]
pub fn dev_force_close(app: AppHandle, state: State<AppState>) -> Result<(), String> {
    if !state.dev_mode {
        return Err("dev mode is not enabled".into());
    }
    overlay::close_overlay(&app);
    Ok(())
}

/// The end-of-break "quote" panel's endpoint fetch. `url` is whatever the
/// user configured in Settings (app_setting.quote_api_url) -- arbitrary and
/// third-party, this app's first such outbound call (see docs/dev/quote-api.md's "Quote
/// API" section for why this goes through reqwest directly rather than
/// tauri-plugin-http). The parse is best-effort: most public quote APIs
/// return JSON under one of a handful of common field names, or an array
/// wrapping one such object (e.g. zenquotes.io's `[{"q": ..., "a": ...}]`);
/// anything else falls back to the raw trimmed text so a non-quote endpoint
/// still shows *something* rather than nothing. Errors are returned for the
/// caller to fail silently on (no quote panel shown) -- never surfaced as a
/// visible error on the break screen.
/// Returns the Quote API attribution's default HTML, for Settings'
/// "Reset to default" button and the field's placeholder. The single source
/// of truth is `db::DEFAULT_QUOTE_API_ATTRIBUTION` (also what seeds
/// `app_setting` on install and backfills existing databases) -- the
/// frontend fetches it here rather than keeping its own hardcoded copy, so
/// the default only ever lives in one place.
#[tauri::command]
pub fn default_quote_api_attribution() -> String {
    crate::db::DEFAULT_QUOTE_API_ATTRIBUTION.to_string()
}

#[tauri::command]
pub async fn fetch_quote(url: String) -> Result<String, String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("quote API URL must be http(s)".into());
    }

    const MAX_BODY_BYTES: usize = 64 * 1024;
    const MAX_QUOTE_CHARS: usize = 500;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;

    let resp = client.get(&url).send().await.map_err(|e| {
        log::warn!("fetch_quote: request to configured quote API failed: {e}");
        "request failed".to_string()
    })?;

    if !resp.status().is_success() {
        let status = resp.status();
        log::warn!("fetch_quote: quote API returned status {status}");
        return Err(format!("quote API returned status {status}"));
    }

    let bytes = resp.bytes().await.map_err(|e| {
        log::warn!("fetch_quote: failed reading quote API response body: {e}");
        "failed reading response".to_string()
    })?;
    let truncated = &bytes[..bytes.len().min(MAX_BODY_BYTES)];
    let body = String::from_utf8_lossy(truncated);

    let text = extract_quote_text(&body).unwrap_or_else(|| body.trim().to_string());
    if text.is_empty() {
        return Err("quote API returned no text".into());
    }

    Ok(truncate_chars(&text, MAX_QUOTE_CHARS))
}

/// The Entries tab's "Summarize" button's default system prompt, for
/// Settings' "Reset to default" button and the field's placeholder -- same
/// "single source of truth lives in db.rs" treatment as
/// `default_quote_api_attribution` above.
#[tauri::command]
pub fn default_llm_summary_system_prompt() -> String {
    crate::db::DEFAULT_LLM_SUMMARY_SYSTEM_PROMPT.to_string()
}

/// Sends `content` (a day's worth of reflections, already formatted by the
/// caller -- see `entries/+page.svelte`) to a user-configured, local,
/// OpenAI-compatible chat-completions endpoint (Ollama, LM Studio, ...) and
/// returns the model's reply. Mirrors `fetch_quote` above: a plain `reqwest`
/// client rather than `tauri-plugin-http` (arbitrary user-specified URL, no
/// CORS assumptions to make, no per-URL capability allowlist that would fit
/// a URL the user can set to anything), and errors are returned for the
/// caller to show inline -- this one path from a network failure to a
/// visible "Couldn't summarize" message. Unlike `fetch_quote`'s best-effort
/// multi-field JSON parsing, the OpenAI chat-completions response shape
/// (`choices[0].message.content`) is a fixed, well-known contract both
/// Ollama's and LM Studio's OpenAI-compatible servers implement, so a
/// mismatch is treated as a real error rather than falling back to raw text.
/// Never logs `content` or the response body -- see docs/dev/logging.md's "Debugging
/// from production logs": only the error class/status is logged on failure.
#[tauri::command]
pub async fn summarize_reflections(
    content: String,
    api_url: String,
    model: String,
    api_key: String,
    timeout_secs: u32,
    system_prompt: String,
) -> Result<String, String> {
    if !(api_url.starts_with("http://") || api_url.starts_with("https://")) {
        return Err("LLM endpoint URL must be http(s)".into());
    }
    if content.trim().is_empty() {
        return Err("nothing to summarize".into());
    }
    if model.trim().is_empty() {
        return Err("no model name configured".into());
    }

    const MAX_BODY_BYTES: usize = 256 * 1024;
    const MAX_SUMMARY_CHARS: usize = 4000;
    const DEFAULT_TIMEOUT_SECS: u64 = 60;

    let timeout = if (5..=300).contains(&timeout_secs) {
        Duration::from_secs(timeout_secs as u64)
    } else {
        Duration::from_secs(DEFAULT_TIMEOUT_SECS)
    };

    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())?;

    let system_prompt = if system_prompt.trim().is_empty() {
        crate::db::DEFAULT_LLM_SUMMARY_SYSTEM_PROMPT
    } else {
        system_prompt.trim()
    };

    let body = serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system_prompt },
            { "role": "user", "content": content },
        ],
        "stream": false,
    });

    // reqwest is built without its `json` feature (Cargo.toml), so serialize by hand.
    let mut req = client
        .post(&api_url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_string());
    if !api_key.trim().is_empty() {
        req = req.bearer_auth(api_key.trim());
    }

    let resp = req.send().await.map_err(|e| {
        log::warn!("summarize_reflections: request to configured LLM endpoint failed: {e}");
        "request failed".to_string()
    })?;

    if !resp.status().is_success() {
        let status = resp.status();
        log::warn!("summarize_reflections: LLM endpoint returned status {status}");
        return Err(format!("LLM endpoint returned status {status}"));
    }

    let bytes = resp.bytes().await.map_err(|e| {
        log::warn!("summarize_reflections: failed reading LLM endpoint response body: {e}");
        "failed reading response".to_string()
    })?;
    let truncated = &bytes[..bytes.len().min(MAX_BODY_BYTES)];
    let response_text = String::from_utf8_lossy(truncated);

    let summary = extract_chat_completion_text(&response_text).ok_or_else(|| {
        log::warn!("summarize_reflections: unexpected response shape from LLM endpoint");
        "unexpected response shape from LLM endpoint".to_string()
    })?;
    if summary.is_empty() {
        return Err("LLM endpoint returned no text".into());
    }

    Ok(truncate_chars(&summary, MAX_SUMMARY_CHARS))
}

/// Pulls `choices[0].message.content` out of an OpenAI-compatible
/// chat-completions response. Returns `None` for anything that isn't valid
/// JSON or doesn't match that fixed shape -- the caller turns that into a
/// real error rather than a silent fallback (see `summarize_reflections`'s
/// doc comment for why this differs from `extract_quote_text`).
fn extract_chat_completion_text(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body.trim()).ok()?;
    let text = value
        .get("choices")?
        .as_array()?
        .first()?
        .get("message")?
        .get("content")?
        .as_str()?
        .trim();
    Some(text.to_string())
}

/// Tries to parse `body` as JSON and pull a quote (+ optional author) out of
/// a handful of common field-name conventions used by public quote APIs.
/// Accepts either a bare object or an array wrapping one (the latter covers
/// e.g. zenquotes.io's `[{"q": ..., "a": ...}]`). Returns None -- letting the
/// caller fall back to raw text -- for anything that isn't JSON or doesn't
/// match a known field.
fn extract_quote_text(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body.trim()).ok()?;
    let obj = match &value {
        Value::Array(arr) => arr.first()?,
        _ => &value,
    };

    const QUOTE_FIELDS: [&str; 5] = ["quote", "content", "text", "message", "q"];
    const AUTHOR_FIELDS: [&str; 3] = ["author", "by", "a"];

    let quote = QUOTE_FIELDS
        .iter()
        .find_map(|field| obj.get(*field).and_then(Value::as_str))?
        .trim();
    if quote.is_empty() {
        return None;
    }

    let author = AUTHOR_FIELDS
        .iter()
        .find_map(|field| obj.get(*field).and_then(Value::as_str))
        .map(str::trim)
        .filter(|a| !a.is_empty());

    Some(match author {
        Some(author) => format!("\"{quote}\" — {author}"),
        None => quote.to_string(),
    })
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut truncated: String = s.chars().take(max_chars).collect();
        truncated.push('…');
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::extract_chat_completion_text;

    #[test]
    fn extracts_openai_chat_completion_content() {
        let body = r#"{"id":"x","choices":[{"index":0,"message":{"role":"assistant","content":"  You coded.  "},"finish_reason":"stop"}]}"#;
        assert_eq!(extract_chat_completion_text(body).as_deref(), Some("You coded."));
    }

    #[test]
    fn rejects_bodies_not_in_chat_completion_shape() {
        assert_eq!(extract_chat_completion_text("not json"), None);
        assert_eq!(extract_chat_completion_text(r#"{"choices":[]}"#), None);
        assert_eq!(extract_chat_completion_text(r#"{"message":{"content":"hi"}}"#), None);
        assert_eq!(
            extract_chat_completion_text(r#"{"choices":[{"message":{"content":null}}]}"#),
            None
        );
    }
}
