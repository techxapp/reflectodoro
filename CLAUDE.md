# Reflectodoro

A Pomodoro app whose real point is forcing a short self-reflection ("what did I do?") at the end of every break, enforced via a hard-to-dismiss overlay. Ships as signed releases for **Windows, macOS, Linux, and Android** (see "Android" below). **iOS** runs on the same stack (Phase 1: core mechanic, plus P2P LAN sync as of Phase 2 — see "iOS" below) but isn't distributed yet — no Apple Developer account, so it's installed from Xcode — and it can't enforce a break the way the other platforms do: iOS lets no app cover other apps or open itself, so a break reaches the user as a notification plus a Live Activity, and the overlay only appears once they open the app. The macOS build is currently unsigned/non-notarized (no Apple Developer account yet) and pauses media through the private `MediaRemote` framework, which needs **no permission at all** — an explicit, idempotent pause, though still not state-aware the way Windows'/Linux's query-then-pause is (MediaRemote's now-playing *getters* are entitlement-walled since macOS 15.4, so that's a hard ceiling, not a scope cut). The old Accessibility/post-event media-key path survives only as an automatic fallback and an opt-in Settings toggle, so on a normal install macOS now needs no TCC grant for anything. Alt-Tab/Win-key suppression is Windows-only plus X11-only-on-Linux — never on Linux-under-Wayland (a protocol-level limitation, not a scope cut), and has no equivalent on Android. macOS instead gets "kiosk mode" (`macos_overlay.rs`) — a different, permission-free mechanism (plain `NSWindowCollectionBehavior`/`NSApplicationPresentationOptions`, no Accessibility prompt) rather than a port of the Windows/Linux keyboard hook: blocking Cmd+Tab and keeping the overlay visible across every Space are always on, while hiding the menu bar/Dock is an opt-in Settings toggle, off by default — see "The overlay and its unlock formula", "Media pause-on-break", "Android", and "Not built yet / explicitly deferred" below. This build has no account/auth of any kind and no server or cloud service it depends on — every table lives in one local SQLite file per device. The one exception is **P2P LAN sync** (see below): a manual, opt-in, device-to-device feature that moves data directly between two paired devices on the same wifi network, with no third party or relay involved at any point. Beyond that, the only outbound calls are opt-in endpoints the user configures themselves: the break-screen Quote API, the local-LLM summary server, and the home screen's **calendar feeds** (see "Calendar events").

## Keeping this file current

This file drifts from the code easily — several sections have gone stale before (Android status, breakit's character set, where the media-pause toggle lives in the UI). The same goes for the area docs under `docs/dev/`, which hold the detailed feature descriptions (see "Read before changing code" below). **After any change that alters behavior described here or there** (a new platform capability, a moved/renamed UI control, a changed data model, a new deferred/not-deferred item, a new kill switch or gotcha), update the relevant `docs/dev/` file, or the relevant section of this file, in the same session/PR as the code change — don't let it wait for a later audit. When in doubt about whether a change is "major" enough to warrant an update, err toward updating; a short, accurate line beats a stale paragraph.

Keep this file small. Feature descriptions go in `docs/dev/`, not here. Add here only what must be known before anyone knows which area they're touching: a short rule that prevents a bug or data loss, a must-stay-in-step mirror, or an index line. A new area gets a new file and an index line; a moved or renamed section needs the index and any code comment pointing at it updated. Never pull those files in with `@` imports, which would load them into every session again. `docs/` is also the public site's root: `docs/_config.yml` keeps `docs/dev/` off it, so don't remove that exclusion.

## Keeping the landing page's development journey current

`docs/index.html` has a "Development journey" section: a vertical timeline (`.timeline`) summarizing real work from git history at **three tiers of granularity, newest first, that get coarser the further back you go**:

1. **Daily** — one `.timeline-entry` per calendar day, for each of the **last 7 calendar days** (today back 6 days) that has real commits. `.timeline-date` reads "*Weekday*, *Mon D*, YYYY" (e.g. "Friday, Sep 4, 2026").
2. **Weekly** — one `.timeline-entry` per ISO week (Monday–Sunday) for the **3 weeks immediately before** the daily tier's window. `.timeline-date` reads "Week of *start* &ndash; *end*, YYYY" (cross-month weeks read "Week of Aug 31 &ndash; Sep 6, 2026"; same-month weeks read just the day range plus one year, e.g. "Week of Aug 24 &ndash; 30, 2026").
3. **Monthly** — one `.timeline-entry` per calendar month for everything **before** the weekly tier's window. `.timeline-date` reads "*Month* YYYY" (e.g. "August 2026").

Each tier's entries sit under a `<p class="timeline-tier reveal">` label ("Last 7 days", "Previous 3 weeks", "Earlier" for the monthly tier) directly inside `.timeline`, in that order. **Omit a tier's label entirely if it has zero entries** (e.g. a young project has no monthly tier yet, as is currently the case here) — never render an empty placeholder.

**Whenever you make a commit (or a batch of commits in one session) that a user-facing changelog would care about** — new features, fixes, platform support changes, UI changes — update `docs/index.html` in the same session:

1. Recompute the tier boundaries from today's date (see the `currentDate` context): the last-7-days window, the 3 ISO weeks before it, and everything older than that.
2. **Aging out**: entries that have fallen out of a tier's window get folded into the next coarser tier rather than deleted — a day entry older than 7 days gets merged into its ISO week's weekly entry (removing the standalone day block); a weekly entry older than the 3-week window gets merged into its calendar month's monthly entry. When merging, theme-group the folded content into the coarser entry's existing bullets rather than concatenating lists — an entry should always read as one cohesive summary, never a per-commit or per-day log.
3. **Boundary week**: the ISO week containing the oldest day still in the daily tier will have some of its days already shown as their own day entries. Its weekly-tier bullets should summarize only the *other* days in that week (not duplicate what's already itemized under a day heading above) — but the `.timeline-date` label still shows the week's full Monday–Sunday range.
4. If today's commits belong to a day/week/month that already has a `.timeline-entry`, merge into it (same "fold by theme" rule as aging out). Otherwise insert a new `.timeline-entry` at the top of the relevant tier's block, with `class="timeline-entry reveal"` — `.reveal` is the page's scroll-in animation hook (its absence only skips the fade-in, it doesn't break anything).

Skip noise: "Bump version to X.Y.Z" commits and `Merge branch ...` commits are deliberately excluded — don't add them, and don't count them toward whether a day/week/month "has" activity. A day/week/month with no other commits gets no entry at all — never show a blank one.

Keep each entry to a handful of merged bullets, grouped by theme (e.g. "Android release: ...", "Fixed X, Y, and Z") rather than one bullet per commit — roughly 2-5 for a day, 4-8 for a week, and 4-8 for a month (a month covers much more, so pick the highlights rather than trying to fit everything). The existing entries in the file are the pattern to match.

Curate for a public/marketing audience, not a commit log: prioritize what a prospective user would notice (new features, user-facing fixes, platform/support changes). Condense purely internal work (CI/security hardening, code audits, refactors with no user-visible effect) into at most one summarizing bullet per entry rather than enumerating each fix. If covering everything that landed in a period would need more bullets than the cap above, that's a signal to cut to the highlights, not to expand past it.

## Stack

- **Shell**: Tauri 2.0 (Rust backend, `src-tauri/`)
- **Frontend**: SvelteKit (Svelte 5 runes) + TypeScript + Vite, `adapter-static` in SPA mode (`ssr = false` at the root layout)
- **Storage**: SQLite via `tauri-plugin-sql`, fully local — no server, no cloud, no serverless functions in this MVP
- Chosen deliberately over Electron+React Native: Tauri 2 supports Android/iOS from the same codebase. Android is now a real signed release target built on this (see "Android" below); iOS now builds and runs from the same codebase too (see "iOS" below).

## Run it

```
npm run tauri dev
```

Rust changes trigger a rebuild automatically. Capability/permission JSON changes (`src-tauri/capabilities/*.json`) also require a rebuild to take effect (they're compiled in via `tauri-build`, not read at runtime).

## App icon

Source lives in `design/`: `app-icon.svg` (a rounded hourglass with end plates, tilted 45° clockwise, in the Tauri mark's stroke-and-dot style, coloured with `docs/index.html`'s two brand gradients — `--brand`/`--brand-2` from the light theme on the upper bulb, from the dark theme on the lower) and `app-icon-monochrome.svg` (the Android 13+ themed-icon layer). Never hand-edit the generated PNGs under `src-tauri/icons/` or `gen/android/.../mipmap-*`; regenerate everything:

```
python design/render-icons.py                     # SVG -> PNG, via headless Chrome/Edge
npm run tauri -- icon design/icon-manifest.json   # every desktop, Android and iOS size
```

then copy `src-tauri/icons/128x128.png` → `static/favicon.png` and `src-tauri/icons/icon.ico` → `docs/favicon.ico`.

The Android adaptive-icon layers are rendered separately at a smaller scale (`ANDROID_SCALE` in `render-icons.py`) so the mark stays inside the 66dp-of-108dp circle every launcher mask is guaranteed to keep. The manifest's `android_fg_scale` would be the natural way to do this, but the CLI version in use ignores it (confirmed by measuring the output), so don't move the padding back into the manifest.

## Testing the break overlay

Waiting for a real `:25`/`:55` boundary to see an overlay change makes iterating
on break-screen behavior unusable. Two developer-only environment switches
(read in `lib.rs`, never exposed as settings — nothing should be able to turn
them on by accident on a real install):

| variable | effect |
|---|---|
| `POMODORO_FORCE_BREAK_ON_START=1` | `run_scheduler`'s first iteration opens a break regardless of the wall-clock grid. Since `npm run tauri dev` restarts the app on every Rust change, exporting this once gives **a break screen on every rebuild**. |
| `POMODORO_FORCE_BREAK_DELAY_S=16` | Delays that break, so you can arrange the screen (e.g. put another app into full screen) first. Default 0. |
| `POMODORO_FORCE_BREAK_MINUTES=2` | Floor on how long the forced break is held open. Default 2. Without it the break inherits the *real* slot's end, which can be seconds away — launch at `:29:55` and the overlay opens and closes before you can look at it. |

Only the first scheduler iteration is forced; the grid carries on untouched
afterwards, so this can't leave the app stuck in a permanent break. A break
forced during a work slot takes the start of the break *before* that slot as
its `current_slot_start`, so its reflection files under the previous `:00`/`:30`
work slot and overwrites it. Using the work slot's own start, as it once did,
filed reflections under `:05`/`:35` next to the real entries. Escape a
forced break the usual ways (the "Close (DEV)" button, or Cmd+Option+Shift+F12).

```sh
POMODORO_FORCE_BREAK_ON_START=1 npm run tauri dev
```

**`tools/macos-fullscreen-overlay-test/run-test.sh`** builds on those switches to
regression-test the one break-overlay behavior that has broken three times and
cannot be checked from inside the app: *does the overlay actually cover another
app's full-screen Space?* It stands up a second app in real fullscreen, fires a
forced break, and judges the result from `CGWindowListCopyWindowInfo(.optionOnScreenOnly)`
— the list of windows on the **active Space** — because every readback the app
itself can make (`isVisible`, `isOnActiveSpace`, `collectionBehavior`, `level`,
the activation policy) reported correct values throughout the last occurrence.
No permissions needed; ~40s; see that directory's README. **Run it after any
change to `macos_overlay.rs` or to how/when the overlay window is built**, and
if you change the harness, re-verify it still reports FAIL against the pre-fix
code — a test for this bug that can't fail is worse than none, since every naive
check passes on an ordinary desktop Space.

## Kill switches (must always work, tested explicitly)

These are desktop-specific (Windows/macOS/Linux); Android has no tray, no `Alt+F4`-style close, and no global-shortcut plugin (see "Android" below) — its enforcement relies on the OS's own notification/overlay-permission controls instead.

1. **Task Manager** (Ctrl+Shift+Esc on Windows; Activity Monitor / Cmd+Option+Esc Force Quit on macOS) — never blocked, by design.
2. **Tray → Quit** — `std::process::exit(0)`, deliberately *not* `app.exit()` or a window `.close()`, so it can't get caught by the overlay's close-requested prevention.
3. **Ctrl+Alt+Shift+F12** (Windows/Linux) / **Cmd+Option+Shift+F12** (macOS) — global shortcut, force-destroys the overlay, registered unconditionally (not just in dev builds). Platform-selected at runtime via `cfg!(target_os = "macos")` in `setup_dev_kill_switch` (`src-tauri/src/lib.rs`); the Settings UI label is driven by the `current_os` command so it always matches what's actually registered.
4. **Dev mode** (`cfg!(debug_assertions)` by default, override with `POMODORO_DEV_MODE=0/1`): shows a visible "Close (DEV)" button on the overlay. The Alt-Tab/Win-key/Cmd-Tab suppression hooks (`hook::install()`, and macOS kiosk mode's always-on tier) install unconditionally regardless of dev mode — dev and release builds now behave identically there — so the "Close (DEV)" button plus kill switch #3 (F12) are the way to escape the overlay while testing locally.
5. **Desktop-only: the reflection-save escape hatch.** If `saveReflection`/`mark_reflection_entered` fails twice in a row for the current overlay occurrence (a locked or full DB, most concretely), the overlay reveals a "Close break screen anyway" button (`src/routes/overlay/+page.svelte`). It calls `close_after_save_failure` (`commands.rs`), which is gated server-side on `OverlayState.save_failure_count` actually having reached that threshold — not reachable by a single direct `invoke` call the way `mark_reflection_entered` is, though (like every other command here) it's not a real boundary against a devtools-capable user. Exists so a genuinely broken DB write can't leave the user with no way out short of #1-#4 above; behaves like a force-close (no reflection recorded, no check-in opens).

## Rules that prevent bugs or data loss

Short form only. Read the linked doc before working near one of these.

**Database** ([data-model](docs/dev/data-model.md), [gotchas](docs/dev/gotchas.md))
- Never call `.add_migrations(...)` on tauri-plugin-sql again: it bricks every existing install.
- Editing `FULL_SCHEMA_SQL` alone changes new installs only, and existing ones then refuse to start. New tables go in `ADDITIVE_SCHEMA_SQL` plus the `EXPECTED_*` lists; a new column needs its own one-shot pass.
- Don't edit the SQL in `db_legacy_fixture.rs`.
- Every write needs `sql:allow-execute` (`sql:default` lacks it), or it silently no-ops.
- Every window label must be in a capability's `"windows"` array, or it gets zero permissions.
- App code never writes `rev`; triggers own it. A new synced table must be gated on the peer's `supported_tables`, or rows meant for an older peer are never re-sent.
- Device-local values never leave the device. `encryption_key_location`, `app_lock_*` and `calendar_sources` are excluded from export and import, `llm_summary_api_key` from export. P2P never syncs `app_setting`, `rev` or `app_id_hash`, and sync is always merge, never replace.

**Encryption and privacy** ([encryption](docs/dev/encryption.md), [logging](docs/dev/logging.md))
- Never log user content or secrets: reflections, check-ins, task lists, calendar URLs or titles, LLM input or output, quote bodies, keys, PIN or recovery code, the breakit challenge.
- Every encryption uses a fresh random nonce, never one derived from another column.
- Encrypted columns can't be filtered, sorted or compared in SQL.
- If encrypting fails, don't write plaintext and don't mark the reflection entered.
- Never auto-create a key over existing ciphertext, or overwrite an unreadable key file. Keep each platform's `keyring` backend named in `Cargo.toml`: without it the key goes to an in-memory mock and is lost on exit.
- A re-encryption pass must not touch `updated_at`.
- The quote attribution is the only user content rendered as HTML, and only through the sanitizer.

**Frontend and async** ([gotchas](docs/dev/gotchas.md), `best_practices.md`)
- Don't `void` a save: catch the failure, log it and show it.
- A Rust path that writes the task lists must emit `tasklist://updated` / `nottodolist://updated`.
- Start clock intervals before any `await` chain in `onMount`.
- App-wide event listeners go in `+layout.svelte`; route pages unmount on tab change and events are then dropped silently.
- Don't discard `Result`s from window/OS calls with `let _ =`; log the attempt and the outcome.

**Platforms**
- macOS ([overlay](docs/dev/overlay.md)): the overlay never uses real fullscreen; it must be created under the accessory activation policy; `set_size` before `set_position`. An invalid `presentationOptions` combination aborts the whole process. Never set `.disableForceQuit`. After changing `macos_overlay.rs` or how the overlay window is built, run the overlay test (see "Testing the break overlay").
- macOS media ([media](docs/dev/media.md)): don't retry the MediaRemote now-playing getters or use `kMRTogglePlayPause`. Keep the Accessibility check inside `pause_via_media_key`, or the default pause path silently skips.
- Windows ([gotchas](docs/dev/gotchas.md)): keep the `--disable-gpu` and `CalculateNativeWinOcclusion` WebView2 arguments, set before the first window is built.
- Android ([android](docs/dev/android.md)): no Rust->Kotlin call may run without an Activity (the process aborts). Never judge liveness by wall-clock age of something that sleeps on a monotonic clock. Keep `android:allowBackup="false"`. Keep night pause `#[cfg(target_os = "android")]`-gated: its setting seeds on everywhere.
- iOS ([ios](docs/dev/ios.md)): every Swift plugin method must resolve without touching the main thread. Never call `discoverP2pServices` from `.setup()` or a synchronous command. Keep `app_config_dir()` excluded from backups.
- Release builds keep `strip = "debuginfo"`, not `true`.
- Only *opening* a break is gated on `POMODORO_ENABLED`. Expiring and auto-closing an open overlay must stay outside that gate.
- Locks: `overlay` may be held while taking `breakit_config`, never the reverse.

## Must stay in step

Changing one side means changing the others.

| What | Places |
|---|---|
| Wall-clock grid and schedule modes | `grid.rs`, `src/lib/grid.ts`, `db.ts` (slot helpers), `native_overlay.rs` (`previous_slot_iso`), `BreakScheduling.kt`, `ios_schedule.rs` |
| Missed slots and line splitting | `db.ts`, `native_overlay.rs`, the hint in `native_overlay.html` |
| Break screen UI (built twice) | `src/routes/overlay/+page.svelte`, `native_overlay.html` |
| Quote minimum break length | `grid::break_qualifies_for_quote`, `breakQualifiesForQuote` (`grid.ts`) |
| Attribution sanitizer | `src/lib/sanitizeHtml.ts`, its port in `native_overlay.html` |
| Device-local setting keys | `calendar::SOURCES_KEY` / `CALENDAR_SOURCES_KEY`, `app_lock::DEVICE_LOCAL_SETTINGS` / `APP_LOCK_DEVICE_LOCAL_KEYS`, and the exclusions in `import.rs` and `exportAllData` |
| LAN discovery | `SERVICE_TYPE` (`p2p_sync.rs`) and `NSBonjourServices` (`gen/apple/project.yml`, without `.local.`); Android and iOS return the same JSON to `parse_discovered` |
| iOS | bump `breakContentVersion` when notification content changes; bump the widget extension's version in `project.yml` with the app's |

## Read before changing code

Read the matching file before changing that code; the details and the reasons live there, not here. The last column lists the section names, so a reference such as *see "Android" below*, here or in another doc, can be found.

| Changing | Read (`docs/dev/`) | Sections |
|---|---|---|
| `grid.rs`, `grid.ts`, `run_scheduler` (`lib.rs`), break/work boundaries, snooze, `presence.rs` | [scheduling.md](docs/dev/scheduling.md) | Core mechanic: wall-clock grid, not a rolling timer; Schedule modes (Normal / Concentration); Auto-pause on wake (desktop) |
| `overlay.rs`, `state.rs`, `hook.rs`, `macos_overlay.rs`, `breakit.rs`, `routes/overlay`, `native_overlay.rs`/`.html`, reflection saving | [overlay.md](docs/dev/overlay.md) | The overlay and its unlock formula; breakit: random challenge, not a fixed phrase; Collapsible Not To Do panel; Break-screen media control (macOS); Reflection field pre-fill; Coming next preview; Inactivity / merge behavior |
| `routes/entries`, bulk edit and presets, deleting a day | [entries.md](docs/dev/entries.md) | Bulk-editing reflections by time range; View all full-day view; Load errors and Delete this day's data |
| `media.rs`, media commands | [media.md](docs/dev/media.md) | Media pause-on-break |
| `screen_time.rs`, the screen time card | [screen-time.md](docs/dev/screen-time.md) | Screen time tracking |
| `fetch_quote`, the quote panel, `sanitizeHtml.ts` | [quote-api.md](docs/dev/quote-api.md) | Quote API (end-of-break panel) |
| `summarize_reflections`, the Summarize card | [llm-summary.md](docs/dev/llm-summary.md) | Daily reflection summary (local LLM) |
| `calendar.rs`, `calendarFormat.ts` | [calendar.md](docs/dev/calendar.md) | Calendar events (home Upcoming events card) |
| `routes/habits`, `habits.ts`, `habit`/`habit_log`, "Habits due" panels | [habits.md](docs/dev/habits.md) | Habit tracker |
| `app.css`, theme handling in `+layout.svelte` | [theme.md](docs/dev/theme.md) | Theme |
| `app_lock.rs`, `AppLock*.svelte`, PIN and recovery code | [app-lock.md](docs/dev/app-lock.md) | App lock (PIN) |
| `crypto.rs`, `key_store.rs`, key UI, or any read/write of an encrypted column | [encryption.md](docs/dev/encryption.md) | Encryption at rest |
| `db.rs`, the schema, `import.rs`, export, delete data, `app_setting` keys | [data-model.md](docs/dev/data-model.md) | Data model; Delete old entries / delete all data; Data export/import |
| `p2p_sync.rs`, discovery, pairing, any synced table | [p2p-sync.md](docs/dev/p2p-sync.md) | P2P LAN sync; Home-screen widget and per-device auto-sync |
| `gen/android`, `android_bridge.rs`, `native_overlay.rs`, Android notifications and alarms | [android.md](docs/dev/android.md) | Android |
| `ios-bridge`, `ios_schedule.rs`, `ios_bridge.rs`, `gen/apple` | [ios.md](docs/dev/ios.md) | iOS |
| log lines, `log_export.rs`, `system_info.rs`, or diagnosing a bug report | [logging.md](docs/dev/logging.md) | Debugging from production logs |
| capabilities, plugins, window and WebView behaviour, timers, release profile, or chasing a silent failure | [gotchas.md](docs/dev/gotchas.md) | Known gotchas already hit in this codebase |
| (read before building something that looks missing: it may be a known ceiling or deferred by decision) | [deferred.md](docs/dev/deferred.md) | Not built yet / explicitly deferred |

## Best practices

- Refer to `best_practices.md` (repo root) for the Tauri/Svelte async-and-race-condition checklist — treat `invoke`/`listen`/Svelte reactivity as concurrent and unordered, check it before and after touching async code.
- Try to make variable values configurable wherever feasible and appropriate.
- Update this file (`CLAUDE.md`) or the matching `docs/dev/` file alongside any major change — see "Keeping this file current" at the top.
