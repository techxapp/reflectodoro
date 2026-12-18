use std::sync::atomic::Ordering;

use tauri::{AppHandle, Emitter, Manager};
#[cfg(desktop)]
use tauri::{WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

use crate::state::{AppState, OverlayState};

pub const OVERLAY_LABEL: &str = "overlay";
pub const CHECKIN_LABEL: &str = "checkin";

/// A freshly created WebviewWindow on this machine renders permanently blank
/// if shown within roughly this long of process start (reproduced directly:
/// a window shown ~1-2s after boot stays blank forever -- no content, no
/// devtools output -- while the same window shown 6s after boot renders
/// fine). 6s is the only empirically-confirmed-safe value; there's no data
/// point between "1-2s: broken" and "6s: fine", so this doesn't shave that
/// margin down without a reason to believe it's still safe. The check-in
/// window is pre-created hidden in `precreate_windows` so it gets a head
/// start on whatever WebView2/wry is doing during that window, and callers
/// await this before the first `show()`.
const WEBVIEW_WARMUP: std::time::Duration = std::time::Duration::from_millis(6000);

pub async fn wait_for_webview_warmup(app: &AppHandle) {
    let elapsed = app.state::<AppState>().started_at.elapsed();
    if elapsed < WEBVIEW_WARMUP {
        tokio::time::sleep(WEBVIEW_WARMUP - elapsed).await;
    }
}

/// Builds the check-in window hidden, immediately on app start, so it
/// has as much of a head start as possible on `WEBVIEW_WARMUP` before
/// anything ever tries to show them. Safe to call more than once (e.g. after
/// a window was destroyed) -- no-ops if the label already exists.
///
/// Desktop only: on mobile there is exactly one Activity/window, and
/// empirically creating a second `WebviewWindow` doesn't layer a new
/// surface over it the way a second OS window would on desktop -- it
/// replaces the single Activity's visible content, leaving "main" empty and
/// detached. See the module-level note on `spawn_or_update_overlay`.
#[cfg(desktop)]
pub fn precreate_windows(app: &AppHandle) {
    if app.get_webview_window(OVERLAY_LABEL).is_none() {
        log::info!("precreate_windows: building {OVERLAY_LABEL}");
        // macOS: whether this window will ever be allowed onto another app's
        // full-screen Space is decided *here*, when the NSWindow is created,
        // by the process's activation policy at this instant -- not later, when
        // the break opens. Building it under the accessory policy (and handing
        // the Dock icon straight back) is the whole fix for "the break screen
        // didn't interrupt my full-screen app". See
        // macos_overlay::with_accessory_policy for the measurements.
        #[cfg(target_os = "macos")]
        crate::macos_overlay::with_accessory_policy(app, || {
            build_overlay_window(app, false);
        });
        #[cfg(not(target_os = "macos"))]
        build_overlay_window(app, false);
    }
    if app.get_webview_window(CHECKIN_LABEL).is_none() {
        log::info!("precreate_windows: building {CHECKIN_LABEL}");
        build_checkin_window(app, false);
    }
}

#[cfg(mobile)]
pub fn precreate_windows(_app: &AppHandle) {}

#[cfg(desktop)]
fn build_overlay_window(app: &AppHandle, visible: bool) -> WebviewWindow {
    #[allow(unused_mut)]
    let mut builder = WebviewWindowBuilder::new(app, OVERLAY_LABEL, WebviewUrl::App("overlay".into()))
        .title("Break")
        .resizable(false)
        .visible(visible)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(visible);

    // NOT macOS: real (`toggleFullScreen:`-driven) fullscreen there conflicts
    // with macos_overlay.rs's NSWindowCollectionBehavior tricks -- see
    // spawn_or_update_overlay's macOS arm, which covers the screen a
    // different way instead. Windows/Linux have no such conflict (no
    // per-window dedicated-Space concept), so this keeps their existing,
    // already-working behavior unchanged.
    #[cfg(not(target_os = "macos"))]
    {
        builder = builder.fullscreen(true);
    }

    let win = builder.build().expect("failed to build overlay window");

    let app_handle = app.clone();
    win.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = app_handle.emit("overlay://close-blocked", ());
        }
    });

    win
}

/// Shows the (already pre-created) overlay window, or builds it fresh if it
/// was destroyed some other way -- otherwise just re-emits current state
/// (the merge case, where an already-open overlay gets a new prompt covering
/// an additional slot). Callers that are showing it for the first time this
/// break should `wait_for_webview_warmup` first; see `run_scheduler`.
///
/// On mobile there's no window to show at all -- the single window's own
/// frontend reacts to the `overlay://state` event emitted below by
/// navigating itself to `/overlay` (see `+layout.svelte`), since a second
/// `WebviewWindow` doesn't layer over "main" there the way it does on
/// desktop (confirmed empirically: it replaces the single Activity's
/// visible content instead).
pub async fn spawn_or_update_overlay(app: &AppHandle) {
    #[cfg(desktop)]
    {
        // Hoisted above the lookup/rebuild below (it used to sit inside the
        // `!is_visible` block): on the fallback path where the overlay window
        // has to be rebuilt, the window must be *created* under the accessory
        // policy or it can never cover another app's full-screen Space -- see
        // macos_overlay::with_accessory_policy. A no-op when the process is
        // already Accessory, which is the case for every subsequent call
        // within one break.
        #[cfg(target_os = "macos")]
        crate::macos_overlay::enter_accessory_policy(app);

        let win = match app.get_webview_window(OVERLAY_LABEL) {
            Some(win) => win,
            None => build_overlay_window(app, false),
        };

        // Logged unconditionally (not just on the failure paths below): this
        // is the one line in production logs that says whether the show path
        // was even entered at all. A previously-reported real bug (overlay
        // never appearing on its own on macOS) turned out to be downstream of
        // here, not upstream -- but `is_visible()` reporting stale/wrong
        // would otherwise be a silent, unloggable way to skip this entire
        // block, so it's worth a line even though it's cheap.
        let is_visible = win.is_visible();
        log::info!("spawn_or_update_overlay: overlay window is_visible={is_visible:?}");

        if !is_visible.unwrap_or(false) {
            // Covering the screen is the macOS substitute for the
            // `.fullscreen(true)` skipped above, and doing it after `.show()`
            // would flash the previous small frame first. (The accessory-policy
            // switch that used to live here now runs above, before the window
            // can be rebuilt.)
            #[cfg(target_os = "macos")]
            {
                crate::macos_overlay::cover_current_monitor(
                    &win,
                    crate::MACOS_HIDE_MENU_BAR_DOCK_ENABLED.load(Ordering::SeqCst),
                );
                // Collection behavior/level must also be in place *before* the
                // window is ordered in -- the WindowServer picks the window's
                // Space at order-in time and will not move it afterwards. See
                // prepare_window_before_show's doc comment.
                crate::macos_overlay::prepare_window_before_show(&win);
            }
            // Previously `let _ = ...`, silently discarding a failure here --
            // this is exactly the step in the middle of the "overlay didn't
            // open on its own" bug report that had no log coverage at all.
            if let Err(e) = win.show() {
                log::error!("spawn_or_update_overlay: win.show() failed: {e:?}");
            }
            if let Err(e) = win.set_focus() {
                log::warn!("spawn_or_update_overlay: win.set_focus() failed: {e:?}");
            }
            log::info!(
                "spawn_or_update_overlay: after show()/set_focus(), is_visible={:?}",
                win.is_visible()
            );
            if crate::MEDIA_PAUSE_ON_BREAK_ENABLED.load(Ordering::SeqCst) {
                crate::media::pause_playing_sessions(app);
            }
            // Installs unconditionally, dev_mode or not: the "Close (DEV)"
            // button and the always-registered F12 kill switch (see lib.rs)
            // are the escape hatches during local testing now, so dev builds
            // exercise the same suppression behavior as a real release.
            crate::hook::install();
            // Space-following and the Cmd+Tab block are always on (see
            // macos_overlay.rs's module doc); only menu bar/Dock hiding is
            // gated behind the Settings toggle.
            #[cfg(target_os = "macos")]
            crate::macos_overlay::enter_kiosk_mode(
                &win,
                crate::MACOS_HIDE_MENU_BAR_DOCK_ENABLED.load(Ordering::SeqCst),
            );
        }
    }

    // No "already showing" guard to mirror on mobile: this is only ever
    // called on an actual Work->Break transition (see run_scheduler), never
    // while already in Break, so there's no merge case to detect here.
    #[cfg(mobile)]
    if crate::MEDIA_PAUSE_ON_BREAK_ENABLED.load(Ordering::SeqCst) {
        crate::media::pause_playing_sessions(app);
    }

    // Posts a break notification and (if granted) the native overlay
    // unconditionally -- NOT skipped for an app that's already visible. An
    // earlier version made this a no-op in that case, on the theory that the
    // frontend's own overlay://state listener (about to fire below) already
    // handles showing /overlay for an app the user is already looking at.
    // That's true for the instant this fires, but a resumed Activity has no
    // OS-level protection against the user then backgrounding it (Home,
    // Recents, switching apps) -- confirmed on a real device that a break
    // started while the app was open was trivially escapable that way, since
    // nothing else ever got shown to catch it. See triggerBreakScreen's doc
    // comment (NativeBridgePlugin.kt) for the full history. Not a
    // full-screen-intent/auto-launch: Android only honors that over a
    // *locked* screen, and the point here is specifically to interrupt
    // active phone use, not to wake an idle/locked one -- see
    // BREAK_NOTIFICATION_PERSISTENT_ENABLED's doc comment.
    #[cfg(target_os = "android")]
    {
        // Refreshed here, not just once at process start: this is the last
        // point before the overlay's WebView is actually created, so it's
        // what makes the task list show whatever the user most recently
        // saved in the main app rather than a stale value from launch. See
        // AppState.task_list's doc comment for why a plain cache read is
        // safe for every push after this one.
        // Cleared first so a previous break's quote never flashes at open.
        *app.state::<AppState>().quote_text.lock().unwrap() = String::new();
        *app.state::<AppState>().overlay_sync.lock().unwrap() = Default::default();
        crate::native_overlay::refresh_task_list_cache(app).await;
        crate::native_overlay::refresh_not_to_do_list_cache(app).await;
        crate::native_overlay::refresh_missed_slot_count(app).await;
        crate::native_overlay::refresh_coming_next_text(app).await;
        crate::native_overlay::refresh_quote_attribution(app).await;
        let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
        let persistent = crate::BREAK_NOTIFICATION_PERSISTENT_ENABLED.load(Ordering::SeqCst);
        let hide_on_call = crate::HIDE_OVERLAY_ON_CALL_ENABLED.load(Ordering::SeqCst);
        let state_json = overlay_state_json_for_android(app);
        if let Err(e) = bridge.trigger_break_screen(persistent, hide_on_call, state_json) {
            log::error!("trigger_break_screen failed: {e:?}");
        }
        // Fetched in the background (up to 5s) rather than awaited, so the
        // overlay is never delayed by a slow endpoint; the result reaches the
        // WebView via a state re-push. (quote_text was cleared before the
        // state JSON above was built.)
        let app_for_quote = app.clone();
        tauri::async_runtime::spawn(async move {
            if crate::native_overlay::refresh_quote_text(&app_for_quote).await {
                emit_state(&app_for_quote);
            }
        });
        // Same reasoning: the paired-device list needs an mDNS browse.
        let app_for_devices = app.clone();
        tauri::async_runtime::spawn(async move {
            if crate::native_overlay::refresh_paired_devices(&app_for_devices).await {
                emit_state(&app_for_devices);
            }
        });
    }

    emit_state(app);
}

/// OverlayState serialized with an extra `dev_mode` field -- the native
/// overlay's plain WebView has no Tauri command access of its own to call
/// `is_dev_mode` the way the regular /overlay page does, so it needs this
/// riding along in every state push instead (see NativeOverlayManager.kt's
/// dev-close button).
#[cfg(target_os = "android")]
fn overlay_state_json_for_android(app: &AppHandle) -> serde_json::Value {
    let state = app.state::<AppState>();
    let snapshot = state.overlay.lock().unwrap().clone();
    let mut json = serde_json::to_value(&snapshot).unwrap_or_default();
    if let serde_json::Value::Object(map) = &mut json {
        map.insert("dev_mode".into(), serde_json::json!(state.dev_mode));
        // App lock on: this overlay can't ask for the PIN, so it shows nothing
        // written earlier (see native_overlay.html's render()).
        let private_hidden = crate::app_lock::is_enabled();
        map.insert("app_lock_enabled".into(), serde_json::json!(private_hidden));
        map.insert(
            "task_list_content".into(),
            serde_json::json!(if private_hidden { String::new() } else { state.task_list.lock().unwrap().clone() }),
        );
        map.insert(
            "not_to_do_content".into(),
            serde_json::json!(if private_hidden { String::new() } else { state.not_to_do_list.lock().unwrap().clone() }),
        );
        map.insert(
            "missed_slot_count".into(),
            serde_json::json!(*state.missed_slot_count.lock().unwrap()),
        );
        map.insert(
            "coming_next_text".into(),
            serde_json::json!(if private_hidden { String::new() } else { state.coming_next_text.lock().unwrap().clone() }),
        );
        map.insert(
            "quote_text".into(),
            serde_json::json!(state.quote_text.lock().unwrap().clone()),
        );
        map.insert(
            "quote_attribution_html".into(),
            serde_json::json!(state.quote_attribution_html.lock().unwrap().clone()),
        );
        map.insert(
            "paired_devices".into(),
            state.overlay_paired_devices.lock().unwrap().clone(),
        );
        map.insert(
            "sync_status".into(),
            serde_json::json!(state.overlay_sync.lock().unwrap().clone()),
        );
    }
    json
}

pub fn emit_state(app: &AppHandle) {
    let state = app.state::<AppState>();
    let snapshot = state.overlay.lock().unwrap().clone();
    log::info!(
        "emit_state: open={} slot={}",
        snapshot.open,
        snapshot.current_slot_start
    );

    // The Live Activity shows "reflect to unlock" while a break is waiting on
    // a reflection; every change to that funnels through here.
    #[cfg(target_os = "ios")]
    crate::ios_schedule::wake();

    // Keeps the native WindowManager overlay (if it's currently showing --
    // Kotlin decides that, not Rust) in sync with every state change: the
    // breakit counter, reflection_entered flipping, or a merged slot's new
    // challenge. Harmless no-op JNI round trip when it isn't showing.
    #[cfg(target_os = "android")]
    {
        let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
        if let Err(e) = bridge.update_native_overlay(overlay_state_json_for_android(app)) {
            log::error!("update_native_overlay failed: {e:?}");
        }
    }

    let _ = app.emit("overlay://state", snapshot);
}

/// Checks the unlock formula and closes the overlay if satisfied; otherwise
/// just broadcasts the updated state so the overlay UI can reflect progress
/// (e.g. breakit counter incrementing).
pub fn try_close_if_unlocked(app: &AppHandle) {
    let should_close = {
        let state = app.state::<AppState>();
        let overlay = state.overlay.lock().unwrap();
        overlay.unlocked()
    };
    if should_close {
        close_overlay(app);
    } else {
        emit_state(app);
    }
}

/// Force-closes the overlay `OVERLAY_AUTO_CLOSE_MINUTES` after this is
/// called (from the break->work transition in `run_scheduler`) if it's still
/// showing the *same* occurrence by then -- even without a reflection. The
/// `current_slot_start` equality check is what makes this safe to fire
/// unconditionally: if the user already resolved it (reflection/breakit) or
/// it rolled into a newer slot via the merge path before the timer elapsed,
/// this is a no-op rather than closing the wrong occurrence.
///
/// On Android and iOS this polls in `MOBILE_POLL_INTERVAL` chunks against a
/// wall-clock deadline instead of a single `tokio::time::sleep` for the full
/// grace period -- the same `CLOCK_MONOTONIC`-across-suspend gap documented
/// on that constant (`lib.rs`) applies here too: a single multi-minute sleep
/// spanning a real Doze/deep-suspend (or iOS app-suspension) period wouldn't fire until that much
/// *monotonic* (CPU-awake) time had actually elapsed, which could leave this
/// grace-period force-close -- the one thing Settings' "the screen
/// auto-closes on its own after the timeout below" hint promises -- stalled
/// indefinitely while the phone sits idle, same as the main scheduler loop
/// was before that fix.
pub fn schedule_auto_close(app: &AppHandle, slot_start: String) {
    let minutes = crate::OVERLAY_AUTO_CLOSE_MINUTES.load(std::sync::atomic::Ordering::SeqCst);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        #[cfg(mobile)]
        {
            let deadline = chrono::Local::now() + chrono::Duration::minutes(minutes as i64);
            while chrono::Local::now() < deadline {
                tokio::time::sleep(crate::MOBILE_POLL_INTERVAL).await;
            }
        }
        #[cfg(desktop)]
        tokio::time::sleep(std::time::Duration::from_secs(minutes as u64 * 60)).await;

        let still_pending = {
            let state = app.state::<AppState>();
            let overlay = state.overlay.lock().unwrap();
            overlay.open && overlay.current_slot_start == slot_start
        };
        if still_pending {
            close_overlay(&app);
        }
    });
}

/// Immediately closes the overlay if one is open, bypassing both the unlock
/// formula and the `OVERLAY_AUTO_CLOSE_MINUTES` grace period -- called from
/// `run_scheduler` the moment it detects the process just resumed from a
/// suspend/hibernate gap. Unlike the grace-period auto-close
/// (`schedule_auto_close`), this doesn't depend on a Work-phase transition
/// ever firing to get scheduled, which matters because a resume that lands
/// back inside a Break window never triggers one (`last_phase` already reads
/// Break) and the stale overlay would otherwise sit there, still showing
/// last occurrence's challenge, until the next real grid boundary. Same
/// downstream behavior as any other force-close: no reflection was entered,
/// so no wellness check-in opens, and the slot stays uncovered until a later
/// reflection's `findMissedSlots` cascade sweeps it up -- no data is lost,
/// only the on-screen prompt for that specific occurrence.
pub fn force_close_stale_overlay(app: &AppHandle) {
    let open = app.state::<AppState>().overlay.lock().unwrap().open;
    if open {
        log::info!("force_close_stale_overlay: closing overlay left open across a suspend gap");
        close_overlay(app);
    }
}

/// On mobile there's no separate window to hide -- `emit_state` below tells
/// `+layout.svelte`'s listener to route the single window back to `/`
/// instead (desktop doesn't need this: hiding the overlay window already
/// reveals "main" underneath without any frontend action).
pub fn close_overlay(app: &AppHandle) {
    let (was_open, slot_start, had_reflection) = {
        let state = app.state::<AppState>();
        let mut overlay = state.overlay.lock().unwrap();
        let was_open = overlay.open;
        let slot_start = overlay.current_slot_start.clone();
        let had_reflection = overlay.reflection_entered;
        *overlay = OverlayState::closed();
        (was_open, slot_start, had_reflection)
    };

    // Nothing was actually showing -- e.g. the F12 kill switch pressed
    // outside a break, or a second close racing an already-closed overlay
    // (safe either way: `had_reflection` already reads false on that second
    // call, since the first call's `OverlayState::closed()` above already
    // reset it, so this was never going to double-open a check-in). The
    // reassignment to `OverlayState::closed()` above is a harmless no-op in
    // that case, but there's no reason to also run the teardown below --
    // resuming media that was never paused for this call, uninstalling a
    // hook that was never installed, cancelling a notification that was
    // never posted -- so skip it.
    if !was_open {
        return;
    }

    #[cfg(target_os = "android")]
    {
        *app.state::<AppState>().quote_text.lock().unwrap() = String::new();
        *app.state::<AppState>().overlay_paired_devices.lock().unwrap() = serde_json::Value::Null;
        *app.state::<AppState>().overlay_sync.lock().unwrap() = Default::default();
    }

    // Unconditional -- NOT gated on MEDIA_PAUSE_ON_BREAK_ENABLED's *current*
    // value, unlike the pause call at open time. The setting could have been
    // toggled off between open and close (reachable on Android via the
    // notification-fallback path, which leaves the app usable during a
    // break); gating the release on the flag's value *now* rather than
    // whether a pause was actually attempted *then* left Android's
    // AUDIOFOCUS_GAIN_TRANSIENT request outstanding in that case -- every
    // other app on the device stays ducked indefinitely, since nothing else
    // ever abandons that request. Safe to call unconditionally on every
    // platform: Windows/macOS/Linux's `resume_playing_sessions` is already a
    // no-op regardless of this flag (see media.rs), and Android's own doc
    // comment already describes this as a harmless no-op when nothing was
    // ever granted.
    crate::media::resume_playing_sessions(app);

    #[cfg(desktop)]
    {
        // Hidden, not destroyed: keeps the webview warm so the *next* break
        // doesn't have to pay the creation cost (or risk the startup
        // blank-page race) all over again.
        if let Some(win) = app.get_webview_window(OVERLAY_LABEL) {
            let _ = win.hide();
        }
    }
    #[cfg(mobile)]
    emit_state(app);

    // Clears a break notification the user resolved some other way than
    // tapping it (e.g. they'd already switched back to the app on their
    // own) so it doesn't linger after the fact.
    #[cfg(target_os = "android")]
    {
        let bridge = app.state::<crate::android_bridge::AndroidBridge<tauri::Wry>>();
        if let Err(e) = bridge.cancel_break_notification() {
            log::error!("cancel_break_notification failed: {e:?}");
        }
    }

    crate::hook::uninstall();
    #[cfg(target_os = "macos")]
    crate::macos_overlay::exit_kiosk_mode(app);

    // Only prompt for the wellness check-in when a reflection was actually
    // recorded for this slot -- excludes force-closes (dev "Close (DEV)",
    // the Ctrl+Alt+Shift+F12 kill switch) where nothing was ever saved to
    // link a wellness_check row to.
    if had_reflection && !slot_start.is_empty() {
        // `slot_start` here is the *break* slot's start (`:25`/`:55`); the
        // check-in window links its wellness_check row to the reflection by
        // `slot_start_at`, which is stored as the preceding *work* slot's
        // start (`:00`/`:30`) -- see saveReflection/find_missed_slots.
        let reflection_slot_start = crate::grid::preceding_work_slot_start_iso_for(&slot_start, crate::current_mode())
            .unwrap_or_else(|| slot_start.clone());
        open_checkin_for_slot(app, reflection_slot_start);
    }
}

/// Backs the `checkin` popup: decorated (so the native title bar
/// close/restore controls work), maximized, and always-on-top --
/// deliberately NOT the enforcement mechanism the live break overlay is (no
/// keyboard hook, no close-requested trap): by the time this window is
/// shown, there's no timer left to enforce, just an optional follow-up the
/// user can dismiss.
///
/// Desktop only -- see `precreate_windows`.
#[cfg(desktop)]
fn build_popup_window(app: &AppHandle, label: &str, page: &str, title: &str, visible: bool) -> WebviewWindow {
    let win = WebviewWindowBuilder::new(app, label, WebviewUrl::App(page.into()))
        .title(title)
        .visible(visible)
        .maximized(true)
        .always_on_top(true)
        .focused(visible)
        .build()
        .expect("failed to build popup window");

    // Closing (native X, or the page's own Dismiss/Skip/Save & close) hides
    // rather than destroys, so the webview stays warm for reuse next time
    // instead of risking the startup blank-page race all over again.
    let win_for_close = win.clone();
    win.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = win_for_close.hide();
        }
    });

    win
}

#[cfg(desktop)]
fn build_checkin_window(app: &AppHandle, visible: bool) -> WebviewWindow {
    build_popup_window(app, CHECKIN_LABEL, "checkin", "Wellness Check-in", visible)
}

/// Shows the (already pre-created) check-in window, or builds it fresh if it
/// was destroyed some other way. On mobile this is a no-op: the caller,
/// `open_checkin_for_slot`, already emits `checkin://slot` unconditionally,
/// which `+layout.svelte` listens for to navigate the single window to
/// `/checkin` itself.
#[cfg(desktop)]
pub fn spawn_checkin_window(app: &AppHandle) {
    match app.get_webview_window(CHECKIN_LABEL) {
        Some(win) => {
            let _ = win.show();
            let _ = win.set_focus();
        }
        None => {
            build_checkin_window(app, true);
        }
    }
}

#[cfg(mobile)]
pub fn spawn_checkin_window(_app: &AppHandle) {}

/// Triggers the wellness check-in, called from `close_overlay` when the live
/// break overlay finishes with a reflection saved. Stores the slot for the
/// window's own `get_checkin_slot` call on first mount, shows the window, and
/// emits an event for every reuse after that -- the window is hidden rather
/// than destroyed between uses, so its page mounts once per app run and needs
/// a signal to reset itself for each new occurrence.
pub fn open_checkin_for_slot(app: &AppHandle, slot_start_iso: String) {
    log::info!("open_checkin_for_slot: setting checkin_slot={slot_start_iso}");
    {
        let state = app.state::<AppState>();
        let mut slot = state.checkin_slot.lock().unwrap();
        *slot = Some(slot_start_iso.clone());
        *state.checkin_pending.lock().unwrap() = true;
    }
    // Same startup blank-page race documented on WEBVIEW_WARMUP -- the break
    // overlay already guards its first show with this, but a break ending
    // (and so a check-in opening) within the warmup window of app start is
    // just as possible for this window and it had no guard at all.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        wait_for_webview_warmup(&app).await;
        spawn_checkin_window(&app);
        let _ = app.emit("checkin://slot", slot_start_iso);
    });
}
