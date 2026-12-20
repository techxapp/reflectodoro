<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { invoke } from "@tauri-apps/api/core";
  import { listen, type UnlistenFn } from "@tauri-apps/api/event";
  import { error as logError, info as logInfo } from "@tauri-apps/plugin-log";
  import { slotFor } from "$lib/grid";
  import {
    getTaskList,
    saveTaskList,
    getNotToDoList,
    saveNotToDoList,
    localDateStamp,
    loadAndSyncBreakitSettings,
    loadAndSyncForceCloseShortcutSetting,
    loadAndSyncOverlayAutoClose,
    loadAndSyncMediaPauseOnBreakSetting,
    saveMediaPauseOnBreakEnabled,
    loadAndSyncBreakNotificationPersistentSetting,
    loadAndSyncHideOverlayOnCallSetting,
    loadAndSyncNightPauseConfig,
    loadAndSyncAutoPauseOnWakeConfig,
    loadAndSyncMediaToggleGuard,
    loadAndSyncMacosHideMenuBarDockSetting,
    loadAndSyncMacosMediaKeyFallbackSetting,
    getMediaPauseStatus,
    listenForTaskListUpdates,
    listenForNotToDoListUpdates,
    listenForMediaToggleRecorded,
    loadAndSyncScreenTimeTrackingSetting,
    ensureDeviceName,
    getPairedDevices,
    syncWithDevice,
    setDeviceAutoSyncEnabled,
    attemptAutoSync,
    loadAndSyncPomodoroMode,
    savePomodoroMode,
    getUpcomingEvents,
    getDueHabits,
    addHabitLog,
    isKeyLockedError,
    type UpcomingEvents,
    type PomodoroMode,
    type PairedDeviceInfo,
  } from "$lib/db";
  import { groupEventsByDay, timeLabel } from "$lib/calendarFormat";
  import { formatDueStatus, timeHHMM, type DueHabit } from "$lib/habits";

  type SnoozeInfo = { resume_at: string; minutes: number };
  const SNOOZE_MINUTES_OPTIONS = [30, 60, 120, 360, 720];
  // Handles arbitrary durations, not just SNOOZE_MINUTES_OPTIONS' round
  // values -- night pause arms a pause lasting until its window's end (see
  // customPauseMinutes below), which is rarely a whole number of hours.
  // Output for the fixed options is unchanged ("30 min", "1 hr", "12 hr").
  function snoozeOptionLabel(minutes: number): string {
    if (minutes < 60) return `Pause for ${minutes} min`;
    const hours = Math.floor(minutes / 60);
    const rest = minutes % 60;
    return rest === 0 ? `Pause for ${hours} hr` : `Pause for ${hours} hr ${rest} min`;
  }

  let now = $state(new Date());
  let enabled = $state(true);
  let snoozeInfo = $state<SnoozeInfo | null>(null);
  let mediaPauseOnBreakEnabled = $state(true);
  let mediaPauseOnBreakLoaded = $state(false);
  let mediaPauseOnBreakBusy = $state(false);
  let isMacos = $state(false);
  // Defaults to true so nothing flashes before the real check resolves.
  let mediaKeyPermissionGranted = $state(true);
  // Which mechanism a break would actually use to pause media. null until the
  // first status read resolves -- same no-flash reasoning as the default
  // above, and load-bearing here: the Accessibility grant button must never
  // appear on the (default) MediaRemote path, which needs no permission.
  let mediaPauseBackend = $state<string | null>(null);
  // Distinguishes "the user chose the media-key path" from "this Mac can't
  // use MediaRemote at all", which need different explanations.
  let mediaRemoteAvailable = $state<boolean | null>(null);
  // Set once the user has actually pressed the grant button this session. A
  // request that comes back still-not-granted means macOS never showed a
  // prompt, which on this (unsigned, ad-hoc-signed) build almost always means
  // a stale TCC row from a previous build's code signature -- TCC keys grants
  // to the exact binary, so an update leaves an entry that the new build can
  // never satisfy and that suppresses the prompt. Pressing the button again
  // cannot fix that; removing the old entry can, so say so instead.
  let mediaKeyPermissionRequested = $state(false);
  let taskListContent = $state("");
  let notToDoContent = $state("");
  // saveTaskList/saveNotToDoList were previously fired off with `void` and no
  // error handling anywhere in the app -- a failed debounced save (a
  // transient encryption-key hiccup, a busy DB, anything) vanished silently:
  // the textarea kept showing what was typed (it's just bound local state),
  // "Auto-saves as you type" kept saying so, but the row in SQLite never
  // changed. That's invisible here, in whichever window has the edit, and
  // only shows up as *missing* content somewhere that does its own fresh
  // read, most consequentially the break overlay on its next open (see
  // docs/dev/logging.md's "Debugging from production logs" -- this is exactly the
  // silently-discarded-Result pattern it calls out). Surfacing it here, next
  // to the same hint that made the false promise, at least makes a failure
  // visible and diagnosable instead of a silent, unrecoverable data loss.
  let taskSaveError = $state<string | null>(null);
  let notToDoSaveError = $state<string | null>(null);
  let pairedDevices = $state<PairedDeviceInfo[]>([]);
  let pairedDevicesLoaded = $state(false);
  let syncingDeviceId = $state<string | null>(null);
  let syncStatus = $state<"idle" | "success" | "error">("idle");
  let syncMessage = $state("");
  let autoSyncBusyId = $state<string | null>(null);
  // "Upcoming events" card (see calendar.rs). null until the first read
  // resolves, and stays null if that read fails (e.g. a locked encryption key,
  // which the sources are encrypted under) -- the card is simply hidden then,
  // same as the break screen's due-habits panel, rather than showing an error
  // for a feature the user may not even use.
  let upcoming = $state<UpcomingEvents | null>(null);
  let upcomingLoading = $state(false);
  let upcomingRefreshError = $state<string | null>(null);
  const upcomingGroups = $derived(upcoming ? groupEventsByDay(upcoming.events, now) : []);
  // "Habits due" card: due and overdue habits (see habits.ts's dueHabits).
  // Hidden while empty, and on any read failure (a locked encryption key
  // included), same as the upcoming-events card.
  let dueList = $state<DueHabit[]>([]);
  let dueGeneration = 0;
  let habitBusyId = $state<string | null>(null);
  let habitError = $state<string | null>(null);
  let destroyed = false;
  let unlistenCrypto: UnlistenFn | null = null;
  let unlisten: UnlistenFn | null = null;
  let unlistenSnooze: UnlistenFn | null = null;
  let unlistenTasks: UnlistenFn | null = null;
  let unlistenNotToDo: UnlistenFn | null = null;
  let unlistenMediaToggle: UnlistenFn | null = null;
  let unlistenAutoSyncCompleted: UnlistenFn | null = null;
  let tickInterval: ReturnType<typeof setInterval> | null = null;
  let taskSaveTimer: ReturnType<typeof setTimeout> | null = null;
  let notToDoSaveTimer: ReturnType<typeof setTimeout> | null = null;

  let pomodoroMode = $state<PomodoroMode>("normal");
  let modeHelpOpen = $state(false);
  const slot = $derived(slotFor(now, pomodoroMode));
  const remainingLabel = $derived.by(() => {
    const ms = slot.end.getTime() - now.getTime();
    const totalSec = Math.max(0, Math.round(ms / 1000));
    const m = Math.floor(totalSec / 60);
    const s = totalSec % 60;
    return `${m}:${String(s).padStart(2, "0")}`;
  });

  // Drives the dropdown's selected option: a snooze always wins over the
  // plain enabled flag (POMODORO_ENABLED is false for both a snooze and a
  // permanent Off -- snoozeInfo is what tells them apart).
  const pomodoroSelection = $derived(snoozeInfo ? String(snoozeInfo.minutes) : enabled ? "on" : "off");
  // A pause the user didn't pick from this dropdown -- in practice night
  // pause, which arms one lasting until its window's end (see docs/dev/android.md's
  // "Android" / Night pause). Its duration won't match any fixed option, so
  // without surfacing it as an option of its own the <select> would render
  // with nothing selected while the pause is active.
  const customPauseMinutes = $derived(
    snoozeInfo && !SNOOZE_MINUTES_OPTIONS.includes(snoozeInfo.minutes) ? snoozeInfo.minutes : null,
  );
  const snoozeResumeLabel = $derived.by(() => {
    if (!snoozeInfo) return "";
    const resumeAt = new Date(snoozeInfo.resume_at);
    return `Resumes at ${resumeAt.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" })}`;
  });

  function scheduleTaskSave() {
    if (taskSaveTimer) clearTimeout(taskSaveTimer);
    taskSaveTimer = setTimeout(() => {
      void saveTaskList(localDateStamp(), taskListContent)
        .then(() => (taskSaveError = null))
        .catch((e) => {
          const msg = e instanceof Error ? e.message : String(e);
          taskSaveError = msg;
          void logError(`main window: saveTaskList failed: ${msg}`);
        });
    }, 800);
  }

  function scheduleNotToDoSave() {
    if (notToDoSaveTimer) clearTimeout(notToDoSaveTimer);
    notToDoSaveTimer = setTimeout(() => {
      void saveNotToDoList(localDateStamp(), notToDoContent)
        .then(() => (notToDoSaveError = null))
        .catch((e) => {
          const msg = e instanceof Error ? e.message : String(e);
          notToDoSaveError = msg;
          void logError(`main window: saveNotToDoList failed: ${msg}`);
        });
    }, 800);
  }

  async function handlePomodoroSelect(event: Event) {
    const value = (event.currentTarget as HTMLSelectElement).value;
    if (value === "on") {
      enabled = true;
      snoozeInfo = null;
      await invoke("set_enabled", { enabled: true });
    } else if (value === "off") {
      enabled = false;
      snoozeInfo = null;
      await invoke("set_enabled", { enabled: false });
    } else {
      const minutes = Number(value);
      enabled = false;
      // Uses the command's own return value rather than waiting on the
      // pomodoro://snooze-changed event, so this window's dropdown/hint
      // update immediately instead of racing it (see best_practices.md).
      snoozeInfo = await invoke<SnoozeInfo>("snooze_pomodoro", { minutes });
    }
  }

  async function handleModeSelect(event: Event) {
    const select = event.currentTarget as HTMLSelectElement;
    const previous = pomodoroMode;
    const next = select.value === "concentration" ? "concentration" : "normal";
    pomodoroMode = next;
    try {
      pomodoroMode = await savePomodoroMode(next);
    } catch (e) {
      pomodoroMode = previous;
      select.value = previous;
      logError(`failed to save pomodoro mode: ${e}`);
    }
  }

  async function toggleMediaPauseOnBreak() {
    const next = !mediaPauseOnBreakEnabled;
    mediaPauseOnBreakBusy = true;
    try {
      await saveMediaPauseOnBreakEnabled(next);
      mediaPauseOnBreakEnabled = next;
    } finally {
      mediaPauseOnBreakBusy = false;
    }
  }

  // One round trip for both the effective backend and the permission state:
  // the two are only ever read together, and the backend can change at any
  // time from Settings, so it must be re-read rather than cached from boot.
  async function refreshMediaPauseStatus() {
    if (!isMacos) return;
    const status = await getMediaPauseStatus();
    mediaPauseBackend = status.backend;
    mediaRemoteAvailable = status.mediaRemoteAvailable;
    mediaKeyPermissionGranted = status.postEventGranted;
  }

  async function requestMediaKeyPermission() {
    await invoke("request_media_key_permission");
    mediaKeyPermissionRequested = true;
    await refreshMediaPauseStatus();
  }

  // Same fallback as settings/+page.svelte's deviceLabel -- device_name is
  // blank by default on platforms without hostname resolution (Android), so
  // fall back to a short device_id prefix rather than the full 32 characters.
  function deviceLabel(name: string, deviceId: string): string {
    return name || deviceId.slice(0, 8);
  }

  function formatLastSync(iso: string | null): string {
    if (!iso) return "Never";
    return new Date(iso).toLocaleString();
  }

  async function loadPairedDevices() {
    try {
      pairedDevices = await getPairedDevices();
    } catch {
      // Best-effort, same reasoning as settings/+page.svelte's own
      // loadPairedDevices -- leave the previous snapshot in place.
    } finally {
      pairedDevicesLoaded = true;
    }
  }

  /** `force` is the Refresh button: it bypasses calendar.rs's 15-minute feed
   * cache. Window focus and mount rely on that cache, so coming back to the
   * window doesn't re-download feeds each time. */
  async function loadUpcomingEvents(force = false) {
    if (upcomingLoading) return;
    upcomingLoading = true;
    try {
      upcoming = await getUpcomingEvents(force);
      upcomingRefreshError = null;
    } catch (e) {
      // Keep the last good list; only surface the failure if there is one.
      upcomingRefreshError = upcoming ? (e instanceof Error ? e.message : String(e)) : null;
    } finally {
      upcomingLoading = false;
    }
  }

  /** Last-started-wins, like the overlay's refreshDueHabits. */
  async function loadDueHabits() {
    const generation = ++dueGeneration;
    let next: DueHabit[] = [];
    try {
      next = await getDueHabits();
    } catch (e) {
      if (!isKeyLockedError(e)) void logError(`[main] due habits: ${e}`);
    }
    if (generation === dueGeneration) dueList = next;
  }

  /** Logs the habit as done now, with no note. */
  async function markHabitDone(item: DueHabit) {
    if (habitBusyId !== null) return;
    habitBusyId = item.habit.id;
    habitError = null;
    try {
      await addHabitLog(item.habit.id, localDateStamp(), timeHHMM(), "");
      await loadDueHabits();
    } catch (e) {
      void logError(`[main] log habit failed: ${e}`);
      habitError = e instanceof Error ? e.message : String(e);
    } finally {
      habitBusyId = null;
    }
  }

  async function runDeviceSync(device: PairedDeviceInfo) {
    syncingDeviceId = device.deviceId;
    syncStatus = "idle";
    const label = deviceLabel(device.name, device.deviceId);
    try {
      const result = await syncWithDevice(device.deviceId);
      const receivedTotal =
        result.reflectionCount +
        result.taskListCount +
        result.notToDoListCount +
        result.wellnessCheckCount +
        result.screenTimeSessionCount +
        result.bulkEditPresetCount +
        result.habitCount +
        result.habitLogCount;
      const mergedClause =
        result.mergedSlotCount > 0
          ? ` ${result.mergedSlotCount} reflection slot${result.mergedSlotCount === 1 ? "" : "s"} merged with existing entries.`
          : "";
      syncMessage = `Sent ${result.sentCount} row${result.sentCount === 1 ? "" : "s"}, received ${receivedTotal} row${receivedTotal === 1 ? "" : "s"} with ${label}.${mergedClause}`;
      syncStatus = "success";
      await loadPairedDevices();
    } catch (e) {
      syncMessage = e instanceof Error ? e.message : String(e);
      syncStatus = "error";
    } finally {
      syncingDeviceId = null;
    }
  }

  async function toggleDeviceAutoSync(device: PairedDeviceInfo) {
    autoSyncBusyId = device.deviceId;
    try {
      await setDeviceAutoSyncEnabled(device.deviceId, !device.autoSyncEnabled);
      await loadPairedDevices();
    } finally {
      autoSyncBusyId = null;
    }
  }

  // Granting happens in System Settings, so re-check when the user comes back.
  // Also a good moment to try an auto-sync (see p2p_sync.rs's maybe_auto_sync)
  // without waiting for the next break boundary -- rides an event the OS
  // already delivers, and the Rust side no-ops cheaply when nothing is
  // opted in or nothing is due yet.
  function onWindowFocus() {
    void refreshMediaPauseStatus();
    void attemptAutoSync();
    void loadUpcomingEvents();
    void loadDueHabits();
  }

  /** The boot sequence below is a chain of awaits: before this wrapper, the
   * first one to throw silently killed every step after it -- including the
   * event-listener registrations at the end, so the window kept running while
   * quietly not receiving task-list updates or screen-time batches, with no
   * error anywhere. Log it instead. */
  async function bootMainWindow() {
    await loadAndSyncBreakitSettings();
    await loadAndSyncForceCloseShortcutSetting();
    await loadAndSyncOverlayAutoClose();
    mediaPauseOnBreakEnabled = await loadAndSyncMediaPauseOnBreakSetting();
    mediaPauseOnBreakLoaded = true;
    isMacos = (await invoke<string>("current_os")) === "macos";
    // Must push the saved fallback flag into Rust BEFORE reading the status
    // below: get_media_pause_status computes the effective backend from that
    // in-memory flag, which starts at its default until this runs.
    await loadAndSyncMacosMediaKeyFallbackSetting();
    await refreshMediaPauseStatus();
    await loadAndSyncBreakNotificationPersistentSetting();
    await loadAndSyncHideOverlayOnCallSetting();
    await loadAndSyncNightPauseConfig();
    await loadAndSyncAutoPauseOnWakeConfig();
    await loadAndSyncMediaToggleGuard();
    await loadAndSyncMacosHideMenuBarDockSetting();
    await loadAndSyncScreenTimeTrackingSetting();
    await ensureDeviceName();
    pomodoroMode = await loadAndSyncPomodoroMode();
    enabled = await invoke<boolean>("get_enabled");
    snoozeInfo = await invoke<SnoozeInfo | null>("get_snooze_until");
    taskListContent = await getTaskList(localDateStamp());
    notToDoContent = await getNotToDoList(localDateStamp());

    unlisten = await listen<boolean>("pomodoro://enabled-changed", (event) => {
      enabled = event.payload;
    });
    unlistenSnooze = await listen<SnoozeInfo | null>("pomodoro://snooze-changed", (event) => {
      snoozeInfo = event.payload;
    });
    unlistenTasks = await listenForTaskListUpdates((content) => {
      taskListContent = content;
    });
    unlistenNotToDo = await listenForNotToDoListUpdates((content) => {
      notToDoContent = content;
    });
    unlistenMediaToggle = await listenForMediaToggleRecorded();
    unlistenAutoSyncCompleted = await listen<string>("p2p-sync://auto-completed", () => {
      void loadPairedDevices();
      void loadDueHabits();
    });
    // The screen-time batch listener lives in +layout.svelte, not here --
    // this route ("/") unmounts on every tab navigation, which would tear
    // the listener down and silently drop any batch Rust flushes while the
    // user is sitting on another tab. See +layout.svelte's onMount for why.
    void logInfo("main window: boot sequence complete, all listeners registered");
    // Boot is also a natural moment for the window-focus trigger's logic --
    // covers a fresh launch that lands well after the last break boundary.
    void attemptAutoSync();
  }

  onMount(async () => {
    window.addEventListener("focus", onWindowFocus);
    // Independent of bootMainWindow's sequential chain below -- nothing else
    // needs to block on the paired-device list resolving.
    void loadPairedDevices();
    // Same independence from the boot chain. Re-read after an encryption-key
    // unlock too, since a locked key is what makes the first read fail.
    void loadUpcomingEvents();
    void loadDueHabits();
    void listen("crypto://state", () => {
      void loadUpcomingEvents();
      void loadDueHabits();
    }).then((fn) => {
      if (destroyed) fn();
      else unlistenCrypto = fn;
    });
    // Started immediately, before bootMainWindow's long chain of sequential
    // awaited IPC round-trips (settings syncs, get_enabled, get_snooze_until,
    // task-list reads, listener registrations) -- this route unmounts on
    // every client-side tab navigation and remounts when the user comes back
    // to it (see +layout.svelte's screen-time-listener comment for why), so
    // `onMount` -- and this boot chain -- re-runs on every such visit. With
    // the interval previously only started at the end of that chain, `now`
    // (initialized once at component creation) sat frozen for however long
    // the chain took on each remount, showing stale clock/countdown time
    // right after switching back to this tab. Resyncing `now` here too
    // covers the gap between component creation and this line, same
    // reasoning as the overlay's identical fix.
    now = new Date();
    tickInterval = setInterval(() => (now = new Date()), 1000);
    try {
      await bootMainWindow();
    } catch (e) {
      void logError(`main window boot failed: ${e instanceof Error ? e.message : String(e)}`);
    }
  });

  onDestroy(() => {
    destroyed = true;
    window.removeEventListener("focus", onWindowFocus);
    unlistenCrypto?.();
    unlisten?.();
    unlistenSnooze?.();
    unlistenTasks?.();
    unlistenNotToDo?.();
    unlistenMediaToggle?.();
    unlistenAutoSyncCompleted?.();
    if (tickInterval) clearInterval(tickInterval);
    if (taskSaveTimer) clearTimeout(taskSaveTimer);
    if (notToDoSaveTimer) clearTimeout(notToDoSaveTimer);
  });
</script>

<div class="page">
  <section class="card timer-card">
    <p class="label">{slot.phase === "work" ? "Working" : "On break"}</p>
    <p class="big">{remainingLabel}</p><br/>
    <div class="controls-row">
      <select class="pomodoro-select" class:off={!enabled} value={pomodoroSelection} onchange={handlePomodoroSelect}>
        <option value="on">Pomodoro: On</option>
        {#each SNOOZE_MINUTES_OPTIONS as minutes (minutes)}
          <option value={String(minutes)}>{snoozeOptionLabel(minutes)}</option>
        {/each}
        {#if customPauseMinutes !== null}
          <option value={String(customPauseMinutes)}>{snoozeOptionLabel(customPauseMinutes)}</option>
        {/if}
        <option value="off">Pomodoro: Off</option>
      </select>

      <div class="mode-row">
        <!-- <label class="mode-label" for="pomodoro-mode-select">Pomodoro Mode</label> -->
        <select id="pomodoro-mode-select" class="pomodoro-select" value={pomodoroMode} onchange={handleModeSelect}>
          <option value="normal">Mode: Normal</option>
          <option value="concentration">Mode: Concentration</option>
        </select>
        <button
          type="button"
          class="info-btn"
          aria-label="About Pomodoro modes"
          aria-expanded={modeHelpOpen}
          onclick={() => (modeHelpOpen = !modeHelpOpen)}
        >i</button>
      </div>
    </div>
    {#if snoozeInfo}
      <p class="hint">{snoozeResumeLabel}</p>
    {/if}
    {#if modeHelpOpen}
      <p class="hint mode-help">
        <strong>Normal:</strong> 25 min work &rarr; 5 min break &rarr; 25 min work &rarr; 5 min break.<br/>
        <strong>Concentration:</strong> 25 min work &rarr; 1 min break &rarr; work 24 min work &rarr; 10 min break.
      </p>
    {/if}

    {#if mediaPauseOnBreakLoaded}
      <button
        class="toggle media-toggle"
        class:off={!mediaPauseOnBreakEnabled}
        disabled={mediaPauseOnBreakBusy}
        onclick={toggleMediaPauseOnBreak}
      >
        {mediaPauseOnBreakEnabled ? "Pause media on break: On" : "Pause media on break: Off"}
      </button>
      <!-- Only ever shown on the media-key path. The default MediaRemote path
           needs no permission at all, so asking for one there would be a
           prompt for something the app never uses. `mediaPauseBackend` stays
           null until the status read resolves, so nothing flashes first. -->
      {#if isMacos && mediaPauseOnBreakEnabled && mediaPauseBackend === "media_key" && !mediaKeyPermissionGranted}
        <p class="hint">
          {mediaRemoteAvailable === false
            ? "This Mac can't use the permission-free method, so Reflectodoro needs Accessibility access to pause media."
            : "You've switched on the media-key method, which needs Accessibility access to pause media."}
        </p>
        <button class="toggle permission-button" onclick={requestMediaKeyPermission}>
          Grant Accessibility access…
        </button>
        {#if mediaKeyPermissionRequested}
          <p class="hint">
            Still not granted — macOS didn't show a prompt. That usually means an
            old Reflectodoro entry is stuck in System Settings → Privacy &amp;
            Security → Accessibility: select Reflectodoro there, remove it with
            the “−” button, then press Grant again. If it still won't take, run
            <code>tccutil reset PostEvent com.reflectodoro.app</code> in Terminal
            and reopen Reflectodoro.
          </p>
        {/if}
      {/if}
    {/if}
  </section>

  <section class="card">
    <h2>Most Important Tasks Today</h2>
    <textarea
      bind:value={taskListContent}
      oninput={scheduleTaskSave}
      placeholder="1.
2.
3."
      rows="5"
    ></textarea>
    {#if taskSaveError}
      <p class="hint error">Couldn't save: {taskSaveError}. Retype the last change to try again.</p>
    {:else}
      <p class="hint">Auto-saves as you type.</p>
    {/if}
  </section>

  <section class="card">
    <h2>Not To Do Tasks Today</h2>
    <textarea
      bind:value={notToDoContent}
      oninput={scheduleNotToDoSave}
      placeholder="1.
2.
3."
      rows="3"
    ></textarea>
    {#if notToDoSaveError}
      <p class="hint error">Couldn't save: {notToDoSaveError}. Retype the last change to try again.</p>
    {:else}
      <p class="hint">Auto-saves as you type.</p>
    {/if}
  </section>

  {#if upcoming?.configured}
    <section class="card upcoming-events-card">
      <div class="card-header">
        <h2>Upcoming events</h2>
        <button
          type="button"
          class="toggle sync-button"
          onclick={() => loadUpcomingEvents(true)}
          disabled={upcomingLoading}
        >
          {upcomingLoading ? "Refreshing…" : "Refresh"}
        </button>
      </div>
      {#if upcomingGroups.length === 0}
        <p class="hint">Nothing coming up.</p>
      {:else}
        {#each upcomingGroups as group (group.dayKey)}
          <p class="event-day">{group.label}</p>
          <ul class="event-list">
            {#each group.events as ev}
              <li>
                <span
                  class="event-dot"
                  class:holiday={ev.kind === "holiday"}
                  title={ev.sourceName}
                ></span>
                <span class="event-title">{ev.title}</span>
                {#if ev.kind === "holiday"}
                  <span class="event-badge">Holiday</span>
                {/if}
                <span class="hint event-time">{timeLabel(ev, now)}</span>
                {#if ev.location}
                  <span class="hint event-location">{ev.location}</span>
                {/if}
              </li>
            {/each}
          </ul>
        {/each}
      {/if}
      {#each upcoming.errors as err (err.sourceId)}
        <p class="hint error">Couldn't refresh {err.name}: {err.message}</p>
      {/each}
      {#if upcomingRefreshError}
        <p class="hint error">Couldn't refresh events: {upcomingRefreshError}</p>
      {/if}
    </section>
  {/if}

  {#if dueList.length > 0}
    <section class="card habits-due-card">
      <h2>Habits due</h2>
      <ul class="habit-list">
        {#each dueList as item (item.habit.id)}
          <li>
            <span class="habit-dot" style="background: var(--habit-{item.habit.color})"></span>
            <span class="habit-name">
              {#if item.habit.emoji}{item.habit.emoji}{/if}
              {item.habit.name}
            </span>
            <span class="hint habit-status" class:overdue={(item.overdueDays ?? 0) > 0}
              >{formatDueStatus(item)}</span
            >
            <button
              type="button"
              class="toggle sync-button"
              title="Mark as done now"
              aria-label="Mark {item.habit.name} as done now"
              disabled={habitBusyId !== null}
              onclick={() => markHabitDone(item)}
            >
              {habitBusyId === item.habit.id ? "Saving…" : "✓ Done"}
            </button>
          </li>
        {/each}
      </ul>
      {#if habitError}
        <p class="hint error">Couldn't log: {habitError}</p>
      {/if}
    </section>
  {/if}

  {#if pairedDevicesLoaded && pairedDevices.length > 0}
    <section class="card paired-devices-card">
      <h2>Paired devices</h2>
      <ul class="paired-device-list">
        {#each pairedDevices as device (device.deviceId)}
          <li>
            <span
              class="paired-device-status"
              class:online={device.online}
              title={device.online ? "Online" : "Offline"}
            ></span>
            <span class="paired-device-name"
              >{deviceLabel(device.name, device.deviceId)} <span class="hint">({device.platform})</span></span
            >
            <span class="hint">Last synced: {formatLastSync(device.lastSyncAt)}</span>
            <!-- <label class="checkbox auto-sync-checkbox">
              <input
                type="checkbox"
                checked={device.autoSyncEnabled}
                disabled={autoSyncBusyId === device.deviceId}
                onchange={() => toggleDeviceAutoSync(device)}
              />
              Auto-sync
            </label> -->
            <button
              type="button"
              class="toggle sync-button"
              onclick={() => runDeviceSync(device)}
              disabled={syncingDeviceId !== null || !device.online}
              title={device.online ? "" : "Device is offline"}
            >
              {syncingDeviceId === device.deviceId ? "Syncing…" : "Sync"}
            </button>
          </li>
        {/each}
      </ul>
      {#if syncStatus === "success"}
        <p class="hint saved">{syncMessage}</p>
      {:else if syncStatus === "error"}
        <p class="hint error">{syncMessage}</p>
      {/if}
    </section>
  {/if}
</div>

<style>
  .page {
    padding: 24px;
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 20px;
    max-width: 1200px;
    margin: 0 auto;
    /* Grid items default to min-width: auto, which lets an oversized child
       (e.g. a <select> whose intrinsic sizing doesn't shrink the way
       max-width:100% below expects) force this whole track -- and the
       viewport -- wider than the screen instead of respecting the 1fr
       track. min-width: 0 on .card is the actual fix; overflow-x here is
       just the safety net so that can never show as a horizontal scrollbar
       on a device where some future child hits the same trap. */
    overflow-x: hidden;
  }

  /* Large windows: scale the type/padding up alongside the wider cap so the
     cards fill the space instead of floating in it. min-width only, so small
     windows and Android keep the base sizes (the max-width: 600px block below
     still wins there). */
  @media (min-width: 1200px) {
    .page {
      padding: 32px;
      gap: 28px;
    }

    .card {
      padding: 32px;
    }

    .label,
    .sub,
    .hint,
    .permission-button,
    .sync-button {
      font-size: 14px;
    }

    .big {
      font-size: 64px;
    }

    h2 {
      font-size: 18px;
    }

    .toggle,
    .pomodoro-select {
      font-size: 16px;
      padding: 12px 20px;
    }

    textarea {
      font-size: 16px;
      padding: 12px 14px;
    }

    .paired-device-name,
    .event-title {
      font-size: 16px;
    }

    .event-day {
      font-size: 13px;
    }

    label.checkbox {
      font-size: 15px;
    }
  }

  @media (max-width: 600px) {
    .page {
      grid-template-columns: 1fr;
      padding: 16px;
      gap: 16px;
    }

    .controls-row {
      flex-direction: column;
      gap: 14px;
    }
  }

  .card {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 14px;
    padding: 24px;
    /* See .page's comment above -- without this a grid item won't shrink
       below its content's intrinsic width, which is what let a wide child
       push the page past the viewport edge. */
    min-width: 0;
  }

  .timer-card {
    text-align: center;
  }

  .label {
    text-transform: uppercase;
    letter-spacing: 0.08em;
    font-size: 12px;
    color: var(--text-dim);
    margin: 0 0 8px;
  }

  .big {
    font-size: 48px;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
    margin: 0;
  }

  .sub {
    color: var(--text-dim);
    font-size: 12px;
    margin: 8px 0 20px;
  }

  .toggle {
    background: var(--accent-soft);
    color: var(--accent);
    border: none;
    border-radius: 10px;
    padding: 10px 16px;
    font-size: 14px;
    font-weight: 500;
    width: fit-content;
    max-width: 100%;
  }

  .toggle.off {
    background: var(--surface-2);
    color: var(--text-dim);
  }

  .pomodoro-select {
    background: var(--accent-soft);
    color: var(--accent);
    border: none;
    border-radius: 10px;
    padding: 10px 16px;
    font-size: 14px;
    font-weight: 500;
    font-family: inherit;
    cursor: pointer;
    /* Size to the selected option's text, not the widest option in the list.
       Where field-sizing isn't honored, the select falls back to sizing off
       its widest <option> (e.g. "Mode: Concentration" vs "Mode: Normal") --
       min-width: 0 is what lets max-width: 100% actually clamp that back
       down instead of the select forcing its flex/grid ancestors wider than
       the viewport. */
    field-sizing: content;
    width: fit-content;
    min-width: 0;
    max-width: 100%;
  }

  .pomodoro-select.off {
    background: var(--surface-2);
    color: var(--text-dim);
  }

  .controls-row {
    display: flex;
    align-items: center;
    justify-content: center;
    flex-wrap: wrap;
    gap: 12px;
    min-width: 0;
  }

  .mode-row {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 8px;
    flex-wrap: wrap;
    min-width: 0;
  }

  .mode-label {
    font-size: 14px;
    font-weight: 500;
    color: var(--text-dim);
  }

  .info-btn {
    width: 22px;
    height: 22px;
    padding: 0;
    border-radius: 50%;
    border: 1px solid var(--text-dim);
    background: transparent;
    color: var(--text-dim);
    font-size: 12px;
    font-style: italic;
    font-weight: 600;
    line-height: 1;
    cursor: pointer;
  }

  .mode-help {
    text-align: left;
  }

  .media-toggle {
    display: block;
    margin: 14px auto 0;
  }

  .permission-button {
    display: block;
    margin: 8px auto 0;
    padding: 6px 12px;
    font-size: 12px;
  }

  h2 {
    margin: 0 0 12px;
    font-size: 15px;
  }

  textarea {
    width: 100%;
    box-sizing: border-box;
    background: var(--surface-2);
    border: 1px solid var(--border);
    border-radius: 10px;
    color: inherit;
    padding: 10px 12px;
    font-size: 14px;
    resize: vertical;
  }

  .hint {
    font-size: 12px;
    color: var(--text-dim);
    margin: 8px 0 0;
  }

  .hint.error {
    color: var(--danger);
  }

  .saved {
    color: #3a9d5d;
  }

  .error {
    color: #d9534f;
  }

  .paired-device-list {
    list-style: none;
    margin: 12px 0 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .paired-device-list li {
    display: flex;
    align-items: center;
    gap: 10px;
    flex-wrap: wrap;
  }

  .paired-device-status {
    width: 9px;
    height: 9px;
    border-radius: 50%;
    background: var(--border);
    flex-shrink: 0;
  }

  .paired-device-status.online {
    background: #3a9d5d;
  }

  .paired-device-name {
    font-size: 14px;
    flex: 1;
    min-width: 120px;
  }

  label.checkbox {
    display: flex;
    flex-direction: row;
    align-items: center;
    gap: 8px;
    font-size: 13px;
    color: var(--text);
  }

  label.checkbox input[type="checkbox"] {
    width: 16px;
    height: 16px;
  }

  .sync-button {
    padding: 6px 12px;
    font-size: 12px;
  }

  .card-header {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 12px;
  }

  .event-day {
    margin: 14px 0 6px;
    font-size: 12px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-dim);
  }

  .event-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .event-list li {
    display: flex;
    align-items: baseline;
    gap: 8px;
    flex-wrap: wrap;
  }

  .event-dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: var(--accent);
    flex-shrink: 0;
    align-self: center;
  }

  .event-dot.holiday {
    background: #3a9d5d;
  }

  .event-title {
    font-size: 14px;
    /* A long title wraps inside the card instead of widening the grid track. */
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .event-badge {
    font-size: 11px;
    padding: 1px 7px;
    border-radius: 999px;
    background: var(--surface-2);
    color: #3a9d5d;
    border: 1px solid var(--border);
  }

  .event-time,
  .event-location {
    margin: 0;
  }

  .habit-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .habit-list li {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .habit-dot {
    width: 10px;
    height: 10px;
    border-radius: 50%;
    flex-shrink: 0;
  }

  .habit-name {
    flex: 1;
    font-size: 14px;
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .habit-status {
    margin: 0;
    white-space: nowrap;
  }

  .habit-status.overdue {
    color: var(--danger);
  }
</style>
