# ARCHITECTURE.md

Module layout and ownership rules for oh-my-tab. Read this before adding a source file, moving a
responsibility between files, or wiring a new feature into an existing surface. It answers "which module
owns this?"; `docs/developer-notes-en.md` answers "how does that subsystem behave in detail?", and
`docs/design-style-en.md` is the normative style for anything the app draws.

The crate is Rust-only: AppKit, CoreGraphics, and ApplicationServices are reached through `objc2` FFI, there
is no Swift bridge and no Rust UI framework. `src/lib.rs` declares every top-level module; `src/main.rs` is a
thin bin that calls `run()`, and `run()` is the only place startup wiring, the single-instance lock, the smoke
process mode, and the run loop meet.

## Tree

Listed file by file rather than by glob, for the reason a glob states: it lets a new file join a directory
without anything naming it. When a file is added, renamed, or removed, change this tree in the same edit.

```text
src/
├── main.rs                      # thin bin: calls oh_my_tab::run()
├── lib.rs                       # module declarations + run(): startup wiring, instance lock, run loop
├── app_identity.rs              # bundle id / exec path / pid identity, shared by collector + icon cache
├── autostart.rs                 # launch-at-login through SMAppService
├── callback_guard.rs            # panic boundaries for Rust callbacks entered from C/ObjC
├── clipboard.rs                 # clipboard subsystem root: state, filter, history model, tests
│   └── clipboard/               # (see "Clipboard subsystem" below)
├── clipboard_highlight.rs       # clipboard text classification, code wrapping, display mapping
├── config.rs                    # Config: the TOML schema, per-field defaults, debounced persistence
├── demo.rs                      # dev-only ordered semantic-action playback (--demo=<TOML script>)
├── dev_backdrop.rs              # dev-only controlled backdrops for M2 pixel instruments
├── dev_flags.rs                 # argv-only development switches (never the environment)
├── dock_preview/                # Dock hover window previews (see below)
│   ├── mod.rs                   # public surface, main-thread orchestration, tick timer, e2e
│   ├── observer.rs              # Dock AX observer thread: selection, list frame, edge, health
│   ├── panel.rs                 # the preview NSPanel, cards, tooltip panel, capture fill
│   ├── windows.rs               # directed window collection, identity checks, sorting
│   ├── layout.rs                # pure card/panel/tooltip/transition geometry
│   ├── decisions.rs             # pure hover/close/tooltip/capture/press decisions
│   ├── peek.rs                  # pure hover-peek decisions: when to peek, and when NOT to restore
│   ├── dock_click.rs            # per-PID Dock press tap: dismiss on the press that starts a switch
│   └── reveal.rs                # keeps an auto-hidden Dock revealed while the panel is open
├── e2e_state.rs                 # --e2e-state JSON snapshot of internal state for tier M2
├── event_monitor.rs             # switcher shortcut matching (Cmd/Opt/Ctrl+Tab) over event_tap
├── event_tap.rs                 # shared CGEventTap leaf: types, FFI, semantic constants, start helper
├── ffi.rs                       # CF/CG declarations, pointer wrappers, NSString, color/layer helpers
├── finder_menu/                 # Finder context menu, directory module only (see below)
│   ├── mod.rs                   # root: start/shutdown/broadcast_model/terminals/extension status
├── glass.rs                     # shared rounded material backdrop for passive floating panels
├── hash.rs                      # the one FNV-1a 64 implementation
├── i18n.rs                      # t()/tf()/t_count(), locale tables, language switching
├── icon_cache.rs                # app-icon disk cache + in-memory LRU
├── input_monitor.rs             # Accessibility permission supervision for every global input tap
├── key_bindings/                # data-driven global keyboard bindings (see below)
├── keystroke_display/           # opt-in on-screen keystroke display (see below)
├── language_tolerance.rs        # stable inventory of what each locale's UI must tolerate
├── logger.rs                    # logging, rotation, retention
├── mem.rs                       # periodic memory sampler (footprint + app ledgers)
├── menu.rs                      # status-bar menu: item state, actions, title refresh
├── mouse.rs                     # mouse enhancement root: scroll modes, profiles, feature gate
│   ├── mouse/                   # event tap, devices, scrolling, smoothing, pointer, shortcuts (see below)

├── onboarding.rs                # first-run onboarding window
├── overlay.rs                   # switcher overlay root: statics, callbacks, show/hide/refresh, raise
│   ├── overlay/                 # cards, hover, cancel, card close, footer, panel keys (see below)
├── panel_actions.rs             # in-overlay action keys (⌘W/⌘M/⌘H/⌘Q) on the highlighted card
├── performance.rs               # scheduling/QoS helpers for latency-sensitive threads
├── pointer_locator.rs           # dim the desktop around the pointer until it moves
├── quick_actions.rs             # quick-action bodies behind the binding actions
├── restart.rs                   # controlled relaunch after Accessibility is restored
├── runtime_config.rs            # applies a config change to every live surface (change source + deltas)
├── scroll_indicator_math.rs     # pure scroll-thumb math shared by both custom indicators
├── scroller.rs                  # overlay-style scroll view handling (scroller-style re-tiling)
├── settings.rs                  # settings window root: SettingsUi, controls, live-apply, restore
│   ├── settings/                # pages, components, dispatch, sidebar, import/export (see below)
├── single_instance.rs           # instance lock (GUI launches share one; smoke processes do not)
├── skylight.rs                  # the one entry point for private-framework dlopen/dlsym
├── smoke_verdict.rs             # the M1 smoke verdict channel: PASSED/NOT RUN plus the check count
├── space_groups.rs              # which desktop owns a fullscreen Space
├── space_swipe.rs               # synthetic Dock swipe used to commit a Space switch
├── space_transition.rs          # Space-change settling state shared by collection/refresh/capture
├── theme.rs                     # design tokens: colors, type scale, spacing, radii, durations
├── thumbnail.rs                 # window thumbnails: SkyLight capture, memory-only LRU, five producers
│   ├── thumbnail/               # capture, cache, pregen, summon, blank-frame (see below)
├── ui_coordinator.rs            # cross-surface refresh (theme/locale changes reach menu + overlay + settings)
├── ui/                          # shared UI mechanics used by more than one surface
│   ├── mod.rs
│   ├── corner_glyph.rs          # the corner-glyph button family (footer gear, picker header glyphs)
│   └── toast.rs                 # transient non-activating message shared by Finder-menu and settings feedback, with owned working-message restoration
├── update_notice.rs             # post-install "update installed" notification
├── updater.rs                   # Sparkle 2 integration, loaded dynamically
├── version_consistency.rs       # workspace release-version agreement (root Cargo.toml vs every member)
├── window_collector.rs          # switchable-window discovery + raising (see below)
│   ├── window_collector/
│   │   └── hidden_apps.rs       # main-thread hidden-app state cache + worker snapshot
├── window_management.rs         # Option+arrow tiling/moving window behaviours
├── window_refresh.rs            # window-snapshot refresh pipeline (merge, generation, apply)
└── window_server.rs             # WindowServer lifecycle/focus notification adapter
```

## Layering

The dependency direction is one-way; a cycle is a design error, not a style nit.

```text
config / i18n / theme / hash / ffi / event_tap / skylight      leaves
        ↓
clipboard / overlay / settings / thumbnail / mouse / window_collector
        ↓
runtime_config / ui_coordinator / menu / onboarding                orchestration
        ↓
lib.rs (run)                                                      wiring + run loop
```

- **Leaves** carry no policy: `ffi.rs`, `skylight.rs`, `event_tap.rs`, `hash.rs`, and `callback_guard.rs` are
  the pieces every subsystem would otherwise implement twice, and `config.rs`/`i18n.rs`/`theme.rs` are the
  three shared vocabularies (data, words, design tokens).
- **Subsystems** own their state and their windows. They may read leaves and `config`, never each other's
  internals; the few legitimate cross-surface actions go through `runtime_config.rs` (config deltas) or
  `ui_coordinator.rs` (theme/locale refresh), both of which call public refresh APIs rather than reaching in.
- **`theme.rs` does not read the configuration.** A snapshot (`ThemeInput`) is taken once per transaction —
  at the entry point, before any AppKit work — and passed down, so one render never observes two
  configurations and no leaf helper takes the lock. `ThemeInput::current()` is the transitional entry that
  still reads the global; the pure theme, layout and description layers must not call it.
- **The overlay's layout and view state is `AppState.layout`** (`overlay::SwitcherLayout`), not a set of
  statics. `with_tab_state` borrows the state mutably, so the rule is: take a short borrow to read the plan
  or update the state, **release it**, and only then run AppKit work and the callbacks it can trigger. A
  nested entry fails loudly rather than corrupting the state.
- `app_identity.rs` exists because `window_collector` and `icon_cache` otherwise formed a cycle; both depend
  on it one-way.

## Threads and the main thread

- AppKit views and every dynamically registered ObjC callback run on the main thread. Global input and device
  observers run on dedicated threads and marshal back to main; `performance.rs` keeps their QoS class honest
  for an accessory app.
- `callback_guard.rs` is the mandatory boundary for a Rust function entered from C or ObjC: a panic cannot
  unwind through `extern "C"`, so each callback shape has a conservative fallback.
- Raw pointer and CF lifetimes are preserved as the existing code has them: `ffi.rs` supplies the
  `Send`/`Sync` wrappers and `MainThreadSlot`s, and a slot is the sanctioned way to publish main-thread state
  to another thread. A cross-thread decision that must be read by a tap is published as one immutable snapshot
  (`panel_actions.rs`, `key_bindings::engine::SELF_FRONTMOST`) rather than a lock both sides share.
- Pure functions are the rule wherever a layout or timing decision can be asserted headlessly:
  `scroll_indicator_math.rs`, `overlay/cards.rs`'s layout helpers, `mouse/smooth/*`, `key_bindings/validate.rs`,
  `window_collector/window_state.rs`, `space_transition.rs`, and the frame helpers in `clipboard/model.rs`
  exist for that reason. A decision that a test re-derives is not tested at all.

## Switcher

- `overlay.rs` owns the overlay surface: statics, the card↔index map, show/hide/refresh, card building,
  theme application, and `activate_and_raise`.
- `overlay/cards.rs` builds and lays out cards (icon and thumbnail, greyed icons);
  `overlay/callbacks.rs` holds the keyboard-session state machine; `overlay/hover.rs` owns hit-testing, the
  hover tick, and deferred scroll hover; `overlay/cancel.rs` is click-outside and focus-loss dismissal;
  `overlay/card_close.rs` is the close-button pipeline (animation, async AX close, commit);
  `overlay/footer_settings.rs` and `overlay/panel_keys.rs` own the footer gear and the in-panel action keys.
- Dynamic card classes must not depend on Rust-side properties reached through `msg_send!`; use the existing
  card-index/key maps.
- `event_monitor.rs` matches the switching gestures and emits `GlobalEvent`; `event_tap.rs` is the shared tap
  plumbing. `key_bindings/engine.rs` owns a separate session tap for every binding-driven shortcut, so the two
  never claim the same press (see `key_bindings/table.rs` for the precedence table).
- `window_refresh.rs` is the snapshot pipeline: request merging (summon wins), the background collector, the
  generation guard, and main-thread application (MRU merge, selection anchoring).

## Window collection and raising

- The **Accessibility window list is authoritative** for what may be switched to; stored AX titles are what
  activation uses. Presentation-only fallbacks belong in the UI layer, never in this module's answer.
- `window_collector/hidden_apps.rs` owns the hidden/visible state of running applications. The
  AppKit dynamic `NSRunningApplication.isHidden` is read only on the main thread, where the cache is
  seeded at startup and maintained from the Workspace hide/unhide/launch/terminate notifications; a
  worker consumes either one immutable per-pass `HiddenSnapshot` or, for the close transaction's
  rechecks, a bounded main-thread sample. A PID is trusted only with the process start time it was
  recorded against, so a recycled PID starts unknown.
- `window_collector/collect.rs` gathers per-PID AX windows (parallelizable); `raiser.rs` runs the AX phase on a
  dedicated thread under a generation guard; `raise.rs` performs exact per-window raising through SLPS private
  APIs; `skylight.rs` supplies window→Space membership, and a missing private symbol makes the caller fall back
  to its legacy policy instead of failing; `raise_diagnostics.rs` holds the pure decisions (which activation API,
  whether the target desktop was reached, how a raise ended); `space_state_probe.rs` is the state-matrix
  instrument and `window_state.rs` the pure decode of one window's state evidence.
- `window_collector/last_window.rs` owns "quit the app when this close was its last window". It is the one
  place that decides what counts as proof: a bounded pre-check before the close (the target is the app's
  only *user* window, where a user window is one shown on screen or reported minimized by Accessibility),
  and two fresh readings afterwards (the target is no longer on screen, no other user window is left).
  "User window" means shown on screen, reported minimized by Accessibility, or placed by the window
  server on another desktop (the up-front Space query); an app's own hidden surfaces are not user
  windows -- that is what lets an app which hides its window on close still quit, the same rule the
  reference implementations use. A hidden application and unreadable Space evidence both decline. Anything unreadable is `Unknown` and
  never quits; the quit itself is a normal `terminate` request to the retained, verified instance, sent
  from a worker after both surfaces published their own result. Both close surfaces call
  `close_and_maybe_quit`, so neither owns its own copy of the ordering.
- `[windows] excluded_apps` is enforced where candidates are PUBLISHED (`collect.rs`: the CG loop, the
  AX backfill and the directed refresh), never by pruning the AX query -- the AX maps carry the
  fullscreen evidence `native_fullscreen_cg_window_ids` needs. A change to the list is a
  candidate-policy change: `window_refresh::invalidate_collection_for_policy_change` discards the
  committed candidates and only a completed full pass clears the invalidation.
- `space_groups.rs`, `space_swipe.rs`, and `space_transition.rs` own Space bookkeeping: which desktop owns a
  fullscreen Space, how a switch is committed, and how long a Space change is considered settling.

## Dock preview subsystem

Optional (on by default) and independent of the switcher: hovering an application tile in the Dock
shows that app's windows as thumbnail cards above the Dock. The feature has no keyboard surface and
the panel never becomes the key or main window.

The one exception is the **hover peek** (`[dock_preview] peek_on_hover`, on by default): resting the
pointer on a card's body brings that window to the front, and leaving the PANEL gives the front back
to the application it was taken from. Moving between cards inside the panel re-targets the peek
instead of restoring first: the earlier rule ("leaving the card restores") made a slide from one
thumbnail to the next flash the application the user came from, which the user reported from a real
session on 2026-11-25. A re-target keeps the origin and only changes the raised window, so the same
application switches windows in place and a different one is activated directly. This cannot be a z-order trick. Measured on macOS 26 with a
probe outside this app (2026-11-24): the SLPS front-switch and the synthetic key click reorder
nothing while the target application is not active, and a window only comes above another
application once that application is ACTIVE. So a peek is one real app activation and the restore is
a second one, and every rule that keeps that safe is a pure decision in `dock_preview/peek.rs`:
what may be peeked (a body, not the title box or the close slot; not a minimized, hidden or
other-desktop window; never the application that is already in front), and above all when NOT to
restore (the user switched away themselves, our own window came forward, either end quit), because
a restore that runs after the user has moved on drags them back. The panel is re-ordered to the
front after each peek so it stays visible over the window it just raised.

- `dock_preview/observer.rs` owns the Dock's passive Accessibility subscription and tile sampling on
  one dedicated run-loop thread: it subscribes to `AXSelectedChildrenChanged` on the Dock's list
  element, reads the hovered tile (bundle, title, frame) and the list/screen frames, and publishes
  plain `DockEvent`s. The click action's bounded fresh hit-test in `dock_click.rs` is the one
  deliberate exception; it runs on a probe worker because it must answer inside the active tap's input
  budget. An
  auto-hidden Dock parks its list outside the screen, so the revealed state and the edge are part of
  the event; a 500ms re-read covers a missed notification, and a 2s health check rebuilds a
  subscription the Dock dropped (a Dock restart or UI rebuild invalidates the element silently).
- `dock_preview/mod.rs` is the only owner of the panel's lifetime on the main thread: it merges the
  observer's events, runs one 50ms tick (open delay, close grace, pointer zone, collector results),
  and keeps two generations — the observer session and the per-hover request. Collection, capture
  fills and animation completions are validated against those generations before they may touch the
  panel. Close and activation-click results are the deliberate exception: they are validated
  against the generation stored in the visible panel, because brushing a neighbour tile allocates a
  replacement hover request while the current panel intentionally stays on screen — and the click's
  generation is resolved under the panel lock with the row itself, so it names exactly the content
  the user saw. At commit the click re-checks under one panel read that the row is still there and
  not mid-close, since the worker's identity/presence validation can only cover the time before it
  answered. The peek adds a third: its raise
  runs on a worker and a fourth
  (`PEEK_GENERATION`) invalidates a raise whose peek was restored, replaced or forgotten meanwhile.
  The origin the peek took the front from is sampled on the main thread BEFORE that worker starts,
  and the switch itself goes through `overlay::activate_and_raise` — the same call the switcher's
  cards use.
- `dock_preview/windows.rs` collects one app's windows on a worker thread through
  `window_collector::collect_windows_for_dock_preview` (the switcher's admission policy widened to
  minimized, hidden and other-desktop windows, enforcing the union of `[windows] excluded_apps` and
  `[dock_preview] excluded_apps`). Each card
  carries the process identity (start time + identity key) so activation and close re-check that the
  target is still the app instance that was hovered.
- `dock_preview/panel.rs` builds one borderless non-activating `NSPanel` (status level, joins all
  Spaces, never key) with the shared glass backdrop, a flipped card host, and a passive tooltip
  panel. Cards do not paint their own surface and sit edge to edge: the panel's material is the
  surface, and a hovered card draws a brightness-only plate (a white wash slightly stronger than
  the plain hover background, plus a white hairline rim) -- the Windows-style "a little brighter
  than the unselected card" state, not an accent fill. Every card keeps one fixed height and takes the width of its own thumbnail (its
  WindowServer bounds aspect) -- the same rule the app switcher uses, so a portrait or wide window
  does not sit letterboxed in a card shaped for the average one; a row of mixed aspects stays
  edge to edge and the panel is as wide as its widest row. Cards show a captured
  frame when the shared thumbnail cache has one, an app-icon placeholder otherwise; the full title
  is shown only after the pointer rests on a truncated title's own box.
- `dock_preview/layout.rs` and `dock_preview/decisions.rs` are pure and headless-tested: the card
  grid, the panel's anchor on each Dock edge, the transition band, the pointer zones, the close and
  tooltip rules. The Dock preview's captures are bound to a capture epoch
  (`thumbnail::begin_dock_capture_epoch`), so a request from a replaced or disabled panel never
  reaches the system capture call.
- `dock_preview/reveal.rs` keeps an auto-hidden Dock on screen while the panel is open. It installs a
  listen-only per-PID event tap on the Dock, answers only the Dock's own `mouseExited` with a
  `CGEventPostToPid` `mouseMoved` at the Dock's screen edge, and posts a `mouseExited` back when the
  panel closes so the Dock hides again. The real cursor never moves and no other process sees the
  synthetic events; with the Dock pinned (auto-hide off) the keeper is not started at all.
- `dock_preview/dock_click.rs` closes the preview on the press that starts a switch, the way the
  Windows taskbar closes its thumbnail flyout. The panel sits above the tile without covering it, so
  the press belongs to the Dock. When none of the click actions is enabled the per-PID tap is
  listen-only and only reports `leftMouseDown`/`rightMouseDown` for that dismissal. When
  `frontmost_icon_click_action` is not `off`, `restore_minimized_on_icon_click` is on, or
  `cmd_right_click_quit` is on, the installation becomes an ACTIVE tap whose callback runs before
  delivery to the Dock. It still injects nothing and passes ordinary events through, but it may
  swallow one accepted Command+right-click so the Dock menu does not flash before the quit it was
  meant to replace. Pre-click evidence is gathered on shared probe workers inside a 3ms input
  budget; expired queued probes do not start AX IPC, Dock AX objects use bounded messaging timeouts,
  and a passive-tap fallback is used only for press dismissal, never for action evidence. Only an
  unmodified left down/up pair on the same tile, within a small travel and a 500ms bound, with the
  same anchor window still visible and the same click-settings generation, becomes a candidate. The
  main thread delays the commit briefly so the Dock's own activation/unhide completes, then a worker
  re-reads minimized state freshly (per-window transport failures are unknown, not false), restores
  minimized windows first when that switch is on, or hides/minimizes only a verified still-frontmost
  instance. Quick quit compares a fresh AX hit-test at the press position with the tile's application
  path, requires exactly one running instance of that bundle, verifies that instance's `bundleURL`,
  pid and process start time, excludes Finder, and only then suppresses the menu; timeout or
  ambiguity leaves the native click alone. Ordinary left-click actions remain cancellable by a
  newer Dock press, a settings change, a feature stop or an instance identity mismatch. Quick quit
  is different once its validation has committed: because the native menu has already been
  suppressed, the execution worker owns the request and later input/settings invalidation must not
  leave the interaction with neither menu nor quit; the verified terminate call still re-checks the
  exact process incarnation immediately before delivery. AX evidence and writes added for these
  actions run inside the same Objective-C exception boundary style as ordinary collection, with
  caller-owned CF objects held by guards so an exception degrades to missing evidence rather than a
  process crash or a leak. The press still latches the tile (`DISMISSED_TILE`) until the pointer
  leaves it or another app is reported, and `--e2e-state` publishes worker action results after they
  are marshalled back to the main thread.
- The panel has two layouts. At or under `[dock_preview]
  cards_per_row` (1..=16, default 6) it shows thumbnail cards, which WRAP into as many rows as the
  width needs: one row while they fit, more when they do not. Above the threshold it is a scrolling
  list of compact rows (icon, one line of 14pt title, a close slot that appears on the row's hover).
  Two overrides force the list regardless of count, both ahead of the threshold in priority:
  `[dock_preview] list_mode` (default false) is the user's explicit choice, and a missing Screen
  Recording permission degrades the panel to the same list because the cards would have no
  thumbnails to show. The capture pipeline admits the preview's jobs by their dock ticket rather
  than by the overlay's own display mode, so the cards capture whenever the permission allows even
  while the switcher overlay presents icons only. Flipping the switch drops the open panel through
  the same layout-change path a threshold edit uses, and the next hover recomputes the mode.
  Screen space decides how much of that layout is visible and how much can scroll, never which layout
  is used: a budget too small for a card row hides the panel, a wrapped card stack taller than the
  room under the Dock scrolls downwards, and a laptop screen showing a list scrolls it. The space
  chain is one derivation -- `space_budget` (towards the direction the panel grows, less
  `PANEL_MARGIN`) -> the glass area -> the viewport (the one `PANEL_PAD` subtraction) -> the row/card
  boxes -- and the minimum sizes are derived from the controls each layout must draw.
- Both layouts live in `container -> viewport (masksToBounds) -> content -> rows/cards`. Rows and
  wrapped card rows are created once at fixed content positions and a scroll moves the CONTENT view
  only, so an item can never be left drawn at an old position; the viewport is the single clipping
  boundary, which is why a half-clipped row or card row is hit exactly where it is drawn. A wrapped
  grid's scroll axis is vertical; sideways scrolling survives only for the pathological room where a
  single card cannot fit the width at its minimum. `pointer_zone` therefore bounds rows and close
  slots by the viewport but leaves the anchor tile, the transition band and the panel's own padding
  with their old meaning: resting on the icon, or crossing from it into the panel, is still "inside".
- A click resolves to a `HitTarget` (window identity plus the request epoch) in one panel read, and
  the dispatch runs after that read is released: the module re-enters itself for the app it belongs
  to. The close-in-flight state is judged in that same read, so a row whose close worker is already
  talking to its application refuses both activation and its close slot. As in the switcher, an
  accepted AX close removes the row or card immediately and only a refused close restores it. The
  commit or restore is applied only when the visible panel still owns the close's generation and the
  identified item is still pending, both checked in one panel read; a resize rebuild carries that
  pending state across the new view tree. When the commit empties the panel, that teardown is not
  treated as a departure or a Dock press: a pending open or in-flight collection for the tile the
  pointer has already moved to keeps its request generation. Window destruction evidence belongs to
  `window_collector/last_window.rs`'s quit decision, not to the panel's commit.
- The feature is gated by `[dock_preview] enabled` (default true). Disabling it through the settings
  switch stops the observer, hides the panel and its tooltip, and is exercised by the
  `--smoke-dock-preview` M2 runner; the child switches are frozen with it. A change to `cards_per_row`
  hides an open panel through the same runtime path, and the next hover opens with the new threshold.
  `--show-dock-preview=<bundle|pid>` opens the panel without a real hover for review and screenshots,
  and `--smoke-dock-room-h=<pt>` shrinks the room above a bottom tile so the runner can construct a
  list that must scroll instead of hoping one happens.

## Thumbnails

- Capture has two entry points, chosen by the window's extent: the private `SLSHWCaptureWindowList`
  (which clips a window to the display it is visible on) for a window fully inside the display set, and
  the runtime-resolved `CGWindowListCreateImage` for a window that lies partly outside every display, so
  the frame keeps the off-screen part. An unreadable display set or window bounds keep the private path;
  a frame that still comes back clipped is counted, never reported as complete. Frames live in a
  **memory-only LRU on purpose** — plaintext screen content under `~/Library/Caches` is a privacy risk.
- `thumbnail/capture.rs` is the queue and its single rate-limited worker plus focused prewarm, the capture
  entry points and the extent decision, and geometry retries; `thumbnail/cache.rs` the LRU core;
  `thumbnail/pregen.rs` the AX observer that pre-generates frames on window creation; `thumbnail/summon.rs`
  the summon-time refresh; `thumbnail/blank_frame.rs` detects blank frames from background-suspended
  WKWebView windows and supplies the frame sampling both the blank and the transparency tests use;
  `thumbnail/smoke.rs` is the M2 off-screen capture runner's app child.
- Thumbnails require Screen Recording and must degrade to icons/fallbacks without it. Keep layout helpers pure.

## Clipboard subsystem

Optional and off by default. `clipboard.rs` is the root: filter state, the entry model, history limits, and the
tests that assert the pure parts; `clipboard/` holds one file per responsibility:

```text
clipboard/
├── model.rs            # entries, grouping, filters, row/document geometry helpers
├── monitor.rs          # pasteboard change polling
├── pasteboard.rs       # pasteboard reads and writes
├── barcode.rs          # local QR recognition and payload classification
├── picker.rs           # the history overlay: window, rows, keyboard navigation
├── detail.rs           # the detail pane, header chrome, and the filter/options popover
├── drag.rs             # dragging the panel by any blank region
├── pin.rs              # the panel's "stays put" state, frozen height, deferred dismiss
├── paste_handback.rs   # the synthesized Cmd+V when the panel is pinned
├── search.rs           # search-field cell drawing and layout
├── text_style.rs       # text measurement and attributed-style helpers
├── notifications.rs    # pasteboard notification observers + the scroll capsules
├── image_cache.rs      # on-disk image bytes and preview cache
├── rich.rs             # the original RTF/HTML payload kept with a text entry
├── persist.rs          # encrypted history write, migration, load, purge
├── crypto.rs           # the on-disk envelope and the master key
├── keyring.rs          # where the master key comes from
├── keyring_acl.rs      # what the keychain item's ACL says about this build
├── storage.rs          # the session's storage state, its generation, and the purge transaction
└── smoke.rs            # isolated smoke mode (see "Testing")
```

- History is written **encrypted** (AES-256-GCM under a random key in the login keychain): the history TOML, the
  original image bytes, and both preview files. The key is never deleted; turning the switch off deletes the
  records instead, and `clear_on_quit` clears the history and cached images on an orderly exit.
- **Never fall back to plaintext.** When the key cannot be read the feature is *unavailable*: nothing is
  recorded (no in-memory fallback either), and the settings banner, the opened panel, and a system notification
  each say so. Deletion is a verified transaction — an unreadable record set, a failed delete, or an unrevoked
  purge marker blocks loading and writing rather than overwriting anything. See
  `docs/clipboard-encryption-plan.md`.
- A **text** entry keeps the original rich representation when the copy supplied one. The payload is one
  sealed object per content identity (SHA-256 over format tag and bytes) in the image cache directory, named
  `{sha256}.rich`, and the history file carries only the reference — never inline, because the TOML is
  re-serialized on every change. `public.rtf` is preferred over `public.html`, and `public.rtfd` (a directory
  that can carry attachments) is never captured. Only a **single-item** copy can pair its text with a payload:
  the pasteboard-level string concatenates every item's text, so a multi-item copy stays text-only. The newest
  copy decides — a copy without a payload (plain text, over the 256 KiB bound, unreadable, unstorable) clears
  the stored one, so a paste can never restore formatting from an earlier copy — except our own paste
  write-back, which keeps it. At paste time the text and the payload are published as ONE pasteboard item, and
  a missing or damaged payload degrades to a plain-text paste. Nothing renders or interprets the payload: it is
  stored and written back verbatim, so no remote reference inside HTML is ever fetched. On load a missing object
  keeps the entry's text; a present but unauthenticated one blocks the load like a damaged image object.
- QR recognition in copied images is local-only and enabled by default (`clipboard.recognize_qr_codes`): after
  the pasteboard boundary has been validated, a bounded background worker scans the original image bytes through
  the macOS Vision framework and applies the result back by cache generation and per-hash epoch, so a deleted or
  replaced entry cannot be resurrected by a late scan. Only deduplicated verbatim payloads are persisted with the
  encrypted entry; openability, Wi-Fi parsing and the detail actions are derived at display time. Payloads never
  enter logs, never join a network, and open only an explicitly validated http/https, mailto or tel target when
  the user clicks the action.
- `clipboard/smoke.rs` switches the whole subsystem into an isolated session (fixed test key, per-process temp
  directory, no pasteboard observers) for **every** `--smoke-*` launch, so a smoke process never prompts for the
  keychain or records the developer's clipboard.
- UI chrome conventions here are the same as everywhere else: geometry comes from `model.rs` frame helpers, the
  palette from `theme.rs` through `clipboard_palette`, and anything drawn on a layer is asserted in the GUI
  smoke runner rather than only in pure tests.

## Settings

- `settings.rs` is the root: `SettingsUi`, control builders, window build/show, the live-apply dispatcher
  (every change writes the in-memory `CONFIG` and persists debounced), and restore-defaults.
- A page is **described before it is built**. The description and layout halves of
  `settings/page_view/` are pure: `page_view(&PageInput) ->
  PageView` produces one `RowSpec` per row (copy keys, control kind, an explicit `ControlId`, initial value,
  options, dependency, group, and its search entry as a value), `layout_rows` is the only layout computation
  (`RowLayout` frames from the page plus a `LayoutInput`), and `page_update_description` is the one
  field-to-value description both the refill and the in-place refresh consume. `page_widgets.rs` holds the
  copy widgets the renderer uses; it and `page_view/` are the page's two halves, description and drawing.
  `page_view/mod.rs` is now the module doc, the `mod` declarations and a facade re-exporting today's
  names (~360 lines); the code lives in one file per job. Each of these sits beside it: `smoke.rs` (the M2 runners and their
  fixtures), `rows.rs` (the row constructors a description writes rows with), `update.rs` (the one
  field-to-value description the refill and the in-place refresh consume), `render.rs` (applying a
  laid-out page to AppKit, registering each control's identity as it is created) and `bind.rs`
  (handing a built page's controls to the `SettingsUi` fields the dispatcher, the refill and the
  freeze lists read), `build.rs` (building one page: description, layout, render, publish) and
  `layout/` (`mod.rs` measures rows and boxes, `place.rs` decides where each row goes), `model.rs`
  (the description types: what a page is) and `identity.rs` (which control each pointer is, and the
  page-scoped buffer that fills the table only after the whole page built). The rendering half is
  AppKit; the description and layout halves are pure. **One
  file per page** sits beside those (`switcher.rs`, `general.rs`, `mouse.rs`, `clipboard.rs`, `gestures.rs`,
  `about.rs`, `keystroke_display.rs`, `finder_menu.rs`, `key_bindings.rs`, `dock.rs`), so a page can be written on its own.
  `excluded_apps.rs` is the one card three pages share (the Gestures, Switcher and Dock exclusion
  lists), so their rows, copy rules and Remove semantics cannot drift apart.
- **Every settings page is described.** `page_builder.rs` is now one ~20-line entry point per page: it
  captures a `PageInput`, calls `build_page` and publishes (or falls back to `empty_page`). A page that
  needs something the description cannot carry states it in `PageHooks`: `before_page` for a page-drawn
  header, `extra_row` for a control whose value or identity is not a `ControlField` (a device list, a
  fractional slider, a shortcut recorder), `after_page` for a block of its own (the mapping table, the
  update band). Those hooks are the only place a page touches AppKit, and they hand the legacy
  `SettingsUi` fields their controls.
- `ControlTable` (on `SettingsUi`) is the control-to-identity mapping, produced while the page is built by a
  `PageRegistrations` buffer that validates the whole page before it replaces the old entries: a duplicate
  identity aborts the build and leaves the old views and the old mapping together. `dispatch.rs` asks the
  table and nothing else: every control registers its identity, a described row through the
  renderer and a control a page draws itself through `PageHooks` as it is built (`draw_mouse_row`
  does this for the Mouse page). There is no pointer comparison left to fall back to, so a control
  that stops registering behaves as one that does nothing -- the wiring tests report that as an
  unwired field rather than letting it pass.
- `settings/window.rs` + `settings/window/chrome.rs` own the window and its native classes; `sidebar.rs` the
  two-pane background; `page_builder.rs`/`page_canvas.rs` the page context, `build_page`/`publish_built_page`,
  and the vertical layout owner;
  `components.rs` the semantic `SettingsSection`/`SettingsCard`/`SettingsRow`/`SettingsControl`/`SettingsButton`
  family; `widgets.rs` the concrete control classes; `select.rs` the custom select; `tooltip.rs` the
  disabled-setting hint; `dispatch.rs` the control-event dispatch and dependent enable/refresh;
  `mapping.rs` the mouse-mapping rows and side-button recorder; `bindings.rs` the key-bindings page;
  `gesture_recorder.rs` the sample buffer behind an interactive gesture recording and the tap-thread hooks
  that feed it, `gesture_trigger_capture.rs` learning the trigger button for a gesture layer;
  `finder_menu_smoke.rs` the Finder Menu page's own M1 GUI smoke.
- Migrating a page to the description is one change: the `*_page_view` function, its `view_for` arm, the
  `build_<page>_page` body replaced by `build_page`/(`publish_built_page` | `empty_page`), and the page added
  to `refresh_migrated_pages_from` and `refresh_migrated_pages`. The old inline body is deleted in the same
  change — two construction paths for one page is the defect this split exists to remove.
- `restore.rs` is restore/reset, `portability.rs` is config import/export, `i18n`/`theme` reloads invalidate the
  cached window through `settings.rs`.
- Configuration is loaded **per field**: an invalid value falls back individually without discarding valid
  settings, and a runtime reload refreshes exactly the surfaces that changed (`runtime_config.rs`).
- Add a settings field through `docs/settings-field-checklist.md`: config struct, locale keys, page builder,
  dispatch table, runtime change flags, renderer. That chain is invisible to the type system because ObjC
  dispatch and the control-pointer tables are, so "where is this field read" is answered with `grep`.
- A `SettingsButton`'s `tag` **selects its hover/normal palette**; never carry an action id in `setTag:` — map
  the sender pointer to an action id instead, or the colour sticks after the pointer leaves.

## Finder context menu

`finder_menu/` is the root of the Finder right-click menu. The menu itself is drawn by a
**second binary in its own package**, `finder-ext/` (`oh-my-tab-finder-ext`, embedded as
`Contents/PlugIns/Oh-My-Tab-Finder.appex`): Finder Sync extensions must be sandboxed, so the
extension can create no file and launch no application. It is a renderer, and every privileged
action stays in the main app.

```text
finder_menu/
├── mod.rs                # root: what the module exposes (start/shutdown/broadcast_model/volume_list_changed/terminals/status)
├── volumes.rs            # which directories the extension monitors: boot volume + (opt-in) mounts
├── model.rs              # Config + locale + installed terminals -> the menu tree the extension draws
├── ipc.rs                # DistributedNotificationCenter bridge, host identity, click dispatch
├── actions.rs            # executes a click: new file / open terminal / copy paths / copy digests
├── format.rs             # the exact clipboard text: path layouts, sha256sum lines
├── new_file.rs           # Finder-style collision-safe file creation (O_EXCL, "Untitled 2")
├── hash.rs               # SHA-256 of the selected files, streamed on a worker
├── recovery.rs           # restores the extension's system election after our own app update
└── terminals.rs          # known terminals, install detection, per-terminal launch adapters

finder-ext/               # the sandboxed appex (own package: own entry point, own link args)
├── src/main.rs           # registers the principal class, then runs Foundation's NSExtensionMain
├── src/menu.rs           # model -> NSMenu, one ClickTemplate per item
├── src/roots.rs          # desired/applied directoryURLs set, versioned, boot volume as fallback
├── src/state.rs          # cached model, heartbeat/sync, selection paths, click forwarding
├── src/ffi.rs            # NSString/NSMenu/NSLog helpers (the app's ffi module is not linked here)
├── src/guard.rs          # panic boundary for the callbacks Finder enters
└── build.rs              # rerun-if-changed only; Info.plist and the bundle live in assets/ and the bundle script

crates/finder-protocol/   # the wire contract both sides compile against (serde types + size cap)
assets/FinderExtension/   # Info.plist and the sandbox entitlement the bundle scripts install
```

- **The system election is restored once, and only with evidence.** Replacing the app disables the
  extension; recovery.rs restores the election the user had enabled *before our own update*
  replaced the bundle. The evidence is a transaction recorded in Sparkle's install lifecycle (the
  SPUUpdaterDelegate hooks) carrying the expected target build; a manual replacement, a cancelled or
  skipped installation, a build mismatch and an unsupported election ('!') never restore anything.
  scripts/dev-restart.sh writes the same record before it replaces the dev bundle. The decision is
  pure; pluginkit runs on a worker with timeouts and only after a path-identity preflight. Never turn
  this into "enable it on every launch".
- **Channels are derived from the host bundle id** (`<bundle id>.finder.ext2app` / `.app2ext`), so the
  dev and release extensions can never talk to the other channel's app. Every message carries the
  host instance, so a click queued by a previous app process is dropped rather than executed
  against a config it never saw. Each menu item carries the instance and model version it was built
  from (in its `representedObject`), so a menu that outlives an app restart is rejected instead of
  being re-attributed to the new process.
- **Titles are localized in the app**, not in the extension: the model arrives with final strings.
  The extension therefore has no locale files and no user-visible text of its own.
- **The monitored directories are a set the app publishes, not something the extension chooses.**
  Finder only consults a Finder Sync extension inside the directories it declares, and a declared
  directory's subtree does not cross a filesystem boundary: `"/"` is the boot volume, so an external
  disk has no menu at all until its root is declared too. `volumes.rs` (app) computes
  `{"/"} ∪ mounted volumes`, gated by `finder_menu.external_volumes` (off by default, because
  declaring a volume makes Finder show this app's icon for it), and republishes on the workspace's
  mount/unmount/rename notifications. The set travels as a versioned message of its own, separate
  from the model, so an oversized model can never take volume coverage down with it; `finder-ext/src/roots.rs`
  keeps the desired and applied sets apart, drops a late message carrying an older version, installs
  a set the controller refused earlier, and falls back to the boot volume at startup and on `Quit`.
  The extension reports the set it actually installed back through `Sync`, which is the only
  observation of Finder's controller the app can get (`--e2e-state`'s `finder_menu_roots`).
- **The extension renders a model, not the config.** A menu already on screen therefore resolves
  its own items through `representedObject` (a `ClickTemplate`), and the app re-validates the action
  against the live config before doing anything — a settings change cannot turn a stale menu item
  into an action the user no longer allows.
- **The menu's selection filter and the click's paths come from one function.** `picked_urls(trigger)`
  is what both `selection()` and `selection_paths()` read, so the shape a menu was drawn for and the
  paths the app acts on cannot disagree (`Items` uses `selectedItemURLs`, every other trigger only
  `targetedURL`). A copy item's action states the shape it was built for — `CopyPath`/`CopySha256`
  for one item, `CopyPaths`/`CopySha256Many` for several — and the app refuses a click whose path
  count no longer satisfies it.
- **Only one item is ever stat-ed at menu time.** `SingleRegularFile` stats the one selected item;
  the multiple-selection digest items ask nothing and let the app skip whatever is not a regular
  file at click time, because a stalled volume must not hold Finder's menu open.
- **A click that cannot be delivered says so.** A click is one distributed notification capped at
  64 KiB. When the encoded click exceeds that (or an item has no path), the extension posts a small
  `ClickRefused` instead of dropping it, and the app shows a refusal bubble; the settings page states
  the limit under the master switch.
- **A protocol bump keeps the previous appex working.** The appex is replaced with the bundle but the
  process Finder started before the update keeps running, so the app answers a v2 `Sync` with the
  two single-selection items that process can decode. A hard cut would leave an empty menu until
  Finder restarted the extension.
- **Sign inside-out: the extension first, the app last.** `codesign --deep` on the app re-signs
  nested code and strips the extension's sandbox entitlement (measured — Finder then refuses to load
  it), and it seals the nested bundle by cdhash, so re-signing the extension afterwards invalidates
  the parent ("nested code is modified or invalid"). The bundle scripts therefore sign the appex with
  its entitlements, then sign the app *without* `--deep`; the parent records the extension by
  requirement and `--verify --deep --strict` still passes.
- **A registered extension is not a working one.** Finder starts the appex through launchd, and launchd
  caches a per-request instance (`<appex bundle id>.<uuid>`) pinned to the executable path it started.
  A worktree that is deleted leaves that instance pointing at nothing: every later request fails with
  "Missing executable detected", while PlugInKit still reports the extension as elected and the menu is
  silently empty. `scripts/lib/finder-extension.sh` (sourced by `scripts/dev-restart.sh`) removes only
  the instances whose pinned program no longer exists and that launchd reports idle, reaps this appex's
  own extension process after registering the new bundle, and restarts Finder only when that appex has
  no extension running (or `--reload-finder-extension` asks, because a restart closes every window).
  The host app's own instance and another appex's processes are never touched.
- Finder Sync is not a general Finder-UI hook: `directoryURLs` decides where the menu exists, and
  observing volume roots repaints their sidebar icons. The settings page tells the user where to
  enable the extension; the app never turns it on itself.

## Global input

- `event_tap.rs` is the shared tap leaf; `event_monitor.rs` (switcher), `key_bindings/engine.rs` (bindings),
  `mouse/event_tap.rs` (mouse) and `keystroke_display/tap.rs` (read-only key display) each run their own tap.
- `input_monitor.rs` supervises Accessibility permission for **all** of them: revocation closes a creation gate
  and disables the taps, restoration restarts them, and `restart.rs` handles the one case that needs a relaunch.

### Key bindings

One data-driven engine replacing the old per-feature hotkey code: `engine.rs` owns the session tap,
`table.rs` the immutable lookup table the tap reads, `trigger.rs` the chord/double-tap triggers, `action.rs` the
action registry, `execute.rs` main-thread execution, and `validate.rs` the pure validation (conflicts included).
`quick_actions.rs` and `window_management.rs` now hold only **bodies** an action can run.

### Keystroke display

Opt-in. `tap.rs` reads key events (queued, never logged), `state.rs` is the pure badge state machine over virtual
time, `panel.rs` the non-activating keycap panel and its timer, `mapping.rs` key labels and a main-thread layout
cache, `hover.rs` the pure "keep the active panel visible" state, and `secure.rs` Secure Input polling plus a
short-lived Accessibility cache. **Never log key text**; `--e2e-state` includes badges only when asked for.

## Mouse

`mouse.rs` is the root; profiles match by VID/PID. `mouse/event_tap.rs` is the mouse tap (separate from the
switcher's), `device.rs`/`ffi.rs` the IOHID reverse lookup — `device.rs` runs every slow IOHID step on one
worker (the **device lane**) and publishes an immutable snapshot that the tap and the settings page read, so
neither touches the registry, `resolve.rs` config resolution ("All Mice" merged
with per-device profiles), `scrolling.rs` the scroll modes, `smooth/` the pure LinearMouse-derived wheel engine
(`engine.rs`, `delivery.rs`, `presets.rs`) plus `transformer.rs`, which posts from the tap's own run-loop thread,
`pointer.rs` pointer acceleration, `shortcut.rs` shortcut parsing/display, `keysim.rs` synthesized shortcuts,
and `system_action.rs` Dock/Exposé actions. Reconnects must reapply pointer settings.

`gesture/` is the mouse-gesture subsystem: `mod.rs` takes the press and decides what to do with it,
`engine.rs` the state machine and the decision it hands back to the tap, `recognizer.rs` a sample path
into an R/L/U/D sequence, `runtime.rs` the tap-thread runtime that owns the engine and the replay state,
`replay.rs` replaying a press that turned out to be a plain click, `recording.rs` interactive capture of
one drag, `executor.rs` running a matched target, `table.rs` the published binding table and the epoch
that revokes work in flight, `conflict.rs` gesture rows against the rest of the configuration,
`modifiers.rs` modifier ownership, `hud.rs` the click-through trail window, `session_state.rs` the
published state diagnostics and the settings page read, and `switcher.rs` ownership of a switcher
session a gesture opened.

## Text, theme, and shared UI

- Every user-visible string goes through `t()`/`tf()`/`t_count()` with keys in every locale under `locales/`;
  developer logs stay English; a raw key, config key, enum name, hex value, VID/PID or preset id must never reach
  the screen (`docs/design-style-en.md` §11).
- `theme.rs` holds the token set: semantic colors with contrast floors, the type scale (`FONT_SECTION_TITLE`
  12 … `FONT_PAGE_TITLE` 26, which is the 12/14/20/26 scale `docs/ui-refresh-plan-en.md` tracks), the 4px
  spacing grid (`4 8 12 16 24 32`, `docs/design-style-en.md` §spacing), the radius scale (`RADIUS_CONTROL` 8,
  `RADIUS_CARD` 12, `RADIUS_PANEL` 18 — the style document's 8/12/16 scale plus the 18 a tooltip or HUD uses
  and the 32 the clipboard sheet draws), the elevations, and the animation durations. Never put a literal color,
  size, radius, spacing or duration at a call site: add the token, document it, use it.
- `glass.rs` is the shared material backdrop for passive floating panels; `ui/corner_glyph.rs` the corner-glyph
  button family, so the footer gear and the picker header glyphs cannot drift apart; `scroller.rs` the
  overlay-style scroll handling; `scroll_indicator_math.rs` the pure thumb math both custom indicators share.
- Cards and rows are defined by border and surface, not shadow; hover and selection never change layout;
  every animated surface honours Reduce Motion.

## Dev, testing, and diagnostics modules

These exist for the gates, not for the product, and are linked into release unless a flag gates them:

- `e2e_state.rs` writes the `--e2e-state` JSON that tier M2 asserts on, because AX cannot express CALayer
  content or "which card is selected".
- `dev_backdrop.rs` pins a controlled backdrop for pixel instruments.
- `dev_flags.rs` is the **only** runtime switch channel, and it is argv-only: the app must never read the
  environment as configuration (a launchd job does not inherit the caller's shell, and a filter mistake once
  dumped the whole environment into a log).
- `language_tolerance.rs` is the inventory behind the language-tolerance checks.

## Where a change belongs

- Fix the module that already owns the responsibility; do not add a second copy next to it. If two surfaces
  share a mechanic, it belongs in `ui/`, `glass.rs`, `theme.rs`, or `scroll_indicator_math.rs` — not copied.
- A user-visible decision (a frame, a threshold, a layout rule) that can be pure **must** be, so a tier-A test
  can assert it; the view then only applies the answer. A number in a comment is a claim: give it a command or a
  test that reproduces it.
- A new subsystem gets a directory with a `mod.rs` root and files named by responsibility, not by size; a new
  file must be added to this tree.
- Layout and appearance follow `docs/design-style-en.md`; settings fields follow
  `docs/settings-field-checklist.md`; verification follows the tiers in `AGENTS.md` (`scripts/cargo-test.sh`,
  the `--smoke-*` GUI runners, `scripts/e2e/run-all.sh`, then `scripts/dev-restart.sh`).
