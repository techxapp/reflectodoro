#[cfg(target_os = "android")]
mod android_bridge;
mod app_lock;
mod breakit;
mod calendar;
mod commands;
mod crypto;
mod db;
#[cfg(test)]
mod db_legacy_fixture;
mod grid;
mod hook;
mod import;
#[cfg(target_os = "ios")]
mod ios_bridge;
#[cfg(target_os = "ios")]
mod ios_schedule;
mod key_store;
mod log_export;
mod macos_overlay;
mod media;
mod native_overlay;
mod overlay;
mod p2p_sync;
mod presence;
mod screen_time;
mod state;
mod system_info;

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Local};
#[cfg(desktop)]
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
#[cfg(desktop)]
use tauri::tray::TrayIconBuilder;
#[cfg(desktop)]
use tauri::WindowEvent;
use tauri::{AppHandle, Emitter, Manager};
#[cfg(desktop)]
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

use grid::Phase;
use state::{AppState, OverlayState};

/// Debug builds (`npm run tauri dev`) run in dev mode by default: the overlay
/// shows a visible "Close (DEV)" button. The Alt-Tab/Win-key/Cmd-Tab
/// suppression hooks install unconditionally regardless of dev mode (dev
/// builds and release builds behave identically there now) -- the "Close
/// (DEV)" button, plus the always-registered Ctrl/Cmd+Alt+Shift+F12 kill
/// switch, are the way to escape the overlay while testing. Override with
/// POMODORO_DEV_MODE=0/1 if you need to test enforcement in a debug build, or
/// force it on in a release build for QA.
fn resolve_dev_mode() -> bool {
    match std::env::var("POMODORO_DEV_MODE").as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => cfg!(debug_assertions),
    }
}

/// Testing aid, off unless `POMODORO_FORCE_BREAK_ON_START=1` is set in the
/// environment: makes `run_scheduler`'s **first** iteration treat the current
/// slot as a `Break`, so the overlay opens within a few seconds of launch
/// instead of at the next real `:25`/`:55` boundary.
///
/// `npm run tauri dev` restarts the app on every Rust change, so exporting this
/// once gives you a break screen on every rebuild -- the intended way to iterate
/// on overlay behavior (and what `tools/macos-fullscreen-overlay-test` drives to
/// check, automatically, that the overlay actually covers another app's
/// full-screen Space).
///
/// Only the first iteration is forced: the break then ends at the current
/// slot's real boundary and the grid carries on untouched, so this can't leave
/// the app stuck in a permanent break. It deliberately reads the environment
/// rather than a Settings/`app_setting` key -- it is a developer switch, not a
/// user-facing feature, and nothing should be able to turn it on by accident on
/// a real install.
fn force_break_on_start() -> bool {
    matches!(std::env::var("POMODORO_FORCE_BREAK_ON_START").as_deref(), Ok("1"))
}

/// Seconds to wait before firing a `POMODORO_FORCE_BREAK_ON_START` break
/// (`POMODORO_FORCE_BREAK_DELAY_S`, default 0).
///
/// Exists because a break that fires the instant the app finishes booting can't
/// reproduce the full-screen bug at all: launching the app shows its main
/// window, which makes macOS switch away from whatever full-screen Space you
/// were on, so the overlay then opens over an ordinary desktop and passes for
/// the wrong reason. A delay lets the app settle first and the screen be
/// arranged (full-screen app opened, Space switched to) before the break
/// arrives -- the order a real break happens in.
///
/// Implemented as a plain sleep before `run_scheduler`'s loop, so the grid
/// simply isn't evaluated for that long. Acceptable for a developer-only
/// switch; it is why this reads the environment rather than being a setting.
fn force_break_delay() -> StdDuration {
    let secs = std::env::var("POMODORO_FORCE_BREAK_DELAY_S")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    StdDuration::from_secs(secs)
}

/// How long a `POMODORO_FORCE_BREAK_ON_START` break is held open for, in
/// minutes (`POMODORO_FORCE_BREAK_MINUTES`, default 2).
///
/// Without a floor, a forced break inherits the *real* slot's end, which can be
/// seconds away -- launch the app at `:29:55` and the overlay opens and closes
/// again before you can look at it, which is exactly what the first automated
/// run of this did. Applied as a minimum, never a maximum, so it can only
/// extend the break, and only on the forced iteration.
fn force_break_minutes() -> i64 {
    std::env::var("POMODORO_FORCE_BREAK_MINUTES")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|m| *m > 0)
        .unwrap_or(2)
}

pub(crate) static POMODORO_ENABLED: AtomicBool = AtomicBool::new(true);

/// Active schedule (`grid::Mode`), stored as 0 = Normal, 1 = Concentration.
/// Loaded from `app_setting.pomodoro_mode` in `.setup()` before the scheduler
/// starts (so a cold-start break uses the right grid) and pushed by
/// `commands::set_pomodoro_mode` afterwards.
pub(crate) static POMODORO_MODE: AtomicU8 = AtomicU8::new(0);

/// Wakes `run_scheduler`'s sleep when the mode changes.
pub(crate) static MODE_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Android: woken by `BreakAlarmReceiver` (via native_overlay.rs's channel) at
/// every grid boundary. `run_scheduler`'s `tokio::time::sleep` runs on
/// CLOCK_MONOTONIC, which freezes in deep sleep, so after a screen-off stretch
/// it would otherwise notice the boundary only once up to MOBILE_POLL_INTERVAL
/// of *awake* time had passed. The receiver also uses the heartbeat this
/// produces to decide whether the scheduler is alive at all.
#[cfg(target_os = "android")]
pub(crate) static SCHEDULER_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub(crate) fn current_mode() -> grid::Mode {
    if POMODORO_MODE.load(Ordering::SeqCst) == 1 {
        grid::Mode::Concentration
    } else {
        grid::Mode::Normal
    }
}

pub(crate) fn store_mode(mode: grid::Mode) {
    POMODORO_MODE.store((mode == grid::Mode::Concentration) as u8, Ordering::SeqCst);
}

/// Epoch-millis resume time for an active "snooze" (Pomodoro mode
/// temporarily paused from the main window's dropdown) -- 0 means no snooze
/// is pending. Set by `commands::snooze_pomodoro`, cleared by
/// `apply_pomodoro_enabled` (so any manual On/Off, from either the main
/// window or the tray, cancels a pending snooze rather than leaving a stale
/// timestamp that could later flip `POMODORO_ENABLED` back on unexpectedly).
/// Checked by wall-clock comparison inside `run_scheduler`'s own poll loop --
/// deliberately not a `tokio::time::sleep`-based timer, since that's
/// `Instant`/`CLOCK_MONOTONIC`-based and would suffer the exact same
/// suspend/Doze bug `MOBILE_POLL_INTERVAL` exists to work around (see its
/// doc comment below).
pub(crate) static POMODORO_SNOOZE_UNTIL_MS: AtomicI64 = AtomicI64::new(0);

/// The duration originally chosen for the active snooze (if any) -- purely so
/// the frontend can re-select the right dropdown option on boot/reload;
/// `POMODORO_SNOOZE_UNTIL_MS` alone is what actually governs resume timing.
pub(crate) static POMODORO_SNOOZE_MINUTES: AtomicU32 = AtomicU32::new(0);

pub(crate) const SNOOZE_MIN_MINUTES: u32 = 30;
// Must stay >= the largest value in the main window's SNOOZE_MINUTES_OPTIONS
// (src/routes/+page.svelte) -- otherwise snooze_pomodoro silently clamps a
// longer dropdown pick down to this ceiling (e.g. "Pause for 6 hr"/"12 hr"
// actually resuming after only 2 hr, the bug this constant used to cause).
pub(crate) const SNOOZE_MAX_MINUTES: u32 = 720;

/// How often `run_scheduler`'s loop re-checks wall-clock time against
/// `POMODORO_SNOOZE_UNTIL_MS` while a snooze is pending, on every platform
/// (not just Android) -- capping `sleep_dur` to this is what makes the poll
/// actually catch the expiry promptly instead of desktop sleeping for up to
/// ~25 minutes until the next grid boundary.
const SNOOZE_POLL_INTERVAL: StdDuration = StdDuration::from_secs(30);

/// Whether Ctrl+Alt+Shift+F12 (Cmd+Option+Shift+F12 on macOS) actually
/// force-closes the overlay. Backed by
/// `app_setting.force_close_shortcut_enabled`; the frontend loads that value
/// and pushes it here on boot and on every Settings save (see
/// `sync_force_close_shortcut_enabled` in commands.rs), the same pattern as
/// `breakit_config`. Defaults to `true` here too, matching the migration's
/// default, so the shortcut still works during the brief window before the
/// frontend's first sync completes.
pub(crate) static FORCE_CLOSE_SHORTCUT_ENABLED: AtomicBool = AtomicBool::new(true);

/// Whether entering a break best-effort-pauses whatever media is playing --
/// on Windows by querying System Media Transport Controls and pausing only
/// sessions actually playing, on macOS by toggling the hardware Play/Pause
/// media key (see media.rs for why those two approaches differ). Backed by
/// `app_setting.media_pause_on_break_enabled`; the frontend loads that value
/// and pushes it here on boot and on every Settings save, the same pattern as
/// `FORCE_CLOSE_SHORTCUT_ENABLED`. Defaults to `true` here too, matching the
/// migration's default.
pub(crate) static MEDIA_PAUSE_ON_BREAK_ENABLED: AtomicBool = AtomicBool::new(true);

/// Android only: whether the break notification (see overlay.rs's Android
/// arm of spawn_or_update_overlay / android_bridge.rs's trigger_break_screen)
/// is posted as non-dismissible (can't be swiped away, only cleared once the
/// break actually resolves) versus a normal dismissible one. Backed by
/// `app_setting.break_notification_persistent_enabled`; same load/push
/// pattern as `MEDIA_PAUSE_ON_BREAK_ENABLED`. Defaults to `true` here too,
/// matching the migration's default -- the whole point of this notification
/// is to stop the user from using the phone for something else during a
/// break, not just to politely mention it.
pub(crate) static BREAK_NOTIFICATION_PERSISTENT_ENABLED: AtomicBool = AtomicBool::new(true);

/// Android only: whether the native break overlay hides itself while a phone
/// or VoIP call is ringing/active (see NativeOverlayManager.kt's call
/// auto-hide). Backed by `app_setting.hide_overlay_on_call_enabled`; same
/// load/push pattern as `BREAK_NOTIFICATION_PERSISTENT_ENABLED`. Defaults to
/// `true`: an overlay covering the incoming-call screen is the worse failure.
/// Read once per break (passed into `trigger_break_screen`), so toggling it
/// mid-break takes effect from the next break.
pub(crate) static HIDE_OVERLAY_ON_CALL_ENABLED: AtomicBool = AtomicBool::new(true);

/// Android only in effect (see docs/dev/android.md's "Android" -- Night pause):
/// whether the scheduler auto-pauses Pomodoro mode for the duration of a
/// configured overnight window. Backed by `app_setting.night_pause_enabled`;
/// same load/push pattern as `HIDE_OVERLAY_ON_CALL_ENABLED`. Defaults to
/// `true` here too, matching the migration's default -- on by default for
/// both new and existing Android installs.
///
/// Night pause deliberately has **no enforcement mechanism of its own**: when
/// the window starts, `run_scheduler` arms the ordinary snooze
/// (`commands::arm_snooze`) with a resume time of the window's end, so the
/// existing `POMODORO_ENABLED` gate suppresses new breaks, the existing
/// wall-clock expiry poll resumes at the window's end, the main window's
/// existing dropdown/"Resumes at" hint displays it, and Android's existing
/// SharedPreferences persistence + `.setup()` restore carry it across a
/// process kill. "Resume early" is just picking Pomodoro: On.
///
/// The trigger is `#[cfg(target_os = "android")]`-gated in `run_scheduler`
/// rather than relying on these atomics being false off-Android: the
/// `app_setting` row seeds to `true` on *every* platform and the frontend
/// syncs it unconditionally (same as the other "Android only in effect"
/// toggles), so desktop would otherwise silently stop opening breaks
/// overnight with no Settings control to turn it off.
pub(crate) static NIGHT_PAUSE_ENABLED: AtomicBool = AtomicBool::new(true);

/// Minute-of-day (0-1439) the night-pause window starts/ends. Backed by
/// `app_setting.night_pause_start_minutes`/`night_pause_end_minutes`.
/// Defaults to 22:00/08:00, matching the migration's default. See
/// `grid::is_within_night_pause` for how a window that wraps past midnight
/// (`start > end`, the default case) is handled.
pub(crate) static NIGHT_PAUSE_START_MINUTES: AtomicU32 = AtomicU32::new(22 * 60);
pub(crate) static NIGHT_PAUSE_END_MINUTES: AtomicU32 = AtomicU32::new(8 * 60);

/// Desktop only: whether waking from a real suspend/hibernate gap (see
/// `SUSPEND_GAP_THRESHOLD`) close to a grid boundary auto-pauses Pomodoro
/// mode for a short while, so reopening the laptop doesn't immediately drop
/// the user into a break (or the next work slot) seconds after they sit
/// down. Backed by `app_setting.auto_pause_on_wake_enabled`; same load/push
/// pattern as `NIGHT_PAUSE_ENABLED`. Defaults to `true`.
///
/// Like night pause, this has **no enforcement mechanism of its own** -- it
/// just arms the ordinary snooze (`commands::arm_snooze`) for
/// `AUTO_PAUSE_ON_WAKE_PAUSE_MINUTES`, so every existing snooze behavior
/// (the dropdown, the "Resumes at" hint, the wall-clock expiry poll,
/// "resume early is just picking Pomodoro: On") applies unchanged. See
/// `run_scheduler`'s suspend-gap branch.
///
/// `#[cfg(not(any(target_os = "android", target_os = "ios")))]`-gated at the
/// trigger site rather than relying on these atomics being false on mobile:
/// Android has its own wake-detection story (heartbeat + `AlarmManager`) and
/// night pause already covers its overnight case; iOS gets `RunEvent::Resumed`
/// instead of a suspend-gap poll at all.
pub(crate) static AUTO_PAUSE_ON_WAKE_ENABLED: AtomicBool = AtomicBool::new(true);

/// How long the PC/laptop has to have been off (the suspend-gap `overslept`
/// duration, in minutes) before `AUTO_PAUSE_ON_WAKE_ENABLED` is even
/// considered. Backed by `app_setting.auto_pause_on_wake_off_minutes`.
/// Defaults to 15.
pub(crate) static AUTO_PAUSE_ON_WAKE_OFF_MINUTES: AtomicU32 = AtomicU32::new(15);

/// How little time may remain in the grid slot that's live at the moment of
/// waking (work or break) for the auto-pause to still fire -- waking up in
/// the middle of a slot with plenty of time left shouldn't pause anything.
/// Backed by `app_setting.auto_pause_on_wake_remaining_minutes`. Defaults to
/// 10.
pub(crate) static AUTO_PAUSE_ON_WAKE_REMAINING_MINUTES: AtomicU32 = AtomicU32::new(10);

/// How long the auto-pause itself lasts once triggered. Backed by
/// `app_setting.auto_pause_on_wake_pause_minutes`. Defaults to 20. Unlike
/// `SNOOZE_MIN_MINUTES`/`SNOOZE_MAX_MINUTES`, this isn't clamped against the
/// dropdown's fixed options -- `arm_snooze` takes an absolute resume instant
/// and `customPauseMinutes` on the frontend already renders whatever
/// arbitrary duration results, the same way night pause's window-length
/// pause does.
pub(crate) static AUTO_PAUSE_ON_WAKE_PAUSE_MINUTES: AtomicU32 = AtomicU32::new(20);

/// Whether a stretch with the screen locked or the display off (with the PC
/// still awake, so no suspend gap) also counts as "the PC was off" for auto-
/// pause on wake. See presence.rs; only Windows reports these yet. Backed by
/// `app_setting.auto_pause_on_wake_include_screen_off`. Defaults to `true`.
pub(crate) static AUTO_PAUSE_ON_WAKE_INCLUDE_SCREEN_OFF: AtomicBool = AtomicBool::new(true);

/// Whether foreground-app focus tracking is running (see screen_time.rs).
/// Backed by `app_setting.screen_time_tracking_enabled`; same load/push
/// pattern as `MEDIA_PAUSE_ON_BREAK_ENABLED`. Defaults to `true` here too,
/// matching the migration's default -- on by default. Checked inside
/// screen_time.rs's `record_focus_change`, not by installing/uninstalling the
/// OS watcher, so toggling it never touches a live hook.
pub(crate) static SCREEN_TIME_TRACKING_ENABLED: AtomicBool = AtomicBool::new(true);

/// macOS only: whether a break additionally hides the menu bar and Dock (see
/// macos_overlay.rs). This is the *only* part of macOS break enforcement
/// gated behind a Settings toggle -- following the user to every Space
/// (including another app's full-screen Space) and blocking Cmd+Tab are both
/// always on, dev_mode or not, same tier as fullscreen/always-on-top. Backed
/// by `app_setting.macos_hide_menu_bar_dock_enabled`; same load/push pattern
/// as `MEDIA_PAUSE_ON_BREAK_ENABLED`. Defaults to `false` here too, matching
/// the migration's default -- opt-in, unlike the other toggles above, since
/// hiding system UI is a materially more disruptive change to the user's
/// desktop than anything else this app does.
pub(crate) static MACOS_HIDE_MENU_BAR_DOCK_ENABLED: AtomicBool = AtomicBool::new(false);

/// Forces macOS's media pause onto the legacy synthetic-media-key path, which
/// needs Accessibility (post-event) access, instead of the permission-free
/// MediaRemote default. Backed by `app_setting.macos_media_key_fallback_enabled`;
/// same load/push pattern as `MEDIA_PAUSE_ON_BREAK_ENABLED`. Defaults to
/// `false` -- an escape hatch for a Mac where MediaRemote resolves but does
/// nothing, not something a user should ever need to find. Note the automatic
/// fallback (MediaRemote's symbol failing to resolve) is separate and does not
/// go through this flag; see media.rs's `select_macos_pause_strategy`.
pub(crate) static MACOS_MEDIA_KEY_FALLBACK_ENABLED: AtomicBool = AtomicBool::new(false);

/// macOS-only media-toggle guard state (see media.rs's macos_impl module): the
/// RFC3339 UTC time the last synthetic Play/Pause key was actually posted.
/// Written by media.rs itself, and persisted to `app_setting.last_toggle_time`
/// by the frontend via the `media-toggle://recorded` event so it survives a
/// crash/relaunch mid-break.
///
/// Media-key path only. The MediaRemote default never writes this, so on a
/// normal install it -- and `app_setting.last_toggle_time` -- simply stop
/// advancing. That is correct, not a regression: the guard exists to stop a
/// second *toggle* within one break, and MediaRemote sends an explicit,
/// idempotent pause instead.
pub(crate) static LAST_MEDIA_TOGGLE_AT: Mutex<Option<String>> = Mutex::new(None);

/// macOS-only: the RFC3339 UTC time the user last pressed "Play" on the break
/// screen's media control. Stops a mid-break overlay re-show (relaunch,
/// suspend-resume) from immediately re-pausing what the user deliberately
/// resumed -- the MediaRemote path's counterpart to
/// `already_toggled_this_break`. Deliberately in-memory only: unlike
/// `LAST_MEDIA_TOGGLE_AT` there is no `app_setting` row behind it, since
/// losing it on relaunch just means the next break pauses normally.
pub(crate) static MEDIA_USER_RESUMED_AT: Mutex<Option<String>> = Mutex::new(None);

/// How long after a break ends the overlay force-closes even without a
/// reflection. Backed by `app_setting.overlay_auto_close_minutes`; the
/// frontend loads that value and pushes it here on boot and on every
/// Settings save (see `sync_overlay_auto_close_to_backend` in db.ts), the
/// same pattern as `breakit_config`/`FORCE_CLOSE_SHORTCUT_ENABLED`. Defaults
/// to 5 here too, matching the migration's default, so the timeout still
/// applies during the brief window before the frontend's first sync
/// completes. See `overlay::schedule_auto_close`.
pub(crate) static OVERLAY_AUTO_CLOSE_MINUTES: AtomicU32 = AtomicU32::new(5);

/// How far past its intended wake instant a loop iteration has to land
/// before it's treated as "the process was just suspended/hibernated
/// through this", rather than ordinary scheduling jitter. `tokio::time::sleep`
/// is driven by a monotonic clock that itself stops ticking across a real
/// suspend, so comparing wall-clock `Local::now()` against the wake instant
/// computed *before* sleeping is what actually detects the gap.
///
/// This threshold only gates *re-evaluating* the current phase (resetting
/// `last_phase` so a resume landing back inside the same nominal phase still
/// gets checked) -- it does NOT by itself decide whether to force-close an
/// unresolved overlay. That's `OVERLAY_AUTO_CLOSE_MINUTES` (the user's own
/// configured grace period), same bar `schedule_auto_close` applies to an
/// ordinary (non-suspend) unresolved break. An earlier version force-closed
/// on any gap over this flat 120s, on every platform, regardless of the
/// user's configured grace period -- so closing a laptop lid for 3 minutes
/// during a break force-closed the overlay immediately, while just sitting
/// at the desk not responding bought the user the full grace period (5 min
/// default) before the same thing happened. See `run_scheduler`.
const SUSPEND_GAP_THRESHOLD: StdDuration = StdDuration::from_secs(120);

/// Android only: caps how long a single scheduler sleep waits before
/// re-checking wall-clock time against the grid. `tokio::time::sleep`
/// schedules against `Instant`/`CLOCK_MONOTONIC`, which does not advance
/// while the CPU is actually suspended (unlike `CLOCK_BOOTTIME`) -- so a
/// single multi-minute sleep spanning a real Doze/deep-suspend period keeps
/// waiting for its full *remaining monotonic* duration even once the device
/// wakes, rather than firing as soon as wall-clock time has passed the
/// boundary. `BreakAlarmReceiver`'s `AlarmManager.setAlarmClock` chain only
/// guarantees a brief wake window, not a long enough one for a large
/// monotonic deficit to fully elapse -- so a break-end transition could be
/// delayed indefinitely while the phone sits idle. Polling short-circuits
/// that: each iteration recomputes `slot_for(Local::now())` from the wall
/// clock, so even a briefly-awake CPU is enough to notice the boundary was
/// already crossed, regardless of how much monotonic time that particular
/// sleep call thinks has passed. Desktop doesn't need this -- an actual
/// laptop suspend is caught by `SUSPEND_GAP_THRESHOLD` below once the single
/// long sleep does eventually return. iOS needs the same cap: a suspended app
/// freezes monotonic sleeps exactly like Doze does (a resume also wakes the
/// loop directly, see ios_schedule::wake).
#[cfg(mobile)]
pub(crate) const MOBILE_POLL_INTERVAL: StdDuration = StdDuration::from_secs(20);

fn generate_breakit_challenge(app: &AppHandle) -> String {
    let app_state = app.state::<AppState>();
    let cfg = app_state.breakit_config.lock().unwrap();
    let challenge = breakit::generate_challenge(cfg.length, cfg.include_special);
    log::info!(
        "generate_breakit_challenge: cfg.length={} include_special={}",
        cfg.length,
        cfg.include_special
    );
    challenge
}

/// Whether today's breakit early-exit quota (`breakit_config.max_per_day`)
/// is already used up -- checked once whenever a fresh overlay opens (or its
/// challenge is regenerated after the cold-start config race), same "check
/// once, cache on OverlayState" treatment `generate_breakit_challenge` above
/// gets. A DB read failure defaults to "not reached" (fail open) rather than
/// locking the user out of the early-exit path over a transient DB error.
async fn breakit_limit_reached_now(app: &AppHandle) -> bool {
    let max_per_day = {
        let app_state = app.state::<AppState>();
        let max_per_day = app_state.breakit_config.lock().unwrap().max_per_day;
        max_per_day
    };
    match breakit::uses_today(app).await {
        Ok(used) => used >= max_per_day,
        Err(e) => {
            log::warn!("breakit_limit_reached_now: failed to read breakit_daily_use, defaulting to not reached: {e}");
            false
        }
    }
}

/// Applies a Pomodoro mode on/off change and keeps every side effect (event
/// emission, Android's foreground service + boot-recovery pref) in one place
/// -- shared by `commands::set_enabled` (the main window's On/Off dropdown
/// options), the tray "toggle" menu item, and `run_scheduler`'s own
/// snooze-expiry auto-resume below, so none of the three can drift out of
/// sync with each other. Always clears any pending snooze: a manual On/Off
/// from any of these three places should cancel a snooze outright rather than
/// leaving `POMODORO_SNOOZE_UNTIL_MS` armed to unexpectedly flip things back
/// later.
pub(crate) fn apply_pomodoro_enabled(app: &AppHandle, enabled: bool) {
    POMODORO_ENABLED.store(enabled, Ordering::SeqCst);
    POMODORO_SNOOZE_UNTIL_MS.store(0, Ordering::SeqCst);
    POMODORO_SNOOZE_MINUTES.store(0, Ordering::SeqCst);
    let _ = app.emit("pomodoro://enabled-changed", enabled);
    let _ = app.emit("pomodoro://snooze-changed", Option::<commands::SnoozeInfo>::None);

    // Keeps the Android foreground service (and its AlarmManager backup) in
    // step with the toggle: starting it when the user turns Pomodoro mode
    // on (mirrors the same call in lib.rs's .setup(), for the already-on
    // default at launch) and stopping it when they turn it off, so
    // disabling actually lets Android reclaim the process instead of
    // leaving a phantom "running" notification behind.
    #[cfg(target_os = "android")]
    {
        let bridge = app.state::<android_bridge::AndroidBridge<tauri::Wry>>();
        let result = if enabled {
            bridge.start_foreground_service()
        } else {
            bridge.stop_foreground_service()
        };
        if let Err(e) = result {
            log::error!("failed to toggle Android foreground service: {e:?}");
        }
        // So a reboot (BootCompletedReceiver, which runs before any Rust
        // runtime exists in that fresh process) can respect a deliberate
        // "off" choice instead of always re-arming everything -- see
        // PomodoroEnabledPref's doc comment (Kotlin).
        if let Err(e) = bridge.persist_pomodoro_enabled(enabled) {
            log::error!("failed to persist pomodoro-enabled preference: {e:?}");
        }
        // Clears any persisted snooze-until alongside the in-memory atomics
        // above, so a killed-and-relaunched process doesn't resurrect a
        // snooze that was already cancelled (manually, or by the scheduler's
        // own auto-resume) before it died. See commands::snooze_pomodoro.
        if let Err(e) = bridge.persist_pomodoro_snooze_until(0, 0) {
            log::error!("failed to clear persisted snooze-until: {e:?}");
        }
    }

    // iOS kills suspended apps constantly, so unlike desktop the on/off
    // choice itself is persisted (and restored in .setup()) -- otherwise
    // "off" would silently flip back on at the next launch and re-arm every
    // break notification. The notifications/Live Activity follow on the
    // scheduler's next pass, which wake() triggers right away.
    #[cfg(target_os = "ios")]
    {
        let bridge = app.state::<ios_bridge::IosBridge<tauri::Wry>>();
        if let Err(e) = bridge.persist_pomodoro_enabled(enabled) {
            log::error!("failed to persist pomodoro-enabled preference: {e:?}");
        }
        if let Err(e) = bridge.persist_pomodoro_snooze_until(0, 0) {
            log::error!("failed to clear persisted snooze-until: {e:?}");
        }
        ios_schedule::wake();
    }
}

async fn run_scheduler(app: AppHandle) {
    // Load the saved schedule mode before the first slot computation, so a
    // cold-start break (e.g. Android alarm recovery) doesn't use the default
    // grid while the frontend's boot sync is still in flight.
    match commands::load_saved_pomodoro_mode(&app).await {
        Ok(mode) => store_mode(mode),
        Err(e) => log::warn!("scheduler: could not read pomodoro_mode, using {}: {e}", current_mode().as_str()),
    }
    // Same reason for the breakit settings: a cold-start break must not show
    // a challenge built from the hardcoded default (see
    // load_saved_breakit_config).
    if let Err(e) = commands::load_saved_breakit_config(&app).await {
        log::warn!("scheduler: could not read breakit settings, using defaults until the frontend syncs: {e}");
    }
    let mut last_phase: Option<Phase> = None;
    let mut expected_wake: Option<DateTime<Local>> = None;
    // Night pause edge detection (Android only) -- see the trigger in the
    // loop below. Starts `false` so a process launched mid-window arms the
    // pause on its first iteration.
    #[cfg(target_os = "android")]
    let mut was_in_night_pause = false;
    // Consumed by the first iteration only -- see force_break_on_start.
    let mut force_break_pending = force_break_on_start();
    if force_break_pending {
        let delay = force_break_delay();
        log::info!(
            "scheduler: POMODORO_FORCE_BREAK_ON_START=1 -- opening a break regardless of the wall-clock grid, after a {}s delay",
            delay.as_secs()
        );
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    loop {
        // Refreshes MainActivity.lastSchedulerHeartbeatAt the moment the loop
        // wakes -- at the top, not after the break-open work below -- so
        // BreakAlarmReceiver, which wakes this loop via SCHEDULER_WAKE and then
        // checks for a heartbeat newer than the alarm, gets its answer
        // immediately. See BreakAlarmReceiver.onReceive.
        #[cfg(target_os = "android")]
        {
            let bridge = app.state::<android_bridge::AndroidBridge<tauri::Wry>>();
            if let Err(e) = bridge.report_scheduler_heartbeat() {
                log::warn!("report_scheduler_heartbeat failed: {e:?}");
            }
        }

        let now = Local::now();

        // Wall-clock (not a separate timer) check for a pending snooze
        // (POMODORO_SNOOZE_UNTIL_MS -- see commands::snooze_pomodoro) having
        // expired. Deliberately not a `tokio::time::sleep`-based timer: that
        // would be `Instant`/`CLOCK_MONOTONIC`-based and could fire far later
        // than intended across a real suspend/Doze gap, the same class of bug
        // `MOBILE_POLL_INTERVAL` below exists to work around -- polling this
        // loop's own wall clock sidesteps it the same way. `sleep_dur` is
        // capped to `SNOOZE_POLL_INTERVAL` further below whenever a snooze is
        // pending so this check actually runs often enough to matter.
        if !POMODORO_ENABLED.load(Ordering::SeqCst) {
            let until_ms = POMODORO_SNOOZE_UNTIL_MS.load(Ordering::SeqCst);
            if until_ms != 0 && now.timestamp_millis() >= until_ms {
                log::info!("scheduler: snooze expired, resuming Pomodoro mode");
                apply_pomodoro_enabled(&app, true);
                // Same trick as the suspend-gap branch below: force the
                // transition check to re-evaluate the current phase from
                // scratch, so a snooze expiring while the wall clock is
                // already inside a Break window opens the overlay
                // immediately instead of waiting for the next real phase
                // transition (up to ~25 minutes away).
                last_phase = None;
            }
        }

        // If we woke up much later than the last iteration scheduled for,
        // the process was almost certainly suspended/hibernated in between.
        // A stale overlay left open from before the gap won't necessarily
        // hit the normal Work-phase-transition path below (e.g. if `now`
        // happens to land back inside a Break window, `last_phase` already
        // reads Break and no transition fires at all) -- so it's handled
        // directly here instead of relying on that path or the
        // OVERLAY_AUTO_CLOSE_MINUTES grace timer, which wouldn't even get
        // scheduled in that case.
        // Captured here (rather than only used inline) so the auto-pause-on-wake
        // check below -- which needs `slot`, not computed until after this block --
        // can still see how long the gap actually was. Desktop-only, like the
        // check itself, so this doesn't leave an unread assignment on mobile.
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let mut suspend_gap_overslept: Option<StdDuration> = None;
        if let Some(expected) = expected_wake {
            let overslept = (now - expected).to_std().unwrap_or(StdDuration::ZERO);
            if overslept > SUSPEND_GAP_THRESHOLD {
                log::info!(
                    "scheduler: woke {}s later than expected -- treating as a suspend/hibernate gap",
                    overslept.as_secs()
                );
                // Only force-close an overlay the user never got a chance to
                // respond to once the suspend itself ran longer than their
                // own configured grace period -- the same bar
                // `schedule_auto_close` applies to an ordinary (non-suspend)
                // unresolved break. See `SUSPEND_GAP_THRESHOLD`'s doc comment
                // for why a flat 120s bar here was unfair relative to that.
                let grace = StdDuration::from_secs(
                    OVERLAY_AUTO_CLOSE_MINUTES.load(Ordering::SeqCst) as u64 * 60,
                );
                if overslept > grace {
                    overlay::force_close_stale_overlay(&app);
                }
                // Forces the transition check below to run regardless of
                // whether `now`'s phase nominally matches what it was before
                // the gap -- otherwise a resume that happens to land back
                // inside a Break window would see last_phase == Break, skip
                // the transition entirely, and leave a stale overlay (if it
                // wasn't force-closed above) unreplaced for the rest of that
                // live break. Reset unconditionally on any suspend-sized gap,
                // independent of the grace-period check above.
                last_phase = None;
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                {
                    suspend_gap_overslept = Some(overslept);
                }
            }
        }

        // Night pause (Android only -- see NIGHT_PAUSE_ENABLED's doc comment
        // for why this is cfg-gated rather than relying on the atomics):
        // entering the configured overnight window arms the *ordinary*
        // snooze, with the window's end as its resume time. Everything after
        // that -- suppressing new breaks, resuming on time, displaying the
        // pause, surviving a process kill -- is the existing snooze
        // machinery, unchanged.
        #[cfg(target_os = "android")]
        {
            let in_night_pause = NIGHT_PAUSE_ENABLED.load(Ordering::SeqCst)
                && grid::is_within_night_pause(
                    now,
                    NIGHT_PAUSE_START_MINUTES.load(Ordering::SeqCst),
                    NIGHT_PAUSE_END_MINUTES.load(Ordering::SeqCst),
                );
            // Only on the false->true edge, and only while Pomodoro mode is
            // actually running: re-arming every iteration would rewrite the
            // atomics, re-emit events and re-write SharedPreferences every
            // MOBILE_POLL_INTERVAL all night, and arming over a deliberate
            // Off (or over a snooze the user picked themselves) would both
            // clobber their choice and let the expiry poll silently switch
            // Pomodoro mode back on at the window's end. A user who turns it
            // back On mid-window therefore stays on for the rest of that
            // window, which is exactly the "resume for tonight" behavior
            // wanted.
            if in_night_pause && !was_in_night_pause && POMODORO_ENABLED.load(Ordering::SeqCst) {
                if let Some(window_end) = grid::night_pause_window_end(
                    now,
                    NIGHT_PAUSE_START_MINUTES.load(Ordering::SeqCst),
                    NIGHT_PAUSE_END_MINUTES.load(Ordering::SeqCst),
                ) {
                    log::info!(
                        "scheduler: entering night-pause window -- pausing Pomodoro mode until {}",
                        window_end.to_rfc3339()
                    );
                    commands::arm_snooze(&app, window_end);
                }
            }
            was_in_night_pause = in_night_pause;
        }

        let mut slot = grid::slot_for_mode(now, current_mode());

        // Auto-pause on wake (desktop only -- see AUTO_PAUSE_ON_WAKE_ENABLED's
        // doc comment). Piggybacks entirely on the suspend-gap detection
        // above: if this iteration just noticed a real suspend/hibernate gap
        // at least AUTO_PAUSE_ON_WAKE_OFF_MINUTES long, and the slot that's
        // live right now has less than AUTO_PAUSE_ON_WAKE_REMAINING_MINUTES
        // left on the clock, arm the ordinary snooze for
        // AUTO_PAUSE_ON_WAKE_PAUSE_MINUTES -- so reopening the laptop right
        // before a boundary doesn't immediately drop the user into a break
        // (or the next work slot) they never chose to start. Fires at most
        // once per real wake event for the same reason the suspend-gap branch
        // above does: `expected_wake` is recomputed fresh every loop
        // iteration, so `suspend_gap_overslept` is only `Some` right after an
        // actual gap, never on ordinary ticks. Guarded on POMODORO_ENABLED so
        // it can't fire over an already-off/already-snoozed state (e.g. night
        // pause already handling this same wake on Android).
        //
        // A return from a locked/display-off stretch (presence.rs, which wakes
        // this loop via presence::RETURNED) counts the same way when
        // AUTO_PAUSE_ON_WAKE_INCLUDE_SCREEN_OFF is on: the PC stayed awake, so
        // there's no suspend gap, but nobody was at it. Always taken, so an
        // unused value can't fire later. When both apply (the display went
        // off, then the PC slept), the longer one wins; the away time already
        // spans the sleep, since it's measured on the wall clock.
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let screen_off_away = presence::take_pending_return()
            .filter(|_| AUTO_PAUSE_ON_WAKE_INCLUDE_SCREEN_OFF.load(Ordering::SeqCst));
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Some(overslept) = suspend_gap_overslept.into_iter().chain(screen_off_away).max() {
            if AUTO_PAUSE_ON_WAKE_ENABLED.load(Ordering::SeqCst)
                && POMODORO_ENABLED.load(Ordering::SeqCst)
                && overslept
                    >= StdDuration::from_secs(
                        60 * AUTO_PAUSE_ON_WAKE_OFF_MINUTES.load(Ordering::SeqCst) as u64,
                    )
            {
                let remaining = slot.end - now;
                let remaining_threshold = chrono::Duration::minutes(
                    AUTO_PAUSE_ON_WAKE_REMAINING_MINUTES.load(Ordering::SeqCst) as i64,
                );
                if remaining > chrono::Duration::zero() && remaining <= remaining_threshold {
                    let pause_minutes = AUTO_PAUSE_ON_WAKE_PAUSE_MINUTES.load(Ordering::SeqCst);
                    let resume_at = now + chrono::Duration::minutes(pause_minutes as i64);
                    log::info!(
                        "scheduler: auto-pause on wake ({}) -- off {}s, {}min left in slot, pausing until {}",
                        if Some(overslept) == screen_off_away { "screen off/locked" } else { "suspend" },
                        overslept.as_secs(),
                        remaining.num_minutes(),
                        resume_at.to_rfc3339()
                    );
                    commands::arm_snooze(&app, resume_at);
                }
            }
        }

        // Testing aid only (see force_break_on_start): overrides the phase for
        // one iteration. `slot.end` is deliberately left as the real work
        // slot's end, so the forced break closes itself at the next genuine
        // boundary and `last_phase` rejoins the normal grid from there.
        //
        // `slot.start` must become a real *break* start, though: it becomes
        // `current_slot_start`, which every reflection writer maps to a work
        // slot by a fixed -25min offset (`preceding_work_slot_start_iso`,
        // db.ts's `precedingWorkSlotStartIso`). Left as the work slot's own
        // :00/:30 start, that filed the forced break's reflection under :35/:05
        // -- off the :00/:30 grid, so it duplicated the real entry instead of
        // overwriting it, and `findMissedSlots` cascaded back along the bogus
        // :05/:35 grid too. Using the break that preceded this work slot files
        // it under the previous work slot, same as a real break would have.
        if force_break_pending {
            force_break_pending = false;
            if slot.phase == Phase::Work {
                slot.start =
                    grid::slot_for_mode(slot.start - chrono::Duration::seconds(1), current_mode()).start;
            }
            slot.phase = Phase::Break;
            let floor = now + chrono::Duration::minutes(force_break_minutes());
            if slot.end < floor {
                slot.end = floor;
            }
            log::info!(
                "scheduler: forced Break for this iteration (POMODORO_FORCE_BREAK_ON_START), holding it open until {}",
                slot.end.to_rfc3339()
            );
        }

        if last_phase != Some(slot.phase) {
            log::info!(
                "scheduler: phase transition {:?} -> {:?} at slot {}",
                last_phase,
                slot.phase,
                slot.start_iso()
            );
            // Piggybacks P2P auto-sync (see p2p_sync.rs's maybe_auto_sync and
            // docs/dev/p2p-sync.md's "P2P LAN sync") on this break-boundary wake, which
            // the app already incurs regardless of this feature -- no new
            // timer, wake lock, or foreground service. Fired outside the
            // POMODORO_ENABLED gate below so turning Pomodoro mode off
            // doesn't also silently disable auto-sync; fire-and-forget so a
            // slow/stuck sync attempt can never delay the overlay opening.
            if slot.phase == Phase::Break {
                let auto_sync_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    p2p_sync::maybe_auto_sync(auto_sync_handle).await;
                });
            }
            // Only *opening* a break is gated on Pomodoro mode. The Work arm
            // (expire + close the overlay that's already up, arm its grace-period
            // auto-close) must run regardless: a snooze armed while a break is
            // open -- auto-pause on wake fires exactly then, when the user comes
            // back to a dark screen mid-break -- otherwise left `time_expired`
            // false at the boundary, so a submitted reflection could never
            // unlock the overlay and nothing ever auto-closed it until the
            // snooze ran out.
            {
                match slot.phase {
                    Phase::Break if !POMODORO_ENABLED.load(Ordering::SeqCst) => {}
                    Phase::Break => {
                        let this_slot_start = slot.start_iso();
                        let limit_reached = breakit_limit_reached_now(&app).await;
                        {
                            let state = app.state::<AppState>();
                            let mut ov = state.overlay.lock().unwrap();
                            *ov = OverlayState::opened_for(
                                this_slot_start.clone(),
                                slot.end.to_rfc3339(),
                                generate_breakit_challenge(&app),
                                limit_reached,
                            );
                        }
                        // Guards against the startup webview blank-page race
                        // when the app boots straight into a live break --
                        // a no-op once the app's been running a while.
                        //
                        // Not on Android: that race is about a freshly created
                        // desktop WebviewWindow, and Android never creates
                        // one -- the break UI is the native overlay's own
                        // WebView, or the already-loaded main webview routing
                        // itself to /overlay. Waiting there only delayed the
                        // overlay by up to 6s on a cold recovery launch,
                        // leaving the main window on screen in the meantime
                        // (the "gap" before the overlay). The other thing the
                        // wait bought, time for the frontend's breakit sync,
                        // is now covered by load_saved_breakit_config above.
                        #[cfg(not(target_os = "android"))]
                        overlay::wait_for_webview_warmup(&app).await;

                        // State was committed as `open` *before* the await
                        // above, and `spawn_or_update_overlay` doesn't re-read
                        // it -- it only checks whether the window happens to
                        // be visible. If something closed the overlay during
                        // the (up to ~6s) warmup wait -- the F12 kill switch,
                        // dev force-close, or a suspend-gap force-close, all
                        // of which reset state to `OverlayState::closed()` --
                        // showing the window here anyway would present a
                        // fullscreen, close-blocked, Win-key-suppressing
                        // window while `OverlayState.open == false`: the
                        // breakit challenge is `""` so that exit is gone, the
                        // Work-transition's `if ov.open` check does nothing so
                        // `time_expired` never gets set, and `slot_start`
                        // being empty means no auto-close ever gets armed --
                        // stuck until the next real phase transition, ~25
                        // minutes later. Re-checking here and skipping the
                        // show if something else already won that race lets
                        // that close stick, matching how every other
                        // force-close in this app already behaves (see
                        // schedule_auto_close's own slot-equality guard).
                        let still_current = {
                            let state = app.state::<AppState>();
                            let ov = state.overlay.lock().unwrap();
                            ov.open && ov.current_slot_start == this_slot_start
                        };
                        if still_current {
                            // The challenge generated above may have used
                            // AppState.breakit_config's hardcoded startup
                            // default rather than the user's saved setting --
                            // on a cold process start landing directly inside
                            // a live break (the common case for Android's
                            // BreakAlarmReceiver recovery path), the
                            // frontend's async `sync_breakit_config` push
                            // can't possibly have landed yet at that point.
                            // Regenerating here, after the warmup wait above
                            // has given it a real chance to land, is free:
                            // the overlay hasn't been shown to anyone yet
                            // either way.
                            let limit_reached = breakit_limit_reached_now(&app).await;
                            {
                                let state = app.state::<AppState>();
                                let mut ov = state.overlay.lock().unwrap();
                                ov.breakit_challenge = generate_breakit_challenge(&app);
                                ov.breakit_limit_reached = limit_reached;
                            }
                            overlay::spawn_or_update_overlay(&app).await;
                        } else {
                            log::info!(
                                "scheduler: overlay for slot {this_slot_start} was closed during webview warmup -- skipping stale show"
                            );
                        }
                    }
                    Phase::Work => {
                        let slot_start = {
                            let state = app.state::<AppState>();
                            let mut ov = state.overlay.lock().unwrap();
                            if ov.open {
                                ov.time_expired = true;
                            }
                            ov.current_slot_start.clone()
                        };
                        overlay::try_close_if_unlocked(&app);
                        // If the unlock formula didn't already close it above
                        // (no reflection yet), force-close it after the
                        // configured grace period regardless -- see
                        // OVERLAY_AUTO_CLOSE_MINUTES and schedule_auto_close's
                        // own guard against a slot that already moved on.
                        if !slot_start.is_empty() {
                            overlay::schedule_auto_close(&app, slot_start);
                        }
                    }
                }
            }
            last_phase = Some(slot.phase);
        }

        let now_before_sleep = Local::now();
        let sleep_dur = (slot.end - now_before_sleep)
            .to_std()
            .unwrap_or(StdDuration::from_secs(1));
        #[cfg(target_os = "android")]
        let sleep_dur = sleep_dur.min(MOBILE_POLL_INTERVAL);
        // Caps the sleep on every platform (not just Android) whenever a
        // snooze is pending, so the wall-clock check above actually runs
        // often enough to resume close to on time -- without this, desktop
        // would otherwise sleep until the next grid boundary (up to ~25
        // minutes away) regardless of how soon the snooze is due to expire.
        let snooze_pending = !POMODORO_ENABLED.load(Ordering::SeqCst)
            && POMODORO_SNOOZE_UNTIL_MS.load(Ordering::SeqCst) != 0;
        let sleep_dur = if snooze_pending {
            sleep_dur.min(SNOOZE_POLL_INTERVAL)
        } else {
            sleep_dur
        };
        // `expected_wake` has to reflect *this specific sleep's* actual
        // duration, not the raw slot boundary (`slot.end`) -- on Android,
        // where `sleep_dur` gets capped to `MOBILE_POLL_INTERVAL` (20s)
        // above, setting it to the uncapped `slot.end` (up to ~25 minutes
        // away) meant `now - expected_wake` at the top of the next iteration
        // was always deeply negative (the next iteration wakes ~20s later,
        // nowhere near that distant boundary), so `.to_std()` always failed,
        // `unwrap_or(ZERO)` always won, and the suspend-gap branch above
        // could never fire on Android at all -- it was checking against a
        // wake time this loop was never actually trying to hit.
        expected_wake = Some(
            now_before_sleep
                + chrono::Duration::from_std(sleep_dur).unwrap_or(chrono::Duration::seconds(1)),
        );
        #[cfg(target_os = "ios")]
        {
            ios_schedule::refresh(&app);
            ios_schedule::sleep_or_wake(sleep_dur).await;
        }
        // Woken early by `commands::set_pomodoro_mode` so a mode switch takes
        // effect now rather than at the old mode's next boundary, and by
        // presence.rs when the user comes back to a locked/dark screen, so
        // auto-pause on wake is decided the moment they return.
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {}
            _ = MODE_CHANGED.notified() => {}
            _ = presence::RETURNED.notified() => {}
        }
        #[cfg(target_os = "android")]
        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {}
            _ = MODE_CHANGED.notified() => {}
            _ = SCHEDULER_WAKE.notified() => {}
        }
    }
}

// Shared by the tray "Open" item and the single-instance re-launch handler --
// both need to bring the (hidden, not destroyed -- see the CloseRequested
// handler below) main window back. Errors are logged rather than silently
// discarded (`let _ = ...`) because a failure here is otherwise invisible:
// exactly the "no thrown error visible to the user" failure mode this
// codebase has already hit twice (see docs/dev/gotchas.md's Known gotchas).
//
// macOS-only: `window.show()`/`set_focus()` alone can fail to visually raise
// the window if the whole app (NSApp), not just this window, is inactive --
// a known Tauri/macOS gap. `AppHandle::show()` on macOS is a distinct,
// app-level call (NSApp unhide + activate, akin to undoing Cmd+H) with no
// equivalent/need on Windows or Linux.
#[cfg(desktop)]
fn open_main_window(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    if let Err(e) = app.show() {
        log::error!("failed to activate app on macOS before showing main window: {e:?}");
    }
    if let Some(win) = app.get_webview_window("main") {
        if let Err(e) = win.show() {
            log::error!("failed to show main window: {e:?}");
        }
        if let Err(e) = win.set_focus() {
            log::error!("failed to focus main window: {e:?}");
        }
    } else {
        log::error!("open_main_window: no window labeled \"main\" found");
    }
}

#[cfg(desktop)]
fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let open_item = MenuItem::with_id(app, "open", "Open Reflectodoro", true, None::<&str>)?;
    let toggle_item = MenuItem::with_id(app, "toggle", "Disable Pomodoro Mode", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open_item, &toggle_item, &separator, &quit_item])?;

    TrayIconBuilder::new()
        .menu(&menu)
        .icon(app.default_window_icon().unwrap().clone())
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "open" => open_main_window(app),
            "toggle" => {
                let enabled = !POMODORO_ENABLED.load(Ordering::SeqCst);
                apply_pomodoro_enabled(app, enabled);
                let label = if enabled {
                    "Disable Pomodoro Mode"
                } else {
                    "Enable Pomodoro Mode"
                };
                let _ = toggle_item.set_text(label);
            }
            "quit" => {
                // Deliberately a hard process exit, not app.exit()/window.close():
                // this must work unconditionally as a kill switch even while the
                // break overlay's close-requested handler is actively blocking
                // normal window close attempts.
                std::process::exit(0);
            }
            _ => {}
        })
        .build(app)?;

    Ok(())
}

#[cfg(desktop)]
fn setup_dev_kill_switch(app: &AppHandle) -> anyhow::Result<()> {
    // Always registered (not just in dev builds): cheap insurance against a
    // stuck overlay in production too. Task Manager and tray Quit are the
    // other two independent kill switches. Registration itself is
    // unconditional; whether it actually does anything is gated on
    // FORCE_CLOSE_SHORTCUT_ENABLED (Settings toggle) so disabling it doesn't
    // require fighting the OS over re-registering/unregistering a global
    // hotkey at runtime.
    //
    // No Android equivalent is registered: swipe-away-from-Recents / Force
    // Stop in Android Settings is always available regardless of anything
    // this app does, the same structural role Task Manager plays on
    // desktop -- see the Android release plan.
    // macOS convention swaps Ctrl->Cmd and Alt->Option: Cmd+Option+Shift+F12
    // there, Ctrl+Alt+Shift+F12 everywhere else. Modifiers::SUPER maps to Cmd
    // on macOS in tauri-plugin-global-shortcut.
    let modifiers = if cfg!(target_os = "macos") {
        Modifiers::SUPER | Modifiers::ALT | Modifiers::SHIFT
    } else {
        Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT
    };
    let shortcut = Shortcut::new(Some(modifiers), Code::F12);
    app.global_shortcut().on_shortcut(shortcut, move |app, _shortcut, event| {
        if event.state() == ShortcutState::Pressed
            && FORCE_CLOSE_SHORTCUT_ENABLED.load(Ordering::SeqCst)
        {
            overlay::close_overlay(app);
        }
    })?;
    Ok(())
}

/// Last resort when `db::ensure_schema` can't hand the app a usable database.
///
/// Both cases are unrecoverable from inside a running app, so this tells the
/// user what happened in the one place they'll definitely see it -- a native
/// dialog -- and then exits. Without it the app would carry on into a main
/// window whose every query fails, with the real reason only in the log file.
///
/// Runs `blocking_show` on its own thread, deliberately: it must not be
/// called on the main thread (it needs the event loop it would be blocking to
/// pump the dialog), so `.setup()` returns `Ok` and lets the loop start while
/// this waits. The process exits as soon as the dialog is dismissed, so the
/// main window never gets far.
fn show_fatal_database_error(app: &AppHandle, error: &db::SchemaError) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

    let body = match error {
        // No incremental migrations remain in this build, so the user's own
        // upgrade path is the fix: the last release that still had them will
        // bring the database forward, after which this build accepts it.
        db::SchemaError::Incompatible(detail) => format!(
            "Your Reflectodoro data was last used by an older version, and this version can't upgrade it directly.\n\n\
             Please install version 0.13.10 first, open it once so it can finish updating your data, then install this version again.\n\n\
             Your reflections and settings are safe and untouched.\n\n\
             Details: {detail}"
        ),
        db::SchemaError::Unavailable(detail) => format!(
            "Reflectodoro couldn't open its database.\n\n\
             This usually means the file is in use by another copy of the app, the disk is full, or the app doesn't have permission to write to its data folder.\n\n\
             Details: {detail}"
        ),
    };

    let handle = app.clone();
    std::thread::spawn(move || {
        handle
            .dialog()
            .message(body)
            .kind(MessageDialogKind::Error)
            .title("Reflectodoro")
            .blocking_show();
        std::process::exit(1);
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // WebView2's GPU-accelerated compositor loses its DirectX swapchain when
    // the physical display powers off (monitor sleep/blank, distinct from
    // the process-suspend gap SUSPEND_GAP_THRESHOLD handles) and never
    // requests a repaint when the display comes back -- so a webview left
    // showing across a monitor-off/on cycle (most consequentially: the break
    // overlay, which is meant to be inescapable) renders solid white until
    // something else forces a repaint (right-click's context menu, a
    // reload). Disabling GPU acceleration for WebView2's own subprocess
    // sidesteps the whole bug class; must be set before the first
    // WebviewWindow is built, since WebView2 reads it only when its
    // environment is created, so this has to run before any window --
    // including ones tauri.conf.json declares -- comes into existence.
    // Windows-only: WebView2 is the Windows-only webview backend (macOS/
    // Linux use WKWebView/WebKitGTK, unaffected). Safety: single-threaded at
    // this point, before the Tokio runtime or any other thread starts.
    //
    // `--disable-features=CalculateNativeWinOcclusion` is a second, separate
    // workaround bundled in here for the same reason (must precede window
    // creation): Chromium's Windows-only native window occlusion tracker
    // marks a window "occluded" (and throttles its renderer/timers, same
    // treatment as a backgrounded tab) whenever another window fully covers
    // it on screen -- exactly what happens to "main" for the whole
    // break+check-in duration, since the overlay is always-on-top/fullscreen
    // and the check-in popup that follows it is always-on-top/maximized.
    // Symptom actually reported in the wild: the main window's countdown
    // frozen on a stale time after the check-in window closed and "main"
    // became visible again -- a stuck-renderer bug distinct from the
    // solid-white swapchain-loss one above (that one needs a monitor
    // power-cycle to reproduce; this one just needs an ordinary break to run
    // its course with another window on top of "main" the whole time).
    #[cfg(target_os = "windows")]
    unsafe {
        std::env::set_var(
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            "--disable-gpu --disable-features=CalculateNativeWinOcclusion",
        );
    }

    let dev_mode = resolve_dev_mode();

    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default();

    // Single Instance must be the very first plugin registered (per the
    // plugin's own docs) so it can intercept a second launch before
    // anything else -- window/tray/overlay setup, the scheduler, etc. --
    // has a chance to run. When a second instance starts (e.g. an autostart
    // entry firing while a previous instance is still shutting down, or the
    // user double-launching the AppImage), this callback runs in the
    // *existing* instance and the new process exits immediately instead of
    // standing up a second WebView/EGL/tray/scheduler in parallel -- which
    // is what produced the "two instances fighting over the same state"
    // symptoms seen after enabling autostart. Desktop-only for the same
    // reason as the autostart/global-shortcut/updater/process block below:
    // no Android/iOS equivalent, and Cargo.toml already excludes the crate
    // from that target.
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            open_main_window(app);
        }));
    }

    builder = builder
        .manage(AppState::new(dev_mode))
        .manage(p2p_sync::P2pState::new())
        .plugin(tauri_plugin_notification::init())
        // Deliberately registers NO migrations. This app owns its schema
        // directly (db::ensure_schema, called from .setup() below), and that
        // only works because tauri-plugin-sql skips constructing a
        // sqlx Migrator entirely when no migration list exists for a database
        // URL -- so the `_sqlx_migrations` rows an existing install still
        // carries are never read or validated. Calling .add_migrations() here
        // again would reinstate that validation and hard-fail every existing
        // install with `VersionMissing`. See db::FULL_SCHEMA_SQL.
        .plugin(tauri_plugin_sql::Builder::default().build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_log::Builder::new()
                .targets([
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout),
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir {
                        file_name: None,
                    }),
                    // Also mirrors into each window's devtools console, so
                    // frontend `@tauri-apps/plugin-log` calls (info/warn/error)
                    // land in the same log file as these Rust-side ones --
                    // useful for the hidden checkin/overlay windows,
                    // which don't have a devtools window open by default to
                    // read console output from directly.
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Webview),
                ])
                .level(log::LevelFilter::Info)
                // Overrides two defaults that would otherwise quietly destroy
                // exactly the evidence a real-device bug report needs:
                // RotationStrategy::KeepOne (the plugin's default) doesn't
                // archive on rotation, it *deletes* the whole file and starts
                // over -- and the default max_file_size (40KB) is small
                // enough that ordinary Info-level logging (a phase transition
                // + breakit challenge every ~25min, plus the macOS overlay
                // path's logging) can fill and wipe it in about a day of
                // normal use. KeepSome(10) archives up to 10 rotated,
                // date-stamped files instead of deleting, and 50KB (roughly
                // a day of normal-use logging before rotating) keeps a bug
                // reported "sometime today" almost certainly still in the
                // active file or the most recent archive, while keeping
                // each individual file small enough to paste into a
                // conversation whole -- 11 files at this cap span roughly
                // 1-2 weeks of retained history. See docs/dev/logging.md's
                // "Debugging from production logs".
                .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(10))
                .max_file_size(50_000)
                .build(),
        );

    // autostart/global-shortcut/updater/process are all desktop concepts
    // with no Android equivalent attempted in this port -- Cargo.toml
    // already excludes these crates from the Android/iOS dependency graph,
    // so referencing them unconditionally here is a hard compile error on
    // mobile, not just dead functionality.
    #[cfg(desktop)]
    {
        builder = builder
            .plugin(tauri_plugin_autostart::init(
                tauri_plugin_autostart::MacosLauncher::LaunchAgent,
                None,
            ))
            .plugin(tauri_plugin_global_shortcut::Builder::new().build())
            .plugin(tauri_plugin_updater::Builder::new().build())
            .plugin(tauri_plugin_process::init());
    }

    #[cfg(target_os = "android")]
    {
        builder = android_bridge::register(builder);
    }

    #[cfg(target_os = "ios")]
    {
        builder = ios_bridge::register(builder);
    }

    builder
        .invoke_handler(tauri::generate_handler![
            commands::get_overlay_state,
            commands::is_dev_mode,
            commands::current_os,
            commands::encrypt_fields,
            commands::decrypt_fields,
            commands::hash_app_ids,
            commands::sync_breakit_config,
            commands::mark_reflection_entered,
            commands::report_reflection_save_failure,
            commands::close_after_save_failure,
            commands::close_overlay_key_locked,
            commands::breakit_attempt,
            commands::dev_force_close,
            commands::get_enabled,
            commands::set_enabled,
            commands::get_pomodoro_mode,
            commands::set_pomodoro_mode,
            commands::snooze_pomodoro,
            commands::get_snooze_until,
            commands::get_checkin_slot,
            commands::take_pending_checkin,
            commands::read_text_file,
            commands::write_text_file,
            commands::get_autostart_enabled,
            commands::set_autostart_enabled,
            commands::get_force_close_shortcut_enabled,
            commands::set_force_close_shortcut_enabled,
            commands::get_overlay_auto_close_minutes,
            commands::set_overlay_auto_close_minutes,
            commands::get_media_pause_on_break_enabled,
            commands::set_media_pause_on_break_enabled,
            commands::sync_media_toggle_guard,
            commands::get_media_key_permission_granted,
            commands::request_media_key_permission,
            commands::get_break_notification_persistent_enabled,
            commands::set_break_notification_persistent_enabled,
            commands::get_hide_overlay_on_call_enabled,
            commands::set_hide_overlay_on_call_enabled,
            commands::get_night_pause_config,
            commands::set_night_pause_config,
            commands::get_auto_pause_on_wake_config,
            commands::set_auto_pause_on_wake_config,
            commands::get_macos_hide_menu_bar_dock_enabled,
            commands::set_macos_hide_menu_bar_dock_enabled,
            commands::get_macos_media_key_fallback_enabled,
            commands::set_macos_media_key_fallback_enabled,
            commands::get_media_pause_status,
            commands::overlay_media_play,
            commands::overlay_media_pause,
            commands::get_screen_time_tracking_enabled,
            commands::set_screen_time_tracking_enabled,
            commands::get_current_session_snapshot,
            commands::get_hostname,
            commands::can_draw_overlays,
            commands::request_draw_overlays_permission,
            commands::can_schedule_exact_alarms,
            commands::request_schedule_exact_alarm_permission,
            commands::can_query_usage_stats,
            commands::request_usage_stats_permission,
            commands::fetch_quote,
            calendar::get_upcoming_events,
            calendar::validate_calendar_url,
            calendar::list_holiday_countries,
            commands::default_quote_api_attribution,
            commands::summarize_reflections,
            commands::default_llm_summary_system_prompt,
            import::import_data,
            app_lock::app_lock_status,
            app_lock::app_lock_engage,
            app_lock::app_lock_unlock,
            app_lock::app_lock_set_pin,
            app_lock::app_lock_regenerate_recovery_code,
            app_lock::app_lock_recover,
            app_lock::app_lock_disable,
            app_lock::app_lock_forgot_pin_erase,
            key_store::get_key_storage_status,
            key_store::retry_key_resolution,
            key_store::unlock_key_file,
            key_store::set_key_file_password,
            key_store::change_key_file_password,
            key_store::migrate_key_to_file,
            key_store::migrate_key_to_vault,
            key_store::reveal_encryption_key,
            key_store::restore_encryption_key,
            key_store::reset_encryption_key,
            log_export::export_last_log_file,
            log_export::export_log_archive,
            system_info::export_system_info,
            p2p_sync::start_pairing,
            p2p_sync::cancel_pairing,
            p2p_sync::browse_pairing_candidates,
            p2p_sync::confirm_pairing,
            p2p_sync::get_paired_devices,
            p2p_sync::browse_online_paired_devices,
            p2p_sync::forget_paired_device,
            p2p_sync::sync_with_device,
            p2p_sync::resync_advertised_name,
            p2p_sync::set_device_auto_sync_enabled,
            p2p_sync::attempt_auto_sync,
        ])
        .setup(move |app| {
            let handle = app.handle().clone();

            // Deliberately NOT force-enabling autostart here on every boot --
            // the Settings toggle now lets the user turn it off, and the OS
            // registration itself is the only record of that choice (see
            // commands::get/set_autostart_enabled). Force-enabling on every
            // launch would silently undo an explicit "off" the next time the
            // app starts. Defaulting it on for a brand new install instead
            // happens once, from the frontend -- see `ensureDefaultAutostart`
            // in db.ts, gated on the same first-run marker `findMissedSlots`
            // already uses.

            log::info!("app setup starting, dev_mode={dev_mode}");

            // Creates pomodoro.db and its schema on a fresh install, or
            // confirms an existing one is already current (see db.rs).
            //
            // Blocking, and first: it takes a few milliseconds of local DDL,
            // and running it here -- before any webview boots -- is what makes
            // "the database exists and has its final schema" an invariant for
            // everything after this line, rather than something the rest of
            // setup has to race the frontend's Database.load() for.
            if let Err(e) = tauri::async_runtime::block_on(db::ensure_schema(&handle)) {
                log::error!("database schema check failed: {e}");
                show_fatal_database_error(&handle, &e);
                // Returning Ok rather than Err deliberately: the dialog above
                // is shown from its own thread and needs this event loop
                // running to paint at all. It exits the process once dismissed.
                return Ok(());
            }

            // Before any window can show content: a set PIN means the app
            // starts locked (see app_lock.rs).
            tauri::async_runtime::block_on(app_lock::load(&handle));

            #[cfg(desktop)]
            {
                // Settle where the encryption key lives (and whether it needs
                // a password) now, rather than on the first encrypted read:
                // the unlock prompt then shows as soon as a window mounts, and
                // screen_time's flush knows to hold batches while locked.
                // Async and not awaited -- a vault read can block on a
                // Keychain prompt, which must not stall startup.
                let key_handle = handle.clone();
                tauri::async_runtime::spawn(async move {
                    key_store::ensure_resolved(&key_handle).await;
                });

                setup_tray(&handle)?;
                setup_dev_kill_switch(&handle)?;

                // Closing the main window (X button / Alt+F4) must hide it,
                // not destroy it -- the default Tauri behavior. Without this,
                // the window is gone for good after the first close, and the
                // tray's "Open Reflectodoro" / single-instance re-launch
                // handlers (both just get_webview_window("main").show()) find
                // nothing to show and silently no-op. The scheduler and tray
                // keep running headless in the background either way, which
                // is the whole point of having a tray icon.
                if let Some(win) = handle.get_webview_window("main") {
                    let win_to_hide = win.clone();
                    win.on_window_event(move |event| {
                        if let WindowEvent::CloseRequested { api, .. } = event {
                            api.prevent_close();
                            let _ = win_to_hide.hide();
                        }
                    });
                }

                // Diagnostic only, for cross-checking reports of the main
                // window rendering the wrong light/dark theme on macOS
                // (app.css's `prefers-color-scheme` is expected to track
                // this live with no app code involved -- see docs/dev/theme.md).
                // Logging it once at cold start makes a future report
                // provable from the log file instead of anecdotal.
                #[cfg(target_os = "macos")]
                if let Some(mtm) = objc2::MainThreadMarker::new() {
                    let appearance = objc2_app_kit::NSApplication::sharedApplication(mtm)
                        .effectiveAppearance()
                        .name();
                    log::info!("setup: NSApp.effectiveAppearance = {appearance}");
                }
            }

            // POMODORO_ENABLED defaults to true and isn't persisted on any
            // platform (see its declaration above), so starting the
            // foreground service unconditionally here matches that same
            // default rather than needing to read a toggle that hasn't had
            // a chance to change yet at this point in startup -- subsequent
            // toggles go through set_enabled in commands.rs instead.
            #[cfg(target_os = "android")]
            {
                let bridge = handle.state::<android_bridge::AndroidBridge<tauri::Wry>>();
                if let Err(e) = bridge.start_foreground_service() {
                    log::error!("failed to start Android foreground service: {e:?}");
                }
                native_overlay::install_channel(&handle);

                // Restores a snooze that was still pending when the previous
                // process incarnation died -- some OEM skins kill a
                // foreground-service process outright when the user swipes
                // it from Recent Apps, which would otherwise silently reset
                // POMODORO_ENABLED/POMODORO_SNOOZE_UNTIL_MS back to their
                // Rust defaults and cancel the pause. Must run before
                // run_scheduler is spawned below, so its very first loop
                // iteration already sees the correct atomics. See
                // commands::snooze_pomodoro and apply_pomodoro_enabled.
                match bridge.get_persisted_pomodoro_snooze_until() {
                    Ok((until_ms, minutes)) if until_ms > Local::now().timestamp_millis() => {
                        POMODORO_ENABLED.store(false, Ordering::SeqCst);
                        POMODORO_SNOOZE_UNTIL_MS.store(until_ms, Ordering::SeqCst);
                        // Restoring `minutes` alongside `until_ms` matters:
                        // the main window's dropdown selects its displayed
                        // <option> off SnoozeInfo.minutes, and leaving this
                        // atomic at its default 0 matched none of the fixed
                        // option values, rendering the dropdown blank/empty
                        // on reopen even though the pause itself was still
                        // correctly in effect.
                        POMODORO_SNOOZE_MINUTES.store(minutes, Ordering::SeqCst);
                        log::info!("setup: restored persisted snooze until {until_ms} ({minutes} min)");
                    }
                    Ok((until_ms, _)) if until_ms != 0 => {
                        // Stale -- already expired while the process was
                        // dead. Clear it so a future restart doesn't have to
                        // reason about staleness again.
                        if let Err(e) = bridge.persist_pomodoro_snooze_until(0, 0) {
                            log::error!("failed to clear stale persisted snooze-until: {e:?}");
                        }
                    }
                    Ok(_) => {}
                    Err(e) => log::error!("failed to read persisted snooze-until: {e:?}"),
                }

            }

            #[cfg(target_os = "ios")]
            {
                let key_handle = handle.clone();
                tauri::async_runtime::spawn(async move {
                    key_store::ensure_resolved(&key_handle).await;
                });

                let bridge = handle.state::<ios_bridge::IosBridge<tauri::Wry>>();

                // iOS's equivalent of android:allowBackup="false": pomodoro.db
                // lives in app_config_dir, so the whole directory stays out of
                // iCloud/Finder backups.
                match handle.path().app_config_dir() {
                    Ok(dir) => {
                        if let Err(e) = bridge.exclude_from_backup(&dir.to_string_lossy()) {
                            log::error!("failed to exclude the app data folder from backups: {e:?}");
                        }
                    }
                    Err(e) => log::error!("no app config dir to exclude from backups: {e}"),
                }

                // iOS kills suspended apps far more often than Android does,
                // so both the on/off choice and a pending snooze are restored
                // here, before run_scheduler's first iteration reads them.
                let enabled = bridge.get_persisted_pomodoro_enabled().unwrap_or_else(|e| {
                    log::error!("failed to read persisted pomodoro-enabled: {e:?}");
                    true
                });
                match bridge.get_persisted_pomodoro_snooze_until() {
                    Ok((until_ms, minutes)) if until_ms > Local::now().timestamp_millis() => {
                        POMODORO_ENABLED.store(false, Ordering::SeqCst);
                        POMODORO_SNOOZE_UNTIL_MS.store(until_ms, Ordering::SeqCst);
                        POMODORO_SNOOZE_MINUTES.store(minutes, Ordering::SeqCst);
                        log::info!("setup: restored persisted snooze until {until_ms} ({minutes} min)");
                    }
                    Ok((until_ms, _)) => {
                        if until_ms != 0 {
                            if let Err(e) = bridge.persist_pomodoro_snooze_until(0, 0) {
                                log::error!("failed to clear stale persisted snooze-until: {e:?}");
                            }
                        }
                        POMODORO_ENABLED.store(enabled, Ordering::SeqCst);
                        log::info!("setup: restored pomodoro enabled={enabled}");
                    }
                    Err(e) => log::error!("failed to read persisted snooze-until: {e:?}"),
                }
            }

            // Hidden, built immediately: gives WebView2 a head start on the
            // startup blank-page race before anything tries to show these.
            // See overlay::WEBVIEW_WARMUP.
            overlay::precreate_windows(&handle);

            let scheduler_handle = handle.clone();
            tauri::async_runtime::spawn(run_scheduler(scheduler_handle));

            // Installed unconditionally, like hook.rs's keyboard hook: the
            // Settings toggle is checked inside the callback instead (see
            // SCREEN_TIME_TRACKING_ENABLED). The flush loop is what batches
            // whatever real focus switches accumulated into one event per
            // minute -- it never invents rows on its own.
            screen_time::start_tracking(&handle);
            // Lock/display-off detection (Windows only so far; a no-op
            // elsewhere). Feeds screen time and auto-pause on wake.
            presence::install();
            let screen_time_handle = handle.clone();
            tauri::async_runtime::spawn(screen_time::run_flush_loop(screen_time_handle));

            // P2P LAN device pairing/sync (Settings -> "Paired devices" /
            // "Import from device"): one always-on TCP listener (accepts
            // both pairing and sync connections, see p2p_sync.rs) plus LAN
            // advertisement so other paired/pairing devices can find this
            // one. Both are best-effort background setup, like the pieces
            // above -- a failure here (e.g. the port is already in use, or
            // this device has no usable network interface) logs and leaves
            // the rest of the app unaffected.
            //
            // iOS runs both too, as of Bonjour discovery landing there
            // (p2p_sync.rs). The listener used to be skipped on iOS because,
            // with nothing discoverable, it could only produce an
            // unexplained Local Network permission prompt -- that prompt is
            // now both expected and explained, by the
            // NSLocalNetworkUsageDescription string in gen/apple/project.yml.
            // What iOS can't do is accept a connection while suspended, so a
            // sync a desktop peer starts only lands if the app is open on the
            // phone.
            let p2p_listener_handle = handle.clone();
            tauri::async_runtime::spawn(p2p_sync::run_listener(p2p_listener_handle));
            p2p_sync::advertise_self(&handle);

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, _event| {
            // Linux has no global foreground hook (Windows/macOS lock from
            // screen_time.rs's watcher instead), so watch our own windows.
            #[cfg(target_os = "linux")]
            if let tauri::RunEvent::WindowEvent { event: WindowEvent::Focused(false), .. } = &_event {
                app_lock::window_focus_lost(_app);
            }
            // A suspended iOS app's scheduler sleep is frozen; resuming wakes
            // it so a break that started meanwhile shows immediately, and the
            // Live Activity (which can only be started in the foreground) is
            // restarted if it had ended.
            #[cfg(target_os = "ios")]
            if let tauri::RunEvent::Resumed = _event {
                ios_schedule::wake();
                media::retry_pause_on_resume(_app);
            }
        });
}
