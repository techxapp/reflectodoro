<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { invoke } from "@tauri-apps/api/core";
  import { listen, type UnlistenFn } from "@tauri-apps/api/event";
  import { error as logError, info as logInfo } from "@tauri-apps/plugin-log";
  import {
    findMissedSlots,
    saveReflection,
    splitReflectionForSlots,
    getLastReflectionText,
    getTaskList,
    saveTaskList,
    getNotToDoList,
    saveNotToDoList,
    localDateStamp,
    listenForTaskListUpdates,
    listenForNotToDoListUpdates,
    precedingWorkSlotStartIso,
    nextWorkSlotStartIso,
    getReflectionTextForSlot,
    getQuoteApiUrl,
    getQuoteApiAttribution,
    getDueHabits,
    addHabitLog,
    getOverlayDueHabitsEnabled,
    isKeyLockedError,
    KEY_STATE_EVENT,
  } from "$lib/db";
  import { formatDueStatus, timeHHMM, type DueHabit } from "$lib/habits";
  import { breakQualifiesForQuote } from "$lib/grid";
  import { sanitizeAttributionHtml } from "$lib/sanitizeHtml";

  interface OverlayState {
    open: boolean;
    reflection_entered: boolean;
    breakit_challenge: string;
    breakit_matched: boolean;
    breakit_limit_reached: boolean;
    time_expired: boolean;
    current_slot_start: string;
    break_end: string;
  }

  let overlayState = $state<OverlayState | null>(null);
  let devMode = $state(false);
  let reflectionText = $state("");
  let hasPrefill = $state(false);
  let breakitInput = $state("");
  let breakitShake = $state(false);
  // The early-exit code section starts collapsed on every break.
  let breakitOpen = $state(false);
  let taskListContent = $state("");
  let notToDoContent = $state("");
  // Not To Do panel collapse. Set when the list is loaded rather than derived
  // from the content, so deleting the last line while typing doesn't collapse
  // the field out from under the user.
  let notToDoOpen = $state(false);
  let missedSlots = $state<string[]>([]);
  // Habits due today (Habits tab, "every N days" target). Empty hides the
  // panel entirely. habitBusyId guards a double-tap on a row's check button
  // from writing two logs; dueGeneration discards a slow read that finished
  // after a newer one started.
  let dueList = $state<DueHabit[]>([]);
  let habitBusyId = $state<string | null>(null);
  let habitError = $state<string | null>(null);
  let dueGeneration = 0;
  let comingNextText = $state<string | null>(null);
  let quoteApiUrl = $state<string | null>(null);
  let quoteText = $state<string | null>(null);
  let quoteAttribution = $state<string>("");
  // Break-screen media control. Shown only where MediaRemote actually
  // resolved (macOS), since that's the only platform that can play/pause
  // another app's media from here without a permission.
  let mediaControlAvailable = $state(false);
  let mediaControlBusy = $state(false);
  // Cleared per break. Never says "Paused"/"Playing": whether the command
  // actually changed playback is genuinely unknowable (MediaRemote's
  // now-playing getters are entitlement-walled since macOS 15.4).
  let mediaControlSent = $state<string | null>(null);
  let mediaControlSentTimer: ReturnType<typeof setTimeout> | null = null;
  let nowTick = $state(Date.now());
  // Submit-path state: guards against a double-submit racing two INSERTs for
  // the same slot, surfaces a save failure instead of leaving the user
  // staring at a button that silently did nothing, and -- once the DB has
  // genuinely failed to accept the write more than once in a row -- offers a
  // way out of what would otherwise be a fullscreen, close-blocked,
  // Win-key-suppressing window with no working exit. See submitReflection.
  let isSubmitting = $state(false);
  let saveError = $state<string | null>(null);
  // Separate from saveError above (the reflection submit's own failure
  // state) -- this covers the Most Important Tasks / Not To Do panels'
  // independent debounced auto-save. Both used to be fire-and-forget with no
  // error handling anywhere in the app: a failed save left whatever was
  // typed visible in this textarea (it's just bound local state) while the
  // database row never changed, so the very next break -- a fresh overlay
  // load, doing its own independent read -- would show older content with
  // no trace of what happened. See +page.svelte's identical fix for the
  // full reasoning.
  let taskSaveError = $state<string | null>(null);
  let notToDoSaveError = $state<string | null>(null);
  let showEscapeHatch = $state(false);
  let closingAfterFailure = $state(false);
  // How much of the viewport the on-screen keyboard is currently covering.
  // Android's WebView doesn't reliably auto-scroll a focused input above the
  // keyboard the way native views do, so this pads the scroll area instead
  // (see updateKeyboardInset/scrollFieldIntoView below).
  let keyboardInset = $state(0);

  let unlisten: UnlistenFn | null = null;
  let unlistenTasks: UnlistenFn | null = null;
  let unlistenNotToDo: UnlistenFn | null = null;
  let unlistenKeyState: UnlistenFn | null = null;
  let taskSaveTimer: ReturnType<typeof setTimeout> | null = null;
  let notToDoSaveTimer: ReturnType<typeof setTimeout> | null = null;
  let tickInterval: ReturnType<typeof setInterval> | null = null;

  const promptLabel = $derived(
    missedSlots.length > 1 ? `last ${missedSlots.length} pomodoros` : "last 1 pomodoro",
  );

  /** Non-null once `reflectionText` splits cleanly into one line per missed slot -- lets the UI
   * preview, before submit, whether saveReflection (db.ts) will split this text across the
   * missed slots or (the fallback, whenever the line count doesn't match) write it whole into
   * every one of them. */
  const splitPreview = $derived(
    missedSlots.length > 1 ? splitReflectionForSlots(reflectionText, missedSlots) : null,
  );

  const remainingSeconds = $derived.by(() => {
    if (!overlayState?.current_slot_start) return 0;
    // `break_end` comes from Rust's slot end, so it tracks the active mode's break length.
    const end = new Date(overlayState.break_end || overlayState.current_slot_start).getTime();
    return Math.max(0, Math.round((end - nowTick) / 1000));
  });

  const remainingLabel = $derived.by(() => {
    const m = Math.floor(remainingSeconds / 60);
    const s = remainingSeconds % 60;
    return `${m}:${String(s).padStart(2, "0")}`;
  });

  const clockLabel = $derived.by(() =>
    new Date(nowTick).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }),
  );

  /** False for a blank list, or one holding only list markers ("1.", "-"). */
  function hasWrittenLine(text: string): boolean {
    return text
      .split("\n")
      .some((line) => line.replace(/^\s*(?:(?:\d+[.)]|[-*•+]|\[[ xX]?\])\s*)*/, "") !== "");
  }

  async function refreshCoverage() {
    if (!overlayState?.current_slot_start) return;
    missedSlots = await findMissedSlots(precedingWorkSlotStartIso(overlayState.current_slot_start));
  }

  /** "skip" (any case) or blank-after-trim reads the same as "nothing saved
   * yet" for display purposes -- mirrors import.rs's is_ignorable_entry and
   * native_overlay.rs's is_skip_only (Android's own copy of this same
   * check). */
  function isSkipOnlyText(text: string): boolean {
    const t = text.trim();
    return t.length === 0 || t.toLowerCase() === "skip";
  }

  /** Previews whatever's already saved (e.g. via the Entries page's bulk
   * edit, entered ahead of time) for the work slot that begins the moment
   * this break ends -- shown as "Coming next" below the submit button. Not
   * something a normal reflection submit would ever create for a future
   * slot, but nothing stops a row from existing there already. */
  async function refreshComingNext() {
    if (!overlayState?.current_slot_start) {
      comingNextText = null;
      return;
    }
    const next = nextWorkSlotStartIso(overlayState.current_slot_start);
    const text = await getReflectionTextForSlot(next);
    comingNextText = text !== null && !isSkipOnlyText(text) ? text : null;
  }

  /** Re-reads which habits are due today. Any failure -- a locked encryption
   * key included -- just hides the panel: it's a convenience, and an error box
   * on a break screen helps nobody. */
  async function refreshDueHabits() {
    const generation = ++dueGeneration;
    let next: DueHabit[] = [];
    try {
      if (await getOverlayDueHabitsEnabled()) next = await getDueHabits();
    } catch (e) {
      if (!isKeyLockedError(e)) void logError(`[overlay] due habits: ${e}`);
    }
    if (generation === dueGeneration) dueList = next;
  }

  async function logDueHabit(item: DueHabit) {
    if (habitBusyId !== null) return;
    habitBusyId = item.habit.id;
    habitError = null;
    try {
      await addHabitLog(item.habit.id, localDateStamp(), timeHHMM(), "");
      await refreshDueHabits();
    } catch (e) {
      void logError(`[overlay] log habit failed: ${e}`);
      habitError = e instanceof Error ? e.message : String(e);
    } finally {
      habitBusyId = null;
    }
  }

  /** Fetches a fresh quote from the user-configured Settings endpoint
   * (app_setting.quote_api_url) whenever a new break starts -- a blank URL
   * (feature off) or any fetch failure both just leave quoteText null, so
   * the panel stays hidden rather than showing an error on the break screen.
   * The fetch itself runs in Rust (fetch_quote, commands.rs), not a webview
   * fetch(), to sidestep third-party CORS -- see that command's doc comment. */
  async function refreshQuote() {
    if (!quoteApiUrl) {
      quoteText = null;
      return;
    }
    // Concentration mode's 1-minute break is too short to read a quote in --
    // hide the panel *and* skip the outbound request entirely for it (see
    // breakQualifiesForQuote / grid::MIN_QUOTE_BREAK_MINUTES).
    if (
      overlayState &&
      !breakQualifiesForQuote(overlayState.current_slot_start, overlayState.break_end)
    ) {
      quoteText = null;
      return;
    }
    try {
      quoteText = await invoke<string>("fetch_quote", { url: quoteApiUrl });
    } catch {
      quoteText = null;
    }
  }

  /** Pre-fills (never saves) the reflection field with the last entry saved
   * to the DB, so the user has something to glance at/edit rather than a
   * blank box -- skipped once a reflection has already been submitted for
   * this slot, since the textarea goes read-only at that point anyway. */
  async function prefillReflection() {
    if (!overlayState || overlayState.reflection_entered) return;
    const last = await getLastReflectionText(
      precedingWorkSlotStartIso(overlayState.current_slot_start),
    );
    reflectionText = last ?? "";
    hasPrefill = last !== null;
  }

  async function submitReflection(e: Event) {
    e.preventDefault();
    if (!reflectionText.trim() || !overlayState || isSubmitting) return;
    // `missedSlots` starts empty and is only populated once refreshCoverage()
    // resolves (it always ends up containing at least the current slot) --
    // submitting before that finishes, or while a dropped overlay://state
    // event has left `current_slot_start` unset, would call saveReflection
    // with an empty array: zero rows written, yet the caller below still
    // flips reflection_entered as if it had succeeded.
    if (missedSlots.length === 0) return;

    isSubmitting = true;
    try {
      await saveReflection(missedSlots, reflectionText.trim());
      overlayState = await invoke<OverlayState>("mark_reflection_entered");
      saveError = null;
      showEscapeHatch = false;
    } catch (err) {
      // Surfaced instead of left as an unhandled rejection: without this,
      // clicking Submit on a save failure did nothing visible at all, and
      // the only ways out of the (fullscreen, close-blocked, Win-key-
      // suppressing) overlay were the F12 kill switch -- which Settings
      // lets users disable -- or Task Manager. reflection_entered is never
      // set here, so the overlay correctly stays locked; the button stays
      // enabled so the user can just retry once whatever's wrong (a locked
      // DB, usually) clears up.
      saveError = err instanceof Error ? err.message : String(err);
      try {
        const failureCount = await invoke<number>("report_reflection_save_failure");
        showEscapeHatch = failureCount >= 2;
      } catch {
        // If even reporting the failure fails (Rust command invocation
        // itself is down, not just the DB write), fall back to offering the
        // escape hatch straight away rather than leaving no way out at all.
        showEscapeHatch = true;
      }
    } finally {
      isSubmitting = false;
    }
  }

  /** Last resort once retrying has genuinely not worked (server-gated -- see
   * commands.rs's close_after_save_failure, which refuses this until at
   * least two reported failures). Closes the break screen without a saved
   * reflection, same as the F12 kill switch or dev force-close. */
  async function closeAfterSaveFailure() {
    closingAfterFailure = true;
    try {
      await invoke("close_after_save_failure");
    } catch (err) {
      saveError = err instanceof Error ? err.message : String(err);
    } finally {
      closingAfterFailure = false;
    }
  }

  function updateKeyboardInset() {
    const vv = window.visualViewport;
    if (!vv) return;
    keyboardInset = Math.max(0, window.innerHeight - vv.height);
  }

  /** Gives the on-screen keyboard's resize/animation a moment to start
   * before scrolling -- scrolling immediately on focus can land at the
   * pre-keyboard scroll position instead of the post-keyboard one. */
  function scrollFieldIntoView(e: FocusEvent) {
    const el = e.currentTarget as HTMLElement;
    setTimeout(() => el.scrollIntoView({ block: "center", behavior: "smooth" }), 150);
  }

  function blockPaste(e: ClipboardEvent) {
    e.preventDefault();
  }
  function blockDrop(e: DragEvent) {
    e.preventDefault();
  }
  function blockContextMenu(e: MouseEvent) {
    e.preventDefault();
  }

  async function onBreakitKeydown(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "v") {
      e.preventDefault();
      return;
    }
    if (e.shiftKey && e.key === "Insert") {
      e.preventDefault();
      return;
    }
    if (e.key !== "Enter") return;
    e.preventDefault();
    const val = breakitInput.trim();
    breakitInput = "";
    if (!val || !overlayState) return;
    const wasMatched = overlayState.breakit_matched;
    overlayState = await invoke<OverlayState>("breakit_attempt", { input: val });
    if (!overlayState.breakit_matched && !wasMatched) {
      breakitShake = true;
      setTimeout(() => (breakitShake = false), 300);
    }
  }

  function scheduleTaskSave() {
    if (taskSaveTimer) clearTimeout(taskSaveTimer);
    taskSaveTimer = setTimeout(() => {
      void saveTaskList(localDateStamp(), taskListContent)
        .then(() => (taskSaveError = null))
        .catch((e) => {
          const msg = e instanceof Error ? e.message : String(e);
          taskSaveError = msg;
          void logError(`[overlay] saveTaskList failed: ${msg}`);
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
          void logError(`[overlay] saveNotToDoList failed: ${msg}`);
        });
    }, 800);
  }

  async function devClose() {
    await invoke("dev_force_close");
  }

  // Two explicit buttons rather than one toggle, deliberately: the break
  // screen covers the player, so any assumed play/pause state would drift the
  // moment the user hit a hardware media key -- and a button that said
  // "Pause" while media was already paused would *resume* it, which is the
  // exact blind-toggle failure the MediaRemote path exists to avoid. Both
  // commands are idempotent, so neither can ever be wrong.
  async function sendMediaCommand(command: "play" | "pause") {
    mediaControlBusy = true;
    try {
      await invoke<boolean>(command === "play" ? "overlay_media_play" : "overlay_media_pause");
      mediaControlSent = command === "play" ? "Resume sent" : "Pause sent";
      if (mediaControlSentTimer) clearTimeout(mediaControlSentTimer);
      mediaControlSentTimer = setTimeout(() => (mediaControlSent = null), 2000);
    } catch (e) {
      // Never let a media failure disturb the break screen.
      void logInfo(`[overlay] media command failed: ${e}`);
    } finally {
      mediaControlBusy = false;
    }
  }

  onMount(async () => {
    devMode = await invoke<boolean>("is_dev_mode");
    // Gates on availability, not on the selected pause backend: MediaRemote
    // play/pause works regardless of which mechanism paused at break start,
    // so a user who forced the media-key fallback still gets a working
    // control here.
    try {
      mediaControlAvailable = (
        await invoke<{ mediaRemoteAvailable: boolean }>("get_media_pause_status")
      ).mediaRemoteAvailable;
    } catch {
      mediaControlAvailable = false;
    }
    quoteApiUrl = (await getQuoteApiUrl()) || null;

    // Listener attached BEFORE the fallback invoke below -- mirrors
    // checkin/+page.svelte's fix for the identical race (see its own
    // comment, citing best_practices.md race #2): Rust commits overlay
    // state before spawn_or_update_overlay ever emits "overlay://state" (see
    // overlay.rs), so once this listener is live, an emit that already fired
    // is still covered by the fallback invoke's read of that same, by-then
    // current state just below. The overlay used to attach this listener
    // *after* the fallback invoke, which left a gap an emit could land in
    // and be silently dropped -- concretely reachable during the ~6s webview
    // warmup a break entered while the app was booting waits through (see
    // wait_for_webview_warmup, lib.rs), leaving overlayState stuck at
    // OverlayState::closed()'s defaults (breakit_challenge: "", open:
    // false) with no breakit exit available for the rest of that break.
    unlisten = await listen<OverlayState>("overlay://state", async (event) => {
      const prevSlot = overlayState?.current_slot_start;
      overlayState = event.payload;
      void logInfo(
        `[overlay] event: open=${overlayState.open} slot=${overlayState.current_slot_start}`,
      );
      if (overlayState.current_slot_start !== prevSlot) {
        breakitInput = "";
        breakitOpen = false;
        saveError = null;
        showEscapeHatch = false;
        mediaControlSent = null;
        // The overlay window sits `hidden` between breaks (up to 25 minutes),
        // during which Chromium/WebKit can throttle this component's
        // setInterval-driven `nowTick` (background timer throttling) --
        // resyncing here the instant a break actually opens means the clock
        // and countdown are never left showing a stale value from before the
        // window was shown, regardless of how throttled the interval was.
        if (overlayState.open) {
          nowTick = Date.now();
        }
        await refreshCoverage();
        await prefillReflection();
        await refreshComingNext();
        // Most Important Tasks / Not To Do only ever change live via the
        // tasklist://updated/nottodolist://updated broadcast (see
        // listenForTaskListUpdates below) -- normally enough, but this
        // window is precreated once and can stay mounted for an entire
        // session, so if a broadcast was ever missed (a P2P sync or a file
        // import writes these tables directly from Rust with no broadcast of
        // its own) the textarea would keep showing whatever it last had
        // until the next one landed. Re-reading here on every new break
        // guarantees it's never more than one break behind, the same
        // freshness guarantee refreshComingNext/prefillReflection already
        // give the panels next to it.
        taskListContent = await getTaskList(localDateStamp());
        notToDoContent = await getNotToDoList(localDateStamp());
        notToDoOpen = hasWrittenLine(notToDoContent);
        habitError = null;
        await refreshDueHabits();
        // Same freshness reasoning as the task lists above -- a cheap local
        // read, re-run on every slot-start change so a Settings edit made
        // while this window sat precreated/hidden shows up on the next
        // break rather than needing an app restart.
        quoteAttribution = await getQuoteApiAttribution();
        // Unlike the calls above (cheap local DB reads, harmless to
        // re-run on every slot-start change including the close-triggered
        // one back to ""), this hits an external network API -- only worth
        // doing when a break is actually opening, not also when it closes
        // (current_slot_start resets to "" then too, via close_overlay's
        // OverlayState::closed()). Firing on both used to double the
        // request rate against whatever quote API the user configured.
        if (overlayState.open) {
          await refreshQuote();
        }
      }
    });

    overlayState = await invoke<OverlayState>("get_overlay_state");
    void logInfo(
      `[overlay] fallback invoke: open=${overlayState.open} slot=${overlayState.current_slot_start}`,
    );
    // Started immediately after the fallback invoke resolves -- deliberately
    // *before* refreshQuote below, which hits an external, user-configured
    // endpoint with a 5s timeout. This only runs once per app process
    // (onMount fires once; the overlay window is precreated and reused for
    // every break), but if that one run happens to land inside an
    // already-open break (e.g. app relaunched mid-break), a slow/unreachable
    // quote endpoint used to delay this interval's very first tick by up to
    // 5s, leaving the clock/countdown frozen that whole time.
    nowTick = Date.now();
    tickInterval = setInterval(() => (nowTick = Date.now()), 1000);

    await refreshCoverage();
    await prefillReflection();
    await refreshComingNext();
    // Same reasoning as the listener above: the overlay window is
    // precreated hidden at app startup regardless of break state (see
    // overlay.rs's precreate_windows), so this mount-time fallback runs on
    // every app boot, not just when a break is actually open -- only fetch
    // when it is.
    if (overlayState.open) {
      await refreshQuote();
    }
    taskListContent = await getTaskList(localDateStamp());
    notToDoContent = await getNotToDoList(localDateStamp());
    notToDoOpen = hasWrittenLine(notToDoContent);
    quoteAttribution = await getQuoteApiAttribution();
    await refreshDueHabits();

    // Habit names are encrypted, so a break that opened while the key was
    // locked has no list until the user unlocks it.
    unlistenKeyState = await listen(KEY_STATE_EVENT, () => void refreshDueHabits());

    unlistenTasks = await listenForTaskListUpdates((content) => {
      taskListContent = content;
    });
    unlistenNotToDo = await listenForNotToDoListUpdates((content) => {
      // Only when the list goes empty <-> non-empty, so an unrelated edit
      // doesn't undo a manual collapse/expand.
      const has = hasWrittenLine(content);
      if (has !== hasWrittenLine(notToDoContent)) notToDoOpen = has;
      notToDoContent = content;
    });

    window.visualViewport?.addEventListener("resize", updateKeyboardInset);
    updateKeyboardInset();
  });

  onDestroy(() => {
    if (mediaControlSentTimer) clearTimeout(mediaControlSentTimer);
    unlisten?.();
    unlistenTasks?.();
    unlistenNotToDo?.();
    unlistenKeyState?.();
    if (tickInterval) clearInterval(tickInterval);
    if (taskSaveTimer) clearTimeout(taskSaveTimer);
    if (notToDoSaveTimer) clearTimeout(notToDoSaveTimer);
    window.visualViewport?.removeEventListener("resize", updateKeyboardInset);
  });
</script>

<div class="overlay" style="--kb-inset: {keyboardInset}px">
  {#if devMode}
    <button class="dev-close" onclick={devClose}>Close (DEV)</button>
  {/if}

  <p class="clock">{clockLabel}</p>

  <div class="grid">
    <div class="main-col">
    <section class="panel primary">
      <p class="timer">{remainingSeconds > 0 ? remainingLabel : "Time's up"}</p>

      <h1>What did I do in the {promptLabel}?</h1>
      {#if missedSlots.length > 1 && !overlayState?.reflection_entered}
        <p class="hint">
          {#if splitPreview && splitPreview.length !== reflectionText.split("\n").filter((l) => l.trim()).length}
            Will save as {missedSlots.length} entries: earlier ones as Skip, the last {reflectionText.split("\n").filter((l) => l.trim()).length - 1} as your entries.
          {:else if splitPreview}
            Will save as {missedSlots.length} separate entries, oldest first.
          {:else}
            Tip: write {missedSlots.length} lines (one per pomodoro, oldest first) to log each
            separately -- otherwise this saves as one summary for all {missedSlots.length}.
          {/if}
        </p>
      {/if}
      <form onsubmit={submitReflection}>
        <textarea
          bind:value={reflectionText}
          placeholder="Write a couple of bullet points or type 'Skip' to skip it. "
          rows="4"
          disabled={overlayState?.reflection_entered}
          onfocus={scrollFieldIntoView}
        ></textarea>
        {#if overlayState?.reflection_entered}
          <p class="hint ok">Saved. Waiting on the other condition to finish the break.</p>
          {#if comingNextText}
            <p class="hint coming-next">Coming next: {comingNextText}</p>
          {/if}
        {:else}
          {#if hasPrefill}
            <p class="hint">Pre-filled with your last entry -- edit it or write a new one.</p>
          {/if}
          <button type="submit" disabled={!reflectionText.trim() || isSubmitting}>
            {isSubmitting ? "Saving..." : "Submit reflection"}
          </button>
          {#if comingNextText}
            <p class="hint coming-next">Coming next: {comingNextText}</p>
          {/if}
          {#if saveError}
            <p class="hint error">Couldn't save: {saveError}. You can try again.</p>
            {#if showEscapeHatch}
              <button type="button" class="escape-hatch" disabled={closingAfterFailure} onclick={closeAfterSaveFailure}>
                {closingAfterFailure ? "Closing..." : "Close break screen anyway"}
              </button>
              <p class="hint">Saving keeps failing, so this closes the break screen without recording a reflection.</p>
            {/if}
          {/if}
        {/if}
      </form>

      <div class="breakit">
        {#if overlayState?.breakit_matched}
          <p class="hint ok">Code matched.</p>
        {:else if overlayState?.breakit_limit_reached}
          <p class="hint">Emergency exit limit reached for today. Please wait for the timer instead.</p>
        {:else}
          <button
            type="button"
            class="collapse-toggle"
            aria-expanded={breakitOpen}
            onclick={() => (breakitOpen = !breakitOpen)}
          >
            <span>Close this window early</span>
            <span aria-hidden="true">{breakitOpen ? "▾" : "▸"}</span>
          </button>
          {#if breakitOpen}
            <label for="breakit-field">Type this code and press Enter</label>
            <p class="challenge">{overlayState?.breakit_challenge ?? ""}</p>
            <input
              id="breakit-field"
              type="text"
              autocomplete="off"
              spellcheck="false"
              enterkeyhint="done"
              class:shake={breakitShake}
              bind:value={breakitInput}
              onkeydown={onBreakitKeydown}
              onpaste={blockPaste}
              ondrop={blockDrop}
              oncontextmenu={blockContextMenu}
              onfocus={scrollFieldIntoView}
              placeholder="type the code above, then press Enter"
            />
          {/if}
        {/if}
        {#if breakitOpen || overlayState?.breakit_matched || overlayState?.breakit_limit_reached}
          <p class="hint">Reflection is still required either way.</p>
        {/if}
      </div>
    </section>

    {#if dueList.length > 0}
      <section class="panel habits-due">
        <h2>Habits due</h2>
        <ul class="habit-list">
          {#each dueList as item (item.habit.id)}
            <li class="habit-row">
              <span class="habit-dot" style="background: var(--habit-{item.habit.color})"></span>
              <span class="habit-name">
                {#if item.habit.emoji}{item.habit.emoji}{/if}
                {item.habit.name}
              </span>
              <span class="habit-status">{formatDueStatus(item)}</span>
              <button
                type="button"
                class="habit-log"
                title="Log it now"
                aria-label="Log {item.habit.name} now"
                disabled={habitBusyId !== null}
                onclick={() => logDueHabit(item)}
              >
                ✓
              </button>
            </li>
          {/each}
        </ul>
        {#if habitError}
          <p class="hint error">Couldn't log: {habitError}</p>
        {/if}
      </section>
    {/if}
    </div>

    <div class="side-col">
      <section class="panel side">
        <h2>Most Important Tasks Today</h2>
        <textarea
          bind:value={taskListContent}
          oninput={scheduleTaskSave}
          placeholder="1.&#10;2.&#10;3."
          rows="5"
          onfocus={scrollFieldIntoView}
        ></textarea>
        {#if taskSaveError}
          <p class="hint error">Couldn't save: {taskSaveError}. Retype the last change to try again.</p>
        {:else}
          <p class="hint">Auto-saves as you type.</p>
        {/if}
      </section>

      <section class="panel side">
        <h2>
          <button
            type="button"
            class="collapse-toggle"
            aria-expanded={notToDoOpen}
            onclick={() => (notToDoOpen = !notToDoOpen)}
          >
            <span>Not To Do Tasks Today</span>
            <span aria-hidden="true">{notToDoOpen ? "▾" : "▸"}</span>
          </button>
        </h2>
        {#if notToDoOpen}
          <textarea
            bind:value={notToDoContent}
            oninput={scheduleNotToDoSave}
            placeholder="1.&#10;2.&#10;3."
            rows="3"
            onfocus={scrollFieldIntoView}
          ></textarea>
        {/if}
        {#if notToDoSaveError}
          <p class="hint error">Couldn't save: {notToDoSaveError}. Retype the last change to try again.</p>
        {:else if notToDoOpen}
          <p class="hint">Auto-saves as you type.</p>
        {/if}
      </section>

      

      {#if quoteText}
        <section class="panel side quote-panel">
          <p class="quote-text">{quoteText}</p>
          {#if quoteAttribution.trim()}
            <p class="quote-attribution">{@html sanitizeAttributionHtml(quoteAttribution)}</p>
          {/if}
        </section>
      {/if}

      {#if mediaControlAvailable}
        <section class="panel side">
          <h2>Media</h2>
          <div class="media-buttons">
            <button
              type="button"
              class="media-button"
              disabled={mediaControlBusy}
              onclick={() => sendMediaCommand("pause")}
            >
              Pause
            </button>
            <button
              type="button"
              class="media-button"
              disabled={mediaControlBusy}
              onclick={() => sendMediaCommand("play")}
            >
              Resume
            </button>
          </div>
          {#if mediaControlSent}
            <p class="hint ok">{mediaControlSent}</p>
          {:else}
            <p class="hint">Reflectodoro can't know the exact status, so pick the one you want.</p>
          {/if}
        </section>
      {/if}
      
    </div>
  </div>
</div>

<style>
  :global(html, body) {
    margin: 0;
    height: 100%;
    background: #0b0b12;
  }

  .overlay {
    position: fixed;
    inset: 0;
    background: linear-gradient(160deg, #10111a 0%, #1b1c2b 100%);
    color: #f3f3f7;
    display: flex;
    flex-direction: column;
    align-items: center;
    font-family: Inter, Avenir, Helvetica, Arial, sans-serif;
    user-select: none;
    box-sizing: border-box;
    /* Scrollable rather than a hard-centered box: on a short/narrow phone,
       or once the keyboard opens, the reflection/breakit content can be
       taller than the viewport, and the mandatory reflection field must
       stay reachable either way. --kb-inset is set from JS (see
       updateKeyboardInset) since Android's WebView doesn't reliably shrink
       the layout viewport under an open keyboard the way it does for
       visualViewport. */
    overflow-y: auto;
    padding: calc(20px + var(--safe-top)) calc(20px + var(--safe-right))
      calc(20px + var(--safe-bottom) + var(--kb-inset, 0px)) calc(20px + var(--safe-left));
  }

  .dev-close {
    /* Fixed to the viewport, not .overlay's (scrollable) content box, so it
       stays put while the user scrolls to reach the submit button. */
    position: fixed;
    top: calc(12px + var(--safe-top));
    right: calc(12px + var(--safe-right));
    background: #b3261e;
    color: white;
    border: none;
    border-radius: 6px;
    padding: 6px 12px;
    cursor: pointer;
    z-index: 10;
  }

  .clock {
    position: fixed;
    top: calc(16px + var(--safe-top));
    left: calc(20px + var(--safe-left));
    margin: 0;
    font-variant-numeric: tabular-nums;
    font-size: 13px;
    letter-spacing: 0.04em;
    opacity: 0.55;
  }

  .grid {
    display: grid;
    grid-template-columns: 3fr 2fr;
    gap: 14px;
    width: min(1400px, 94vw);
    /* Vertically centers when it fits; unlike justify-content: center on
       the parent, margin: auto on a flex child keeps the top/bottom edges
       reachable by scroll once content is taller than the viewport. */
    margin: auto 0;
  }

  .panel {
    background: rgba(255, 255, 255, 0.04);
    border: 1px solid rgba(255, 255, 255, 0.08);
    border-radius: 16px;
    padding: 14px 28px;
  }

  /* A trailing paragraph's default bottom margin would otherwise stack on top
     of the panel's bottom padding, making it look taller than the top one. */
  .panel > :last-child,
  .breakit > :last-child {
    margin-bottom: 0;
  }

  .side-col,
  .main-col {
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  .collapse-toggle {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 12px;
    width: 100%;
    margin: 0;
    padding: 0;
    background: none;
    border-radius: 0;
    color: inherit;
    font: inherit;
    text-align: left;
  }

  .habit-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .habit-row {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .habit-dot {
    width: 10px;
    height: 10px;
    border-radius: 50%;
    flex: none;
  }

  .habit-name {
    flex: 1;
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .habit-status {
    font-size: 0.85em;
    opacity: 0.65;
    white-space: nowrap;
  }

  .habit-log {
    margin-top: 0;
    padding: 4px 12px;
    flex: none;
  }

  .quote-text {
    margin: 0;
    font-style: italic;
    line-height: 1.5;
    opacity: 0.85;
  }

  .quote-attribution {
    margin: 6px 0 0;
    font-size: 0.8em;
    opacity: 0.6;
  }

  .quote-attribution :global(a) {
    color: inherit;
  }

  @media (max-width: 600px) {
    .grid {
      grid-template-columns: 1fr;
      width: 100%;
      gap: 10px;
    }

    .side-col,
    .main-col {
      gap: 10px;
    }

    .panel {
      padding: 12px 20px;
    }
  }

  .timer {
    font-variant-numeric: tabular-nums;
    font-size: 14px;
    opacity: 0.7;
    margin: 0 0 8px;
  }

  h1 {
    font-size: 22px;
    margin: 0 0 16px;
  }

  h2 {
    font-size: 16px;
    margin: 0 0 12px;
    opacity: 0.85;
  }

  textarea,
  input {
    width: 100%;
    box-sizing: border-box;
    background: rgba(0, 0, 0, 0.25);
    border: 1px solid rgba(255, 255, 255, 0.15);
    border-radius: 10px;
    color: inherit;
    font-family: inherit;
    font-size: 14px;
    padding: 10px 12px;
    resize: vertical;
  }

  button {
    margin-top: 10px;
    background: #5865f2;
    color: white;
    border: none;
    border-radius: 8px;
    padding: 10px 18px;
    font-size: 14px;
    cursor: pointer;
  }

  button:disabled {
    opacity: 0.4;
    cursor: not-allowed;
  }

  .breakit {
    margin-top: 24px;
    padding-top: 14px;
    border-top: 1px solid rgba(255, 255, 255, 0.08);
  }

  .breakit .collapse-toggle {
    font-size: 13px;
    opacity: 0.8;
  }

  .breakit label {
    margin-top: 12px;
  }

  label {
    display: block;
    font-size: 13px;
    opacity: 0.8;
    margin-bottom: 8px;
  }

  .hint {
    font-size: 12px;
    opacity: 0.6;
    margin-top: 8px;
  }

  .hint.ok {
    color: #8fd19e;
  }

  .hint.error {
    color: #f2a3a3;
    opacity: 1;
  }

  .hint.coming-next {
    color: #f3f3f7;
    font-size: 14px;
    opacity: 0.85;
    margin-top: 20px;
  }

  .media-buttons {
    display: flex;
    gap: 8px;
  }

  .media-button {
    background: rgba(255, 255, 255, 0.1);
    border: 1px solid rgba(255, 255, 255, 0.2);
  }

  .media-button:hover:not(:disabled) {
    background: rgba(255, 255, 255, 0.16);
  }

  .escape-hatch {
    margin-top: 6px;
    background: rgba(255, 255, 255, 0.1);
    border: 1px solid rgba(255, 255, 255, 0.2);
  }

  .escape-hatch:hover:not(:disabled) {
    background: rgba(255, 255, 255, 0.16);
  }

  .challenge {
    font-family: "Cascadia Code", "Consolas", ui-monospace, monospace;
    font-size: 20px;
    letter-spacing: 0.12em;
    background: rgba(0, 0, 0, 0.35);
    border: 1px solid rgba(255, 255, 255, 0.15);
    border-radius: 8px;
    padding: 12px 14px;
    margin: 0 0 12px;
    word-break: break-all;
  }

  input.shake {
    animation: shake 0.3s;
    border-color: #e15b5b;
  }

  @keyframes shake {
    0%,
    100% {
      transform: translateX(0);
    }
    25% {
      transform: translateX(-6px);
    }
    75% {
      transform: translateX(6px);
    }
  }

  /* Large displays: the fixed small type/padding left the content floating in
     a sea of margin, so scale it up. Deliberately min-width only, so phones
     and small windows keep the base sizes. Must stay at the end of this
     stylesheet: these selectors match the base rules' specificity, so any
     base rule placed after it silently wins. */
  @media (min-width: 1200px) {
    .grid,
    .side-col,
    .main-col {
      gap: 18px;
    }

    .panel {
      padding: 18px 40px;
    }

    .timer {
      font-size: 17px;
    }

    h1 {
      font-size: 28px;
    }

    h2 {
      font-size: 19px;
    }

    label,
    .breakit .collapse-toggle {
      font-size: 15px;
    }

    textarea,
    input {
      font-size: 16px;
      padding: 12px 14px;
    }

    button {
      font-size: 16px;
      padding: 12px 22px;
    }

    .challenge {
      font-size: 24px;
    }

    .hint {
      font-size: 14px;
    }

    .hint.coming-next {
      font-size: 16px;
    }
  }
</style>
