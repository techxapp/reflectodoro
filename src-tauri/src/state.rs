use serde::Serialize;
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize)]
pub struct OverlayState {
    pub open: bool,
    pub reflection_entered: bool,
    /// Freshly generated per overlay -- see breakit.rs. Sent to the frontend
    /// so it can be displayed for the user to type.
    pub breakit_challenge: String,
    pub breakit_matched: bool,
    pub time_expired: bool,
    /// ISO local timestamp of the break slot this overlay currently represents.
    /// Rust only ever tracks the single *current* slot; whether a reflection
    /// should also cover the previous (unresolved) slot is decided entirely by
    /// the frontend against the DB when it mounts/updates — see overlay page.
    pub current_slot_start: String,
    /// ISO timestamp when this break ends (the scheduler's `slot.end`). Sent so
    /// both overlays' countdowns follow the active mode's break length (5 min
    /// Normal; 1 min / 10 min Concentration) instead of hardcoding 5 minutes.
    pub break_end: String,
    /// How many times `report_reflection_save_failure` (commands.rs) has been
    /// called for *this* overlay occurrence -- i.e. how many times the
    /// frontend's own `saveReflection`/`mark_reflection_entered` call has
    /// failed in a row while trying to submit. Tracked here (server-side,
    /// reset whenever the overlay opens/closes) rather than as pure frontend
    /// component state so the desktop escape hatch it gates
    /// (`close_after_save_failure`) can't be reached by a single direct
    /// `invoke` call -- it requires having actually reported failures first.
    /// Not a real security boundary against a devtools-capable user (nothing
    /// here is), just a deliberately higher bar than "one line of JS" for
    /// what's meant to be a last-resort escape from a DB that won't accept
    /// writes, not a casual way to skip reflecting -- see overlay page.
    pub save_failure_count: u32,
    /// Whether today's `breakit_max_per_day` quota (app_setting, see
    /// breakit.rs) was already used up as of when this overlay opened --
    /// computed once at open time (generate_breakit_challenge, lib.rs), the
    /// same "checked once, cached here" pattern breakit_challenge itself
    /// uses. When true, the frontend hides the captcha input entirely
    /// instead of offering a code that breakit_attempt would refuse anyway.
    pub breakit_limit_reached: bool,
}

impl OverlayState {
    pub fn closed() -> Self {
        Self {
            open: false,
            reflection_entered: false,
            breakit_challenge: String::new(),
            breakit_matched: false,
            time_expired: false,
            current_slot_start: String::new(),
            break_end: String::new(),
            save_failure_count: 0,
            breakit_limit_reached: false,
        }
    }

    pub fn opened_for(
        slot_start_iso: String,
        break_end_iso: String,
        breakit_challenge: String,
        breakit_limit_reached: bool,
    ) -> Self {
        Self {
            open: true,
            reflection_entered: false,
            breakit_challenge,
            breakit_matched: false,
            time_expired: false,
            current_slot_start: slot_start_iso,
            break_end: break_end_iso,
            save_failure_count: 0,
            breakit_limit_reached,
        }
    }

    /// (time_expired AND reflection_entered) OR (breakit_matched AND reflection_entered)
    pub fn unlocked(&self) -> bool {
        self.reflection_entered && (self.time_expired || self.breakit_matched)
    }
}

#[derive(Debug, Clone)]
pub struct BreakitConfig {
    pub length: u32,
    pub include_special: bool,
    pub max_per_day: u32,
}

impl Default for BreakitConfig {
    fn default() -> Self {
        Self {
            length: 12,
            include_special: false,
            max_per_day: 5,
        }
    }
}

pub struct AppState {
    pub overlay: Mutex<OverlayState>,
    pub breakit_config: Mutex<BreakitConfig>,
    /// Slot start (RFC3339, local offset) handed off to the wellness check-in
    /// window -- set by `open_checkin_for_slot` right before spawning it, read
    /// back by the window's own `get_checkin_slot` call on mount. See overlay.rs.
    pub checkin_slot: Mutex<Option<String>>,
    /// Mobile only: a check-in has been requested but the single window hasn't
    /// been routed to `/checkin` yet. Set by `open_checkin_for_slot`, cleared
    /// by `take_pending_checkin`. Exists because `checkin://slot` is a
    /// one-shot event: if the webview is backgrounded or frozen when it fires
    /// (the normal case after submitting through the Android native overlay
    /// while in another app), nothing else would ever route to the check-in.
    pub checkin_pending: Mutex<bool>,
    /// When the app process started. A newly created WebviewWindow on this
    /// machine renders permanently blank if shown within ~a couple seconds
    /// of process start (some WebView2/wry initialization race) -- both the
    /// overlay and catch-up windows are pre-created hidden at startup and
    /// held back from their first `show()` until this much time has passed,
    /// which sidesteps it. See `overlay::wait_for_webview_warmup`.
    pub started_at: std::time::Instant,
    pub dev_mode: bool,
    /// Cache of today's `daily_task_list.content`, Android only -- the native
    /// WindowManager overlay's plain WebView has no Tauri command/DB access of
    /// its own (see native_overlay.rs), so it can't fetch this itself the way
    /// the regular /overlay page calls `getTaskList` directly. Refreshed from
    /// SQLite right before the overlay is triggered (`native_overlay::
    /// refresh_task_list_cache`) and kept current by the overlay's own saves;
    /// safe to read synchronously from `overlay_state_json_for_android`
    /// because nothing else can write to today's row while the overlay --
    /// which captures all touch input -- is the only thing on screen.
    pub task_list: Mutex<String>,
    /// Cache of today's `not_to_do_list.content`, Android only -- mirrors
    /// `task_list` above for the same reason (see its doc comment).
    pub not_to_do_list: Mutex<String>,
    /// The local `YYYY-MM-DD` date stamp `task_list`/`not_to_do_list` above
    /// were captured under, Android only -- set once when the overlay opens
    /// (`native_overlay::refresh_task_list_cache`) and reused by
    /// `handle_save_task_list`/`handle_save_not_to_do_list` instead of each
    /// recomputing "today" fresh from `Local::now()` at save time. Without
    /// this, the `:55`-`:00` break slot -- which always straddles midnight --
    /// could load day N's content when the overlay opens at 23:55 but upsert
    /// a submission at 00:01 into day N+1's row instead, silently splitting
    /// one day's task list across two rows.
    pub task_list_date: Mutex<String>,
    /// Count of break slots the *next* submitted reflection will cover
    /// (`native_overlay::find_missed_slots(...).len()`), Android only --
    /// mirrors `task_list` above: the native WindowManager overlay has no DB
    /// access of its own, so this is computed once in Rust right before the
    /// overlay is shown (`native_overlay::refresh_missed_slot_count`) and read
    /// synchronously from `overlay_state_json_for_android` so the heading can
    /// say "last N pomodoros" the same way the regular /overlay page's
    /// `findMissedSlots`-derived `promptLabel` does. Safe to compute once per
    /// slot: nothing else writes to `reflection` while this overlay -- which
    /// captures all touch input -- is the only thing on screen.
    pub missed_slot_count: Mutex<usize>,
    /// Preview text of whatever's already saved (e.g. via a bulk edit done
    /// ahead of time) for the *upcoming* work slot -- the one that starts the
    /// moment this break ends -- Android only. Mirrors `missed_slot_count`
    /// above: computed once in Rust right before the overlay is shown
    /// (`native_overlay::refresh_coming_next_text`) since the native
    /// WindowManager overlay has no DB access of its own, then read
    /// synchronously from `overlay_state_json_for_android`. Empty when there
    /// is no such row, or its text is blank/only "skip" lines -- the
    /// "Coming next" line is hidden entirely in that case rather than shown
    /// empty (see native_overlay.html's render()).
    pub coming_next_text: Mutex<String>,
    /// Text of the end-of-break quote panel (`app_setting.quote_api_url`),
    /// Android only. The native WindowManager overlay has no fetch capability
    /// of its own, so Rust fetches it (`native_overlay::refresh_quote_text`)
    /// and pushes it through `overlay_state_json_for_android`. Unlike
    /// `coming_next_text` it is NOT computed before the overlay is shown: the
    /// fetch can take up to 5s, so it runs in the background after the show
    /// and arrives via a state re-push. Cleared at every break open and close
    /// so a previous break's quote never flashes; empty hides the panel.
    pub quote_text: Mutex<String>,
    /// The Quote API panel's credit line (`app_setting.quote_api_attribution`),
    /// Android only -- same reasoning as `quote_text`, but unlike it this is a
    /// local `app_setting` read with no network round trip, so it's populated
    /// synchronously alongside `quote_api_url` in
    /// `native_overlay::refresh_quote_text` rather than deferred to a
    /// background fetch. Rendered by `native_overlay.html` through its own
    /// sanitizer (mirroring `sanitizeAttributionHtml` in
    /// `src/lib/sanitizeHtml.ts`) -- never trusted as raw HTML as-is.
    pub quote_attribution_html: Mutex<String>,
    /// The native overlay's "Paired devices" card, Android only: the
    /// `get_paired_devices` result (already serialized, camelCase) fetched in
    /// the background after the overlay is shown, since its mDNS browse takes
    /// a few seconds. `Value::Null` hides the card. Cleared at every break
    /// open and close, like `quote_text`.
    pub overlay_paired_devices: Mutex<serde_json::Value>,
    /// The same card's sync progress/result. See `native_overlay::handle_sync_with_device`.
    pub overlay_sync: Mutex<OverlaySyncStatus>,
}

/// `syncing_device_id` non-empty while a sync started from the native
/// overlay is running; `message` empty means no result line.
#[derive(Clone, Default, Serialize)]
pub struct OverlaySyncStatus {
    pub syncing_device_id: String,
    pub message: String,
    pub ok: bool,
}

impl AppState {
    pub fn new(dev_mode: bool) -> Self {
        Self {
            overlay: Mutex::new(OverlayState::closed()),
            breakit_config: Mutex::new(BreakitConfig::default()),
            checkin_slot: Mutex::new(None),
            checkin_pending: Mutex::new(false),
            started_at: std::time::Instant::now(),
            dev_mode,
            task_list: Mutex::new(String::new()),
            not_to_do_list: Mutex::new(String::new()),
            task_list_date: Mutex::new(String::new()),
            missed_slot_count: Mutex::new(1),
            coming_next_text: Mutex::new(String::new()),
            quote_text: Mutex::new(String::new()),
            quote_attribution_html: Mutex::new(String::new()),
            overlay_paired_devices: Mutex::new(serde_json::Value::Null),
            overlay_sync: Mutex::new(OverlaySyncStatus::default()),
        }
    }
}
