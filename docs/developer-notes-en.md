# Development Notes

These notes cover issues that affect source builds and debugger-launched binaries, not users of Homebrew installations or packaged `.app` builds. The normal development path is `scripts/dev-restart.sh`; a bare `cargo run` is reserved for low-level diagnostics. The README links here for development-only issues.

## Floating panels: the panel/window rect contract, the outline and the elevation shadow

The three floating panels (the switcher overlay, the clipboard picker and the clipboard detail) draw a 1pt
`card_border` outline and, at the `high` level, an elevation shadow. Three things about that are easy to
break, so they are stated here rather than only in the code.

**Two rects, one meaning each.** A panel's *window* is larger than the panel: the window server clips
whatever exceeds a window's frame, and the shadow needs room outside the panel, so the window is the panel
rect padded by `theme::elevation_insets(level)`. The **panel rect is the semantic one**: layout,
hit-testing, the picker/detail group geometry, `PICKER_EDGE_MARGIN`, `clamp_into_visible`, the switcher's
size budget, the keystroke HUD's saved position and the `--e2e-state` geometry all mean the panel. Only
`setFrame:` gets the padded rect. `glass::set_panel_frame` / `animate_panel_frame` / `panel_frame_of` are
the only ways to convert, and every panel resize must go through them: a raw `setFrame:` with a panel rect
shrinks the window, which shrinks the material through its fixed autoresizing margins — measured, the
keystroke display's keycaps then overflowed their strip by 8pt, because they are laid out for the panel.
`panel_frame_of` returns the frame unchanged for a window with no remembered padding, so it is safe on
windows that never installed a backdrop.

**The padding is a measurement, not arithmetic.** `radius + |offset|` is where a layer shadow's core ends,
not where it reaches zero: padding by the radius alone left the tail 8 tone units dark at the window's
outermost ring. `theme::ELEVATION_SHADOW_TAIL_ALLOWANCE` is what the measurement asked for, and the
padding also comes out of the placement budgets and the visible-area clamp (a padded window that overflows
is constrained by AppKit, which *moves the panel* — measured, 26pt at the menu bar — instead of clipping
the shadow). `scripts/e2e/panel-edge.sh` is the command that reproduces the verdict.

**The shadow needs a carrier, and the carrier must not clip.** `masksToBounds` clips a layer's own shadow,
and every material sets it (glass's is load-bearing), so the shadow cannot live on the material layer. The
material is therefore a child of a carrier view, and the shadow is on a **raw `CALayer` sublayer** of the
carrier, never on a view's layer: AppKit reconfigures view-managed layers, and `addSubview:` was measured to
zero a view layer's `shadowOpacity` while leaving its radius — a shadow that silently renders nothing.
`CALayer.shadowPath` copies what it is assigned ("Upon assignment the path is copied", in Apple's own
header), and Core Animation holds CF-typed layer properties with CF ownership (Apple QA1565), so the path is
created, assigned and released in one place (`ffi::layer_set_rounded_shadow_path`) and the layer keeps its own
copy. The colour helpers on the same layer need no cache for the same reason. The
carrier itself must not clip (`masksToBounds = false`): the glass variants draw their edge outside the
glass's bounds, which is why the keystroke-display smoke now asserts *the host does not clip* directly
instead of the class proxy it used before (glass itself, or an `NSVisualEffectView`) — that proxy rejected
any non-masking host, the carrier included, while the property the original bug was about is the mask.

The carrier's `layout` recomputes the shadow path from its own bounds, and that hook is deliberate: the
panels resize *animatedly* (the picker and detail open and close, the switcher reflows as cards close), so
a path set at each resize call site would be right for the first and last frame only.

**The outline is a decoration view above the material.** One implementation for all three materials: the
material branches differ (frost carries a rounded mask image, glass clips itself) and `swap_backdrop`
migrates `content_parent`'s subviews, which is how a decoration would otherwise be carried into the new
hierarchy and leave a stale stroke behind. It overrides `hitTest:` to return nil, because it covers the
whole panel and would otherwise swallow every click meant for the panel's content.

**Development switches.** `--panel-outline=off|after:N` and `--panel-shadow=off|med|high|after:N` exist for
the M2 (e2e) measurements: each produces the counter-example frame the assertion diffs against, and `after:N`
does it inside one launch (a translucent material does not re-render identically across launches, so the
pair has to come from one). `--panel-shadow=off` removes the carrier entirely, which also makes it the
pre-carrier baseline for the blur-retention gate. None of them may be left running: `scripts/e2e/run-all.sh`
checks the running process for all of them, alongside `--panel-backdrop` and `--clipboard-blank-text`.

## Icons may be incorrect in development mode

When running the bare binary with `cargo run` for diagnostics, the overlay may occasionally show oh-my-tab's own card as an initial-letter placeholder instead of its application icon, and the problem may persist until the icon cache is cleared manually. The icon cache is keyed by bundle ID and uses the executable **mtime** as its invalidation fingerprint. Each development build relinks the binary and changes its mtime, invalidating the running instance's cache entry. Packaged `.app` builds are unaffected because the installed binary's mtime remains stable. For normal development runs, use `scripts/dev-restart.sh`; if the diagnostic binary shows this issue, use the *Clear Icon and Thumbnail Cache* menu item or delete `~/Library/Caches/oh-my-tab-icons/`.

## Mouse control may fail when launched from a debugger

When the app is launched in Debug mode through RustRover or another debugger, frequent mouse activity during startup may cause scroll reversal and per-device mouse settings to stop working. In that state, the app stops receiving mouse events, scrolling returns to the system default, and pointer-acceleration changes no longer apply until the app restarts. This issue has been observed with unsigned development builds launched by a debugger and appears related to macOS 26 restrictions on HID-layer event monitoring. Packaged `.app` builds and binaries launched from a terminal have not shown the same behavior.

## Fullscreen Space grouping

**Since 2026-10-07 admission no longer reads this association** (see the next section for the contract): the switcher still records a fullscreen Space's source desktop only after observing a matching WindowServer leave/join pair and confirming the target Space type and display, but that record is **e2e diagnostics only** (`space_contexts` reports which desktop a fullscreen Space is attributed to). A fullscreen window already present at launch, an event gap, or ambiguous display/source evidence simply reports "no origin" in the diagnostics -- it changes nothing about which windows appear. Space membership notifications are consumed in order. A Space switch that grouping handles correctly leaves the candidate set unchanged, so `--e2e-state` publishes a separate `refresh_context` frame when the active Space context changes; scripts must assert only on applied frames (`refresh` / `refresh_context`), since other frames pair the new context with the previous card list. Only a known event loss (queue overflow) clears pending transition evidence; a membership event whose owner cannot be resolved merely downgrades the diagnostic continuity flag, because a fullscreen transition emits such events for auxiliary windows of the same app and clearing on them destroyed the transition being learned. The pair window is 3s rather than 1s: the 1325 join can land while SkyLight still types the new Space ordinary, and the pair must survive until a later query corrects the type. Legacy membership fallback admits only positively onscreen windows and never treats fullscreen bounds as a cross-Space exemption. These private SkyLight event/query paths are best-effort and may be unavailable on future macOS releases.

### Windows on other desktops

**The contract since 2026-10-07: admission reads *where* a window is, never which desktop a
fullscreen Space came from.** The current Space's windows and every fullscreen Space's windows are
always candidates (a fullscreen window has no AX element while it is on its own Space -- `kAXWindows`
is filtered by the current Space -- so its reachability cannot depend on an origin association macOS
never exposes); another *ordinary* desktop's windows need `windows.show_other_desktops` (labelled
"Always show windows from other desktops"), and are admitted too while a fullscreen Space is current,
when every desktop's windows are shown. The origin association (learned, or inferred from the native
Space order) is diagnostics only now, so a missing or wrong one can no longer hide a window; the price
is deliberate cross-Space bleed: with the switch off, other desktops' fullscreen windows still appear.
An admitted cross-Space window carries no AX element, so it keeps the CG window name as its title, has
no readable minimized state and is never re-captured. Admission stays under AX authority. When an app's `kAXWindows` is empty but its key/main slots
still name one of its windows, AX has answered about that app's window set: a CG window in neither
slot and never identified by AX before is a surface AX excludes, and is refused -- 微信 keeps a
280x380 off-screen window titled 微信 beside its real 1097x833 window, and from another desktop that
helper used to become a second card whose raise does nothing (`ax NO MATCH`). The rule runs before
the other-desktop exception because such an app lands in `ax_empty_pids`, which that exception would
otherwise admit. A small history of AX-identified windows (pid + process start + CGWindowID, cleared
on destroy with a veto against older collections and on process end) keeps a real second window
admissible once its desktop has been visited; a real window whose desktop has never been visited
since this process started stays hidden until it is. When the key/main slots are empty too, AX has named no
window of that app at all, and the app has no switchable window to show: its CG entries are panels and
are refused on every desktop. Stats is the observed case -- a 280x800, layer 0, parentless, off-screen
menu-bar panel titled "Combined modules" that answers nothing to AX (`kAXWindows` empty,
`AXFocusedWindow`/`AXMainWindow` unsupported); it became a dead card on its own desktop as well as
across Spaces, and selecting it did nothing. The three states are distinct and must not be conflated:
AX named a window (the other-desktop exception applies, still behind the membership and shape gates),
the AX query *failed* (`ax_failed_pids`, nothing is known, the CG fallback stays), or AX answered and
named no window (refused). A read that came back with no window element while one of the three
attribute reads failed counts as a failed query, not an empty answer: the window list is
Space-filtered, so the window may have been reachable only through the key/main slot that just failed.
A failed query admits only a window that is **on screen**: with no AX answer nothing distinguishes a
real window from a closed menu-bar panel, so the fallback covers only what the user can see (freezing
Stats so its AX read times out used to admit both its visible settings window and its closed
"Combined modules" panel -- the pair a user reported).

Admission requires a non-empty membership list that names a Space the
accepted topology manages: an empty or unmanaged list is the shape an orderOut'd or helper surface
presents, and stays rejected with the switch on. The switch never widens the legacy fallback, which
cannot tell another desktop from an off-screen window. The minimized option still applies first --
against the supplemented state below, so a window the WindowServer reports as minimized on another
desktop is filtered by it too.

**State on another desktop comes from the WindowServer, not from the app.** A window on another
desktop is usually absent from `kAXWindows` (AppKit builds that list from a Space-restricted
WindowServer query), so the accessibility answer cannot describe it. One batched
`SLSWindowQueryWindows` call per collection pass carries what the card needs for every window the
pass can name: `attributes` bit `0x2` (ordered in), `tags` bit 60 (minimized) and bit 39 (the app is
hidden), and `space_type_mask` bit `0x20` (the window's Space is a fullscreen Space). The decode
precedence, the per-field evidence sources and the counter-examples live in
`src/window_collector/window_state.rs`; the raw bits and the source of every presented flag are
published per card by `--e2e-state` (`minimized_source`, `fullscreen_source`, `ordered_in`,
`ax_pairing`, `ws_*`). The bit positions are undocumented WindowServer fields. `--space-state-record` walks the app's own
probe window through ordered-in, ordered-out, minimized, restored, app-hidden and app-unhidden and
prints the raw fields, and `--smoke-space-state-matrix` asserts the recorded matrix (it fails, rather
than passes, while a cell is unpinned). Measured on this machine (macOS 27.0.1 / 26A434,
2026-10-07): being ordered in sets `attributes` bit `0x2` and ordering out clears it; minimize sets
`tags` bit 60 (`0x200100482001` -> `0x1000200100480001`) and clears `0x2`; `deminiaturize:` brings
`0x2` back and clears bit 60 in the same 20ms-polled sample (no sample showed an ordered-in window
with the minimized tag still set); hiding the app sets `tags` bit 39 (`0x208100480001`). Two further facts
from the same run: an ordered-out window is NOT minimized (its tag loses only the on-screen bit 13,
which is the reference implementation's #5714 discrimination), and `kAXWindows` omits an ordered-out
window while a hidden app's windows stay listed. The fullscreen Space mask `0x20` was then verified on a real
cross-desktop window by toggling `AXFullScreen` on it: the row read `mask=0x20` while the window sat
in a newly created fullscreen Space, and `mask=0x1` again after leaving it. `--space-state-record`
itself cannot produce that cell, because this app is a menu-bar application and AppKit refuses
`toggleFullScreen:` for it.

Three further measured facts about a window that is on another desktop, each of which the naive
model gets wrong:
- its `attributes` bit `0x2` stays SET while it is unminimized (the bit describes the window's own
  Space, not "on the screen the user is looking at"); minimizing it there clears `0x2` and sets the
  minimized tag, and restoring it brings `0x2` back with the tag already clear in the same 20ms
  sample. The presented state is therefore unchanged by which desktop is current.
- `kAXWindows` lists nothing for an app whose windows are all on another desktop, while
  `kAXFocusedWindow`/`kAXMainWindow` still name such a window: that is the `RecoveredAx` route the
  switcher admits it through (and the reason a cross-desktop card can exist at all). An app that
  answers accessibility with no window at all stays refused, as documented above.
- the remote-token sweep reaches such a window's element (measured: 43 ids for an off-desktop
  Chrome window), which is what the action path would use if it ever needed more than key/main.

The end-to-end assertions for a cross-desktop card -- `minimized`/`fullscreen` and their evidence
sources, `ordered_in`, `ax_pairing`, the raw row fields -- live in `scripts/e2e/space-desktops.sh`
(an M2 scenario; run it with `--include-focus`); the scenario derives the injected chord from `keyboard.modifier`
rather than assuming one.

The minimized decode deliberately lets the ordered-in bit outrank a minimized claim. The reference
implementation measured a *Dock* restore where the WindowServer keeps its minimized tag set for a
while after the accessibility read already says "restored"; this repository's own recording used the
programmatic `deminiaturize:`, where the tag was already clear in the same sample that showed the
window ordered in again, so it did not reproduce that delay and says nothing about the Dock path.
The rule is the conservative one either way: while the WindowServer reports the window ordered in, it
is not presented as minimized. When the ordered-in field
could not be read, the accessibility answer decides alone and the WindowServer tag is consulted only
for a window accessibility does not publish at all.

Thumbnails: such a card never *requests* a capture -- the capture calls this app uses
(`SLSHWCaptureWindowList`, plus `CGWindowListCreateImage` for a window that extends past a display)
cannot capture a window off the active desktop, and no reference implementation asks it to -- but it does show a frame the cache already holds from when the window was
on its own desktop -- the producers filter it out while the renderer keeps reading the cache, and the e2e
(M2) snapshot publishes `thumbnail_ready` so that behaviour is assertable. Refusing to render that frame as well was
wrong: a user who visits both desktops has one for most cards, and reference implementations keep the
last thumbnail the same way.

Activation: the exact-window front-switch (`_SLPSSetFrontProcessWithOptions` with the window id and
the userGenerated mode, plus the targeted click) and app activation (`NSRunningApplication
activateWithOptions:`) both move the Space; which one lands first depends on the state. AltTab relies
on the front-switch for a cross-Space target ("it also makes macOS switch to a Space showing it") and
BetterCmdTab keeps it as its menu-bar-correct cross-Space fallback -- after rejecting
`CGSManagedDisplaySetCurrentSpace`, which sets the Space directly but skips the Space-transition
machinery and left the destination without a menu bar when leaving a full-screen Space. This project now
sends the exact-window front-switch and the targeted click **immediately** (it no longer waits for the
window to join the active desktop), and submits the AX raise with them; a window that has not arrived
yet simply misses that raise, and one bounded late re-check re-applies it
(`OTHER_DESKTOP_LATE_SETTLE_BUDGET`). The order was chosen by measurement, with one caveat: these numbers are **phase
timings inside the raise worker** (zeroed when the worker starts, so they exclude the earlier
activation call and the queueing, and they are not the moment the five success criteria first held).
The waiting version took 3,227-3,288ms per cross-desktop commit (worst case 4,613ms, which never landed
at all), the immediate version 139-291ms on the same machine (2026-10-08, macOS 27.0.1/26A434; from the
`[raise] other-desktop terminal` records of `scripts/e2e/space-desktops.sh --include-focus`:
`first_rescue_ms=0`, `first_ax_attempt_ms<=30`, `elapsed_ms` within that range). The reference
implementations do not wait for this signal either: AltTab and DockDoor do not wait at all,
BetterCmdTab waits only for the Space-change notification on its own synthetic-gesture path, and
vorssaint-utils waits on Space visibility rather than on a window's `kCGWindowIsOnscreen`. The signal
this project keeps is still the CG flag (`kCGWindowIsOnscreen`, option 8): the membership query lags
during a transition -- measured, the membership read taken right after the CG flag already reported
`onscreen=true` still showed the target's Space and the active Space disjoint (the two reads run one
after the other, they are not two samples of one instant). `--raise-wait` restores the waiting path for comparison only and is
off by default. One more limit: the terminal's system-frontmost criterion is unavailable
until the main-thread channel exists, so under the experiment switch the terminal can only be
`unknown` -- it never claims `landed`. An earlier
version relied on app activation alone and skipped the front-switch; macOS refuses that activation in
some states (`activateWithOptions=false` with the target never becoming frontmost, which is what the
user's log showed), and such a card then did nothing at all. The earlier note here claiming the
front-switch "reports success while the active Space stays put" came from a probe binary without
Accessibility trust and was wrong: the call does switch, and both reference implementations rely on it
for a cross-Space target. Which attempt moved the Space is published per raise, and
`scripts/e2e/space-desktops.sh` runs one pass with activation suppressed so the rescue is verified on
its own rather than inferred.

## Which processes become switch targets

An **app extension** publishes ordinary windows but cannot be activated, so its card never opens.
The collector drops extension processes before any Accessibility work
(`app_identity::is_extension_process`), because nothing about the window gives them away.

The evidence, measured on macOS 26 with the System Settings panes open. The command lists every
window the WindowServer reports, then prints the extension-owned ones with their layer, alpha and
bounds; the pids in the sample below belong to that session, not to this document:

```sh
swift - <<'EOF'
import AppKit
import CoreGraphics
let all = CGWindowListCopyWindowInfo([.optionAll, .excludeDesktopElements], kCGNullWindowID) as! [[String: Any]]
for w in all {
  let pid = w[kCGWindowOwnerPID as String] as? Int ?? -1
  guard let app = NSRunningApplication(processIdentifier: pid_t(pid)),
        (app.executableURL?.path ?? "").contains(".appex") else { continue }
  print("pid=\(pid) layer=\(w[kCGWindowLayer as String] ?? "?") alpha=\(w[kCGWindowAlpha as String] ?? "?") bounds=\(w[kCGWindowBounds as String] ?? "?")")
}
EOF
```

```
pid=6622 layer=0 alpha=1 bounds={740x923 at 577,93}   DisplaysExt.appex, 6 windows
pid=6629 layer=0 alpha=1 bounds={740x923 at 577,93}   LockScreen.appex, 1 window
pid=12862 layer=0 alpha=1                             VPN.appex, 2 windows
```

Every window rule admits them: the layer is the normal one, the surface is opaque and
ordinary-sized. The failure is one level up, in the process:

```
[raise] SLPS failed: _SLPSSetFrontProcessWithOptions pid=6629 status=-606   (procNotFound)
[raise] activate fallback failed: pid=6629 activateWithOptions=false
[raise] fast recovery exhausted: activate=false slps=false click=true attempts=2
```

`AXRaise` answers `first_err=0` on the same card, which is the trap: accessibility accepts the
request and the window still does not come forward, so a raise that reports success is not evidence
that the user can switch to it.

The rule therefore keys on where the executable lives, `.appex/Contents/MacOS/`, not on the window
and not on `activationPolicy`. `prohibited` looks like the natural test and is the wrong one: on the
same machine 12 processes owning windows reported it, and one of them is the 豆包输入法 input method
under `/Library/Input Methods/DoubaoIme.app`, a legitimate switch target. A path test separates the
extensions without a list to maintain. Count them yourself with the command below; `prohibited` is
`NSApplicationActivationPolicyProhibited`, and the sample count is from one session, not a constant:

```sh
swift - <<'EOF'
import AppKit
import CoreGraphics
let all = CGWindowListCopyWindowInfo([.optionAll, .excludeDesktopElements], kCGNullWindowID) as! [[String: Any]]
var owners = Set<pid_t>()
for w in all { owners.insert(pid_t(w[kCGWindowOwnerPID as String] as? Int ?? -1)) }
var byPolicy: [String: Int] = [:]
for pid in owners {
  guard let app = NSRunningApplication(processIdentifier: pid) else { continue }
  let policy: String
  switch app.activationPolicy {
  case .regular: policy = "regular"
  case .accessory: policy = "accessory"
  case .prohibited: policy = "prohibited"
  @unknown default: policy = "unknown"
  }
  byPolicy[policy, default: 0] += 1
  if policy == "prohibited" { print("prohibited", pid, app.executableURL?.path ?? "?") }
}
print(byPolicy)
EOF
```

The three reference implementations each miss this class, and each for an instructive reason:
BetterCmdTab drops `layer >= 20 || layer < 0`, alt-tab-macos drops *phantom* windows (ordered out or
`alpha == 0`), and DockDoor takes `layer == 0` plus one bundle-identifier denylist. All three keep
the extension's window, because all three rules describe the window and the window is normal.

### Applications excluded from the switcher

`[windows] excluded_apps` is a list of bundle identifiers whose windows never become cards. It is a
*display* filter, unlike the clipboard's list: an entry is matched after trimming and case-folded, and
a process whose bundle id cannot be resolved is never excluded (fail-open -- hiding an application we
cannot identify would be the worse failure). One pure predicate
(`window_collector::excluded_app_matches`) is shared by the loader's sanitizer, the settings card and
the collector, so the three cannot disagree about what an entry means.

The filter is enforced where candidates are PUBLISHED (`window_collector/collect.rs`), not by dropping
the pid from the Accessibility query: `native_fullscreen_cg_window_ids` reads the AX maps to decode
fullscreen state, so pruning the AX input would take the fullscreen-transition evidence with it, and a
transition into or out of an excluded fullscreen application could be missed. The CG publication loop
and the AX backfill loop therefore both refuse an excluded pid and record
`CardRejection::ExcludedApp`, and the directed (single-application) refresh answers with no windows for
an excluded application -- otherwise a focus change into one while the panel is open would put its
cards straight back. The thumbnail prewarm keeps collecting an excluded application: this list is a
switcher display policy, not a capture policy.

A change to the list is a candidate-policy change, exactly like `windows.show_other_desktops`: the
committed candidates are discarded, in-flight results invalidated and the panel dismissed, because a
slow first summon would otherwise fall back to the previous snapshot (and a fast release could commit
an excluded window). Until a full pass with a COMPLETED primary enumeration arrives, a directed result
may update observation data only; a failed enumeration is retried (bounded, three attempts) instead of
being read as "nothing is admissible". The settings card lists at most 16 entries and states the rest
as "+N", edited in the config file -- the same bound and overflow shape as the Gestures page's
exclusion card, which shares its description (`settings/page_view/excluded_apps.rs`).


### Applications excluded from Dock previews

`[dock_preview] excluded_apps` is the same shape of bundle-identifier list, but it belongs only to
Dock-hover previews: a matched application never answers a Dock-icon hover, while its visibility in
the app switcher is unchanged. The filter is additive -- a Dock-preview collection combines
`windows.excluded_apps` with this Dock-only list into one directed policy, because the switcher list
is already a window-presentation refusal. The converse does not hold: the Dock list does not affect
the switcher.

This list only changes admission at the next collection, so no switcher candidate enumeration has to
be invalidated for it. A standing panel may already be showing a newly excluded application, though,
and an in-flight collection may still be carrying the pre-edit policy. The runtime therefore drops the
panel through the policy-change path and advances the preview request epoch, so the in-flight result
cannot be applied. Because the Dock policy also contains `windows.excluded_apps`, editing the
switcher's list invalidates the standing Dock preview through the same path in addition to discarding
the switcher's own candidates. The settings page reuses the shared exclusion card
(`settings/page_view/excluded_apps.rs`) with Dock-specific copy, action ids and stable row identities.

## Thumbnail card sizing

The overlay's thumbnail grid gives every card **one** height. The user pins it with the App Switcher
page's **Thumbnail size** dropdown (`layout.thumbnail_size`: `auto`, or a percent of the base card),
or `auto` picks it as the first step of `THUMB_SCALE_STEPS` whose **count-based estimate** fits
(`thumb_scale_for_panel` -> `thumb_count_estimate_fits`). A pinned step skips the search entirely, so
the panel wraps and scrolls instead of shrinking the cards.

`auto`'s estimate is count-only by construction: it uses the count, the panel budget and a
**reference card at the base preview ratio** -- never the sequence, the windows' shapes or the
set-wide width cap. Every card in a base-ratio set is exactly that wide, so any row that fits holds at
least `floor((max_inner + gap) / (reference_w + gap))` cards, which makes `ceil(count / per_row)` an
upper bound on the rows the packings can produce -- and `overflowed` is exactly `rows > max_rows`. A
step that passes therefore never overflows a base-ratio set. Wider windows are not covered by that
bound: a set much wider than the base ratio can need one row more and scrolls at the chosen size,
which is the price of keeping the automatic step independent of window shapes. A pinned percent fixes
the size only -- `thumb_widths_with_max_card_w` still derives each card's width from its own window and
re-packs, so the wrapping follows the windows' count, shapes and order.

Three facts still make the automatic step a coarse function of the window set:

- The row budget `thumb_max_rows` is derived from the card height and the usable panel height, so it
  changes with the step: taller cards get fewer rows.
- The number of cards per row is a step function of the card width, which follows each window's
  aspect ratio. Crossing a "one more per row" threshold changes the row count for the whole set.
- The per-set width cap comes from `thumbnail_max_card_width`: the widest window that counts as
  maximized (>= 90% of the screen width and >= 80% of the usable height) sets it for every card.

The packing itself still depends on the **order** of the cards -- `pack_rows` preserves MRU order and
then minimises leftover width, so the same multiset of aspects can need three rows in one order and
four in another -- which is exactly why `auto` no longer lays the packing out to choose its step. With
a pinned percent the order only changes which rows the cards land in, never their size.

Observed 2026-10-07 (reproduce with `grep "layout mode=thumbnail" ~/Library/Logs/oh-my-tab/oh-my-tab.log`):
adding one window moved the chosen step from 1.10 to 0.85 and the card height from 248 to 201,
because 1.10 through 0.90 all need four rows while the height budget allows three, and only 0.85 is
narrow enough for five cards per row. The same day, with the same 11 windows, summoning from a
maximized window chose 1.10 (248pt) and summoning from a non-maximized one chose 1.00 (230pt): at
1.10 the same multiset packed into three rows in one MRU order and four in the other. The recorded trade-off is "fit without scrolling wins over a
stable size"; the alternative -- accept at most one overflowing teaser row before stepping down, and
stop the width cap from following a single maximized window -- is tracked in `docs/review-backlog.md`.

## Thumbnail capture: on-screen windows and windows past the display edge

Two capture entry points exist, and which one runs is a property of the window:

- the private `SLSHWCaptureWindowList` call (`thumbnail/capture.rs`) for the normal case. It clips a
  window to the display it is visible on.
- `CGWindowListCreateImage` for a window that lies partly outside every display. Its `CGRectNull`
  bounds ask for the window's own bounding box, so the frame keeps the part that hangs past the edge.

The decision compares the window's public CG bounds with the **union** of the display rectangles
(`window_extent` -> `rect_covered_by_rects`): a window straddling two adjacent displays is fully on
screen, one that sits inside the bounding box of two displays but in the gap between them is not, and
the menu-bar/Dock reservations are part of the display (they never make a window off screen). When the
window's bounds or the display set cannot be read, the private path runs -- "could not tell" is never
treated as "partly off screen".

Measured 2026-11-11 on macOS 27.2.1, on a 1470x923 window whose bottom 500pt lies below a 1920x1080
display (reproduce by capturing such a window with both calls): `CGWindowListCreateImage(CGRectNull,
kCGWindowListOptionIncludingWindow, wid, kCGWindowImageBoundsIgnoreFraming)` returns 2940x1846 px --
the whole window, the off-screen part with real content -- while `SLSHWCaptureWindowList` returns
2940x846 px, the visible part only. Every `CGSWindowCaptureOptions` bit tried (bestResolution, nominal,
fullSize, ignoreGlobalClipShape and their combinations) returns the clipped size, so no flag makes the
private call unclip.

`CGWindowListCreateImage` is deprecated in macOS 14 and obsoleted in macOS 15, and the macOS 15 release
notes say applications using such capture APIs "can trigger system alerts indicating they might be able
to collect detailed information about the user". That is why it is used only for the case the private
call cannot serve, and why the symbol is resolved at runtime (`skylight.rs`): a future macOS that drops
it falls back to the clipped private path instead of the app failing to launch.

A frame is not called complete because it came from the full-window call: its aspect ratio is compared
with the window's (`capture_matches_window_aspect`, +-25%), and a frame whose aspect still matches only
the visible part is counted as an aspect anomaly (`offscreen_aspect_anomaly` in the thumbnail metrics
line) and logged. That is evidence of clipping, not proof of the opposite -- a proportional clip keeps
the aspect, and a resize during the capture can make a complete frame look anomalous -- so the count is
diagnostic and never decides whether a frame is stored. The
header also documents a transparent black image for a window that could not be read (sharing type
`kCGWindowSharingNone`, for instance); such a frame is rejected as invalid and the private call runs
instead. The regression assertion is the M2 runner `offscreen_capture_smoke`: it creates its own window
with a magenta marker in the part that hangs below the lowest display and asserts, through the
production `capture_window`, that the frame has the window's aspect **and** still contains the marker --
a size-only check would pass a frame whose off-screen part is black.

## Logging and memory diagnostics

The default log path is `~/Library/Logs/oh-my-tab/oh-my-tab.log`. Once the active file reaches 10 MB, it rolls through `oh-my-tab.log.1` to `oh-my-tab.log.5`. Every launch writes a session header — a `[logger]` marker plus one `[system]` record with `os=`, `os_build=`, `arch=`, `model=` and `locale=` — and the header is written again at the head of every file the writer creates: a rotation, or a file recreated after deletion. The marker names which of the three it is (`session started`, `log rotated; the session continues`, `log file was recreated; the session continues`), so a repeated header cannot read as a second launch. The repetition is what keeps the machine context inside an exported active file, which can begin mid-run; reproduce with `grep -B1 -E '^[^[:space:]]+ INFO  \[system\] os=' ~/Library/Logs/oh-my-tab/oh-my-tab.log | tail -2`, which shows the newest header pair and cannot match a `[stderr]` line quoting that text. Rotation assembles the replacement under a fresh `oh-my-tab.log.tmp.<pid>.<n>.staged` name with its header already written and publishes it with a hard link, which creates the active name only while it is free: a reader (the exported snapshot included) therefore sees either no active file or the finished one, never a file whose header is still missing, and a file another process created at that name makes the rotation fail closed instead of being overwritten. `create_new` is what makes the staging name fresh, so a leftover or a symlink planted at it is never followed or truncated. The rotation probes the volume by hard-linking the staged file to a probe name before it moves the old log; a volume that cannot publish by hard link stops the rotation at that point, so the existing log stays at the active path and remains exportable and only new records stop, rather than falling back to a publish that could expose a file before its header. A failed publish removes the staging file, and the startup cleanup removes a staging file (or probe name) left by a crash once it is 30 days old; only the generated name shape is matched, so a user's similarly named file is never deleted. Legacy per-launch logs and backups older than 30 days are cleaned up at startup.

Log entries are stamped with the local wall clock in ISO-8601 form with milliseconds and the UTC offset (`2026-10-09T10:37:23.286+08:00`, and `...Z` in a UTC zone; reproduce with `tail -1 ~/Library/Logs/oh-my-tab/oh-my-tab.log`). Local time is what the user reading their own log expects; the offset is what puts two entries on one timeline when they come from different zones, or when a DST fall-back hour occurs twice inside a single file. The offset comes from `tm_gmtoff`, so a zone that is not a whole hour away from UTC keeps its minutes, and it is stamped per entry rather than once per session because the zone can change — or shift under DST — inside one run.

After roughly 60 seconds, the app writes its first `[mem]` sample, followed by one every 5 minutes. The log includes the active feature profile, process footprint/RSS, sampled footprint peak, thread count, and estimated thumbnail, clipboard, and window ledgers. `footprint` is macOS's physical-footprint metric and corresponds to the Activity Monitor Memory column; it is the primary number for assessing memory pressure. `rss` is current resident memory and may fall as macOS compresses or reclaims pages. `footprint_peak_sampled` is sampled by the app, while `rss_peak_kernel` is the kernel's process-lifetime high-water mark.

The clipboard ledger separates text, preview, and metadata estimates; original image bytes in the disk cache are not counted as resident memory. Logs contain no clipboard contents or window imagery. Debug logs record only `Tab`, `Command`, `Option`, and the summon-combination name from the switcher's key tap. All other keys are logged as `Other`, without keycodes or modifier details.

## Device identification details

To identify a mouse or trackpad, the app checks whether the device conforms to Generic Desktop Pointer (1,1), Mouse (1,2), or Trackpad (1,5) usages. It calls the public `IOHIDServiceClientConformsTo` API against the complete `DeviceUsagePairs` instead of relying on a single `PrimaryUsage` value.

This matters because some mice report an incorrect primary usage. For example, **ATK A9 SE** (a Nearlink mouse) reports `PrimaryUsage = 6 (Keyboard)` and appears as a keyboard in System Settings, while its `DeviceUsagePairs` also declares Mouse (1,2). Checking the complete usage pairs recognizes the device as a mouse; relying on `PrimaryUsage` alone would send its events to the “recently used” profile.

Bluetooth keyboards are excluded even when their HID descriptors advertise pointer usages; Kzzi-i75, for example, declares a complete Mouse collection. The device picker cross-checks the Bluetooth **GAP Appearance** value (`0x03C1` = keyboard) against the cache written by `bluetoothd` to NVRAM, matching entries by Bluetooth address. macOS uses the same source for the Bluetooth panel icon. Devices that are absent from the cache, such as newly paired devices, and non-Bluetooth devices fall back to the HID-only check.

The device picker refreshes when devices connect or disconnect. These events are debounced, and delayed rechecks cover short BLE sleep and wake cycles.

Enumeration itself runs off both the main thread and the HID tap's thread. One worker owns the IOHID client and every slow step — a freshly created client is scheduled on the lane's OWN runloop (fully decoupled from the tap's loop: a tap stop or restart can no longer strand an enumeration), the settle poll pumps it with CFRunLoopRunInMode so asynchronous matching advances, the recovery batch retries twice with 50ms sleeps, property reads are CF calls, and a reconnect has to re-apply the pointer properties — and publishes an immutable snapshot when a batch finishes. The tap attributes an event by looking its sender id up in that snapshot's registry-id map, and the settings page reads the same snapshot, so neither can wait for IOKit; an empty lookup submits one recovery request instead of enumerating. A miss-driven recovery re-enumerates the already-scheduled client first — a rebuild re-enters the fresh-client matching race — while consecutive *unhealed* attempts (not every recorded missed sender is attributed after the pass) back the cooldown off from 2s to 60s and earn a bounded rebuild once the streak arms — one per four further attempts; a real plug still rebuilds and re-applies immediately. The batch line in the debug log names the reason, the rebuilt flag, the device and attribution counts, and the miss totals (see `src/mouse/device.rs`).

## Clipboard recording controls (pause, excluded applications)

Two controls sit in front of every write path:

- **Pause** (`clipboard.paused`, persisted) stops adding entries without turning the feature off. The
  effective state is the runtime gate in `src/clipboard.rs` (`CollectionGate`), not the config field, and the
  gate has three positions: `Active`, `Paused`, and `Baselining` (closed while a resume adopts its
  baseline). A paused poll still advances `LAST_CHANGE_COUNT`, so content copied during the pause can never be
  recorded afterwards; a resume re-reads the changeCount as a baseline WITHOUT reading the pasteboard, keeps
  the gate closed until that succeeds, and leaves the intent -- config, menu title, settings switch, panel
  glyph -- in the paused state when it fails. `paused` outranks `enabled`: pause -> disable -> enable still
  records nothing, and a single config change that both enables and unpauses goes through the same baseline
  path. An ordinary startup or enable keeps the documented record-current-pasteboard behaviour.
- **Excluded applications** (`clipboard.excluded_apps`, a list of bundle identifiers) are matched in the poll
  BEFORE the payload is read, so an excluded copy is never hashed, cached, drawn or icon-extracted. Two
  signals are OR-ed: the frontmost application's bundle identifier, and the copier named by
  `org.nspasteboard.source` when the pasteboard carries a well-formed identifier. The declared identifier is
  self-reported by the writer, so it is only ever an ADDITIONAL signal -- it cannot override the frontmost
  verdict. An empty identifier, a malformed one, or one over 255 bytes is ignored rather than allowed to
  disable the frontmost check. The built-in list is short on purpose (only identifiers with a documented
  source); a config written before the field existed receives it, an explicitly emptied list stays empty, and
  later versions do NOT append new defaults to a saved list.

`--e2e-state` reports `clipboard_privacy` (`paused`, `gate`, `excluded_count`, `excluded_apps`) so a scenario
can assert the controls without reading them off the UI; `gate` is the three-state `CollectionGate` and is the
direct evidence that a resume recorded nothing; the history itself is still the evidence for "nothing was
recorded".

## Clipboard history storage (encryption, states, migration)

While the clipboard feature is on, every byte it persists is sealed: the history TOML, the original image bytes, the thumbnail preview and the detail preview all go through the envelope in `src/clipboard/crypto.rs` (AES-256-GCM; `magic | kind | key_id | object_id | nonce | ct+tag`, with the AAD binding magic, kind, key_id and object_id). The content format inside the envelope is unchanged, so the TOML schema and `HISTORY_VERSION` still describe the history itself. The reader recomputes `object_id` from the logical file name it asked for and rejects a file whose header disagrees, so two complete same-kind files cannot be swapped.

The master key is one login-keychain generic-password item (`com.eacryo.oh-my-tab.clipboard-history` / `master-key`, value `key_id || key`), created with `SecItemAdd` semantics — never updated, so a second build channel (the `.dev` bundle) cannot overwrite the release key. Dev and release share the item on purpose, because they share the history file; a rebuild with an unchanged Info.plist and the same identity reads it silently in a probe, while a different bundle identifier prompts. The development build used to be re-signed on every launch (a fresh timestamp build number inside Info.plist) and asked for the keychain password every time; **located and fixed on 2026-10-08**: an item's ACL is judged against the signing identity of the app that CREATED it, and this item was created by an ad-hoc build. The dev bundle now signs with Developer ID and the item was reset once, after which a rebuilt dev bundle reads it silently (67 ms, measured). See "Keychain authorization" below for the full rule and its unverified edges. Every `--smoke-*` launch is already isolated from the keychain; use `--clip-no-keychain` for other development runs that do not need it.

`src/clipboard/storage.rs` owns the session state, and every write, sweep and delete asks it first:

- `Ready` — key available, history loaded; reads, writes and orphan sweeps are allowed.
- `Unavailable(reason)` — no key this session (refused, cancelled, locked, or `--clip-no-keychain`). The feature is **unavailable**: nothing is recorded, written, swept or deleted (user decision 2026-10-08, replacing the earlier half-working "memory only" state); entering it discards whatever this session recorded before the load decided, along with its pending bytes. The settings banner and the panel's empty state carry the same sentence, with a "Grant keychain access" action that re-reads the key (one system prompt).
- `Blocked(reason)` — data is present but unreadable (`damaged`, `foreign-key`, `version`, `migration`) or a purge is unfinished (`purge-pending`): nothing is written, swept or deleted, and the key is never replaced. **The action follows the state** (2026-10-12): only `Unavailable` offers "Grant keychain access"; `migration`/`damaged`/`foreign-key`/`version` offer "Clear and Restart" (the same purge transaction the switch-off path runs), because re-reading the key only re-derives the same `Blocked`; `purge-pending` offers nothing (it retries at launch and on every config change). The About page's row reports the state (a `Blocked` state shows "History unreadable" / "Cleanup unfinished" with no keychain button; `Uninitialized` shows "Key not read yet"). The `migration`/`damaged` sentence carries "restarting the app retries it"; `foreign-key`/`version` do not.

Invariants worth keeping: a key is only created when no encrypted data exists (or after a purge); sweeps only run after a successful load; failure paths isolate (rename aside) instead of deleting; a missing key with encrypted data moves the whole storage set aside (`*.failed-<ts>`) before starting fresh.

The plaintext → encrypted migration is resumable and commits atomically: every referenced cache file is converted first (a sealed file is only accepted when it authenticates under the current key with the expected kind and object id), then the encrypted index is published, and only then is the plaintext index removed. Any file that cannot be converted blocks the commit (`migration`), leaving the plaintext index and every original untouched for the next attempt.

Deletion is a transaction (`purge-pending`): the intent is written first (next to the history file, falling back to `~/Library/Application Support/oh-my-tab/` — never `~/Library/Caches`, which the system may clear), then in-flight work is invalidated, then the files are deleted and verified, then the intent is revoked. Only a verified deletion plus a verified revocation restores writing; a stale marker keeps writes off, so it cannot delete freshly written history. Pending purges are processed at launch and on every config change, before anything loads or writes. The delete scope covers the app's own kept-aside copies (`*.failed-<ts>[-n]`) and the isolation marker `clipboard-history.isolating` (copies are matched strictly against the format `rename_aside` writes, derived from the live paths, and symlinks are never followed). The transaction ends with a **completion boundary**: the generation is advanced and the final state committed in ONE `SESSION` critical section (`Done` ⇒ `Uninitialized`, otherwise `Blocked(PurgePending)`), which invalidates a load result captured during the transaction — without it, a load that captured the generation after the purge bumped it but read the index before the delete would re-apply records the user asked to delete. The transaction runs **synchronously on the calling thread** (switch-off, `clear_on_quit` and "Clear and Restart" alike), so a click that lands while a migration or an image write holds a lock waits for it; the user explicitly accepted that worst case on 2026-10-12 (measured with a temporary instrument, numbers in the task's review archive), and the constraints for ever moving it to a background executor are in `docs/clipboard-encryption-plan.md` §4.7.

Tests and smoke runs never touch the real keychain or the real pasteboard: `cfg(test)` and `--smoke-*` use a fixed test key with the temporary storage directories (every `--smoke-*` launch enables that isolated session at the top of `run`, before the config or the storage is read), and a smoke launch installs no pasteboard observer and no polling timer, so it records nothing the user has copied -- their history is encrypted with the test key published in the source, which would make such a record readable. `--clip-no-keychain` forces the `Unavailable` path so the unavailable branch stays reachable. `--e2e-state` reports `clipboard_storage` (`state` / `reason` / `key_provider` / `plaintext_leftover` / `keychain_acl`) and `clipboard_notice` (the action each surface ACTUALLY applied: `settings_banner` / `picker_empty_state` / `about_row` are `grant` / `clear` / `hidden` / `absent` / `unset`, plus `about_status`) — `state`/`reason` say what the state machine decided, but cannot tell "the button is hidden" from "the surface does not exist", nor the state's action from the one the UI applied; a scenario that asserts encryption must still read the file itself, because a self-report is not evidence.
Two operational notes.

**The off-main load and its cost.** The load runs off the main thread because a keychain read can block (measured in a development build: the read itself took ~11s, the rest of the decision 0.2s — the app stayed fully responsive, which is the point of the split); `clipboard_storage.state` therefore reads `uninitialized` until that load lands, and a scenario asserting it must wait and trigger a fresh snapshot.

**Keychain authorization** (measured, inferred and unverified must stay apart): **located and fixed on 2026-10-08**. The rule (three C probes plus the real app): **an item's ACL is judged against the signing identity of the app that CREATED it**. An item created by a self-signed or ad-hoc build stops being recognized as soon as that binary changes (probe: rebuild and re-sign the same path -> the next read prompts) -- the historical behaviour of this machine, no longer current: after the one-time reset on 2026-10-08 the item is Developer ID-created and a rebuild read it in 67 ms with no prompt. An item created by a Developer ID-signed build survives the same rebuild (probe: silent; real app: silent). **Do not read stability off the ACL's textual form**: macOS reports a path for every non-Apple-anchored app through the deprecated reading API, so `--e2e-state`'s `keychain_acl` (`requirement` / `foreign-requirement` / `path` / `none` / `unknown`) is a form report. **An app cannot adopt an item it did not create**: a Developer ID-signed app deleting one created by a different signature gets `errSecInvalidOwnerEdit` (-25244, measured), so a legacy item has to be deleted once by the user and re-created by the app (the old storage set is kept aside as `*.failed-<ts>`). **Unverified**: a release (Developer ID) install in a legacy environment that was never reset -- "prompts at most once" is an expectation, not a guarantee. Every `--smoke-*` launch is already isolated (test key, temporary directories), so an M1 smoke never reads the keychain and never prompts; `--clip-no-keychain` remains for other development or UI verification runs that do not need it.



## Clipboard rich text (RTF/HTML payloads)

A text entry keeps the copy's original rich representation when the copy supplied one, and publishes it
again beside the plain text on paste, so a target that accepts that format can keep the formatting. **The
app does not transform the payload and cannot promise what a given target does with it**: it writes the
source's own RTF (or HTML) and lets the receiving application choose which representation to use.

Verified scope (2026-12-10, macOS 26): a copied RTF payload was captured (`rich payload stored`, 85 bytes),
published again by the app's paste (`write back ... + RTF ... ok=true`, pasteboard reporting `«class RTF »
85`), and a fresh TextEdit rich document pasted from that pasteboard saved back as RTF containing the
`\b` bold run. Pages, Word, Mail, Notes and browser editors have NOT been measured; their fidelity is
whatever they do with the source format. The list, the search index and the detail body remain the plain
text: nothing renders the payload, and no HTML is ever loaded into a view, so a remote image or tracking
pixel inside it is never fetched.

- **What is kept.** `public.rtf` first, `public.html` as the fallback, and never `public.rtfd` (a directory
  that can carry attachments). One payload per entry, at most 256 KiB; the bound is checked on the AppKit
  object's `length` before the bytes are copied, and again when the object is read back. A copy over the
  bound is recorded as text only.
- **Pairing.** Only a SINGLE-item copy can pair text with a payload: the pasteboard-level `stringForType:`
  concatenates every item's text while `dataForType:` takes the first item that offers the type, so a
  multi-item copy stays text-only rather than pasting another item's formatting.
- **Object identity and ordering.** The payload is one sealed object named `{sha256}.rich` in the image cache
  directory, where the hash is SHA-256 over the format tag and the bytes (not a 64-bit content hash: a
  collision would make two payloads share one name, and the sealed file would authenticate against it while
  carrying the other entry's bytes). The history file carries only `{format, hash, len}`. The object is
  written before the index that names it, and reclaimed only after the reference is gone: an orphan file is
  recoverable (the cache sweep removes it), a dangling reference is not. The sweep keeps a `.rich` file
  exactly while a text entry references its identity.
- **Newest copy wins.** Re-copying the same text replaces the payload, and a real copy that supplies none
  (plain text, over the bound, unreadable, unstorable) CLEARS it, so a paste can never restore formatting
  from a copy the user has moved on from. Our own paste write-back is the exception: it re-captures the plain
  text the app itself just wrote and keeps the payload (detected by the own-paste marker).
- **Paste.** Text and payload are published as ONE `NSPasteboardItem` (plain text + RTF/HTML + the own-paste
  marker) through `clearContents` + `writeObjects:`, so a target that prefers a rich type and one that only
  takes plain text see the same copy. A payload that is missing, damaged or fails to publish degrades to the
  plain-text write; the paste still happens.
- **Load.** Every reference is verified with the key the merge installs. A missing object keeps the entry's
  text (the payload is an extra, not the entry); a present but unreadable or unauthenticated object blocks the
  load exactly as a damaged image object does, so it is never silently dropped and overwritten.
- **Diagnostics.** `--e2e-state`'s `clipboard_history` lists one row per entry with its kind, pinned flag,
  `rich_format` and `rich_bytes` -- never the text or the payload. Logs carry the format and the size only.
- **Deletion and ordering.** A payload is never deleted before the index that references it has been
  replaced. Every removal path -- replace, clear, expiry, trim, the clear buttons, and the cache sweep --
  QUEUES the identity, and the queue is drained only after a successful sealed history write
  (`rich::commit_pending_reclaim`, called from the writer). A failed or skipped write leaves the queue
  for the next one, so an early delete can never leave the on-disk index naming a missing payload. Entry removal paths that already delete
  image files (delete, expiry, trim, the clear buttons, burn-after-paste) reclaim the payload too, under
  the same sharing rule, and the picker's 30-second undo slot keeps a deleted entry's payload alive so
  Cmd+Z restores the formatting with the text. Switch-off, `clear_on_quit` and the full purge wipe the
  cache directory wholesale.


## Global key bindings

Window control and the quick actions are one feature: one ordered binding list, one action registry,
one event engine, one master switch. `[key_bindings]` holds `enabled` and `[[key_bindings.items]]`
holds `action` / `trigger` / `enabled`.

- **One engine.** `key_bindings::engine` owns the only session-level tap for bindings and resolves a
  press against an immutable `Arc<BindingTable>` snapshot. The tap never reads the config: liveness
  is decided once, when the table is built (master switch AND row switch), so no second place can
  keep a binding alive or kill it. `Action::group` survives as a classification for the picker and
  for "does this act on the frontmost window", no longer as a gate. Adding an action means adding a variant in
  `key_bindings::action`, an `ALL` entry, a config id, a label key in every locale, and an
  `execute` arm; nothing else enumerates actions.
- **Press pairing.** A press the engine swallows is remembered by its physical keycode until the
  matching release, so releasing Option before the main key still pairs, and a repeat or release the
  engine never took is passed through instead of firing an action. Our own synthesized input (mouse
  key mappings, the lock-screen chord, Finder's Cmd+N) carries `SYNTHETIC_MARKER` and is filtered
  before the record is touched — without that, a binding on the lock-screen chord would lock again
  on every pass.
- **Reserved chords.** The app switcher (`keyboard.modifier` + Tab, extra modifiers allowed) and the
  clipboard shortcut own their chords; both are computed from the effective config, never from a
  hardcoded list. `Config::settle_reserved_shortcuts` is the one place that resolves a collision, and
  it runs both at load (after per-field fallback) and at runtime before anything is published: the
  clipboard yields first (it can be rebound, the switcher cannot), then the bindings yield to what
  the switcher and the clipboard finally own. A clipboard that already holds its default still
  collides, so the binding is the side that gives way. The settled config is what gets persisted,
  cached (`event_monitor`'s chord), painted and published, so no later `publish(new)` can disagree
  with it. Both settings UIs refuse to create such a pair, and chords with no Command/Option/Control
  are refused: a binding is swallowed everywhere.
- **Recording and the add flow.** The settings recorder keeps the engine suspended from the start of
  a recording until the captured chord has actually been released (`RecStage::WaitingRelease`, with
  the captured key's repeats and release swallowed, decided by the pure `release_wait_step`); the
  engine passes every event through while `RECORDING` is set. A recorded chord becomes a *draft* in
  the add row, which asks for confirmation before writing, and a cancelled recording, a closed
  window, a revoked permission or a page switch clears it. A key the config grammar cannot name — the
  top row in its media mode reports an Apple private keycode instead of the standard function-key
  code, measured here as 177 for the F4 position — produces no chord at all, rather than handing the
  parser an invented token that read as "invalid shortcut". The Key Bindings panel and the clipboard
  shortcut row report such a key as unbindable; the mouse mapping panel has no message line, so it
  records nothing and leaves OK disabled (review backlog #66).
- **Execution rules** live in `key_bindings::execute`, the only main-thread entry: the settings
  recorder wins (no binding runs while a chord is being recorded), an in-flight switcher session is
  cancelled first (its modifier release would otherwise commit the card selected before this
  action), and a window action never acts on this app's own windows (fixed-layout panels; it no-ops
  rather than quietly acting on a background window). Bindings always fire otherwise — including
  while oh-my-tab is frontmost.
- **Migration is one-way.** The pre-binding `[window_control]` and `[quick_actions]` sections are
  still read and seeded into the list (row switch from the matching flag, never ANDed at load), then
  never written back: the first save drops them, so a downgrade loses the binding list. The master
  switch is OR-ed from everything the older files could have stated — the sections' `enabled` flags
  and the retired `key_bindings.window_control_enabled` / `quick_actions_enabled` keys an interim
  build wrote — so a user who had either group on keeps it; a `key_bindings.enabled` the file states
  itself always wins. Because those two switches now share one master switch, a group that was **off**
  is migrated with its rows seeded **off**: rows enabled while their group was off would come alive
  with the master switch the other group holds, arming interceptions the user had turned off (the
  window-direction rows override Option+arrows in text fields). A group that is on keeps its per-row
  flags, so switching the master switch off and on again restores exactly the bindings the user had.
  The same fold applies to an interim file that already carries its own `items`: its disabled group's
  rows are switched off in place, preserving their order and triggers, because that file was written
  while the two switches were still separate. A `key_bindings.enabled` the file states itself is the
  user's own merged decision, so it folds nothing into either list. When both groups were off the rows
  keep their flags — the feature is simply not enabled yet. A missing list seeds the factory entries;
  `items = []` means the user deleted every binding and is respected; a mistyped entry is dropped on
  its own, keeping its siblings.
- **One page, one switch.** The settings page is a single card: the master switch, then every binding
  in config order (window control and quick actions are no longer shown as separate cards), and a
  footer band carrying one full-width "Add binding" button. Turning the master switch off freezes the
  rows, the footer button and the panel rather than hiding them, so the user can see what is installed
  before enabling it. The status-bar menu carries one Key Bindings item over the master switch: an item
  can only express one state, so two group items could not be merged into it.
- **Every row owns its actions.** A binding is edited and deleted from the row itself: "Edit" opens the
  panel prefilled with that binding, "Delete" removes it **without a confirmation step** (the user's
  explicit choice). There is no page-level selection any more -- the +/− segmented control and the
  `selection_bg` wash behind a chosen row are gone -- because each row's buttons carry the item index
  they act on in the address-keyed registry. That registry covers the *click*: a rebuild unregisters
  every old address and re-registers the new ones, so a button cannot fire against a binding the list
  no longer holds. It does **not** make the index safe to *write* against, because a click is not the
  only way the list changes: a config reload can remove an entry while the panel is open, and an index
  that still resolves then points at a different binding -- editing `B` in `[A, B, C]`, having `B`
  dropped externally and reloading to `[A, C]` would overwrite `C`. The write path therefore compares
  **identity**, not position: `EditTarget` captures the action and chord the panel was opened on, and
  `resolve_edit_target` refuses the write with `errors.key_binding_edit_stale` unless that same binding
  is still at that index. Delete re-reads the config length for the same reason. An index thus never
  has to be invalidated the way the old selection did, and `key_bindings_selected` is published as
  `null` -- kept only because the e2e (M2) snapshot schema requires the field to be present, with no promise about its
  type; an assertion on it must expect `null`.
- **Edit and add share one panel.** The panel is the same surface in both modes: `BINDING_EDITING` holds
  the item being edited or `None` to append, and it decides only what confirm writes and what the
  fields start on. Prefill goes through pure helpers (`picker_index_for`, `chord_text_for`) so the rules
  are testable without a window. Two details matter: the entry being edited is **excluded from its own
  duplicate check** (recording a binding's own chord is the commonest edit, and counting that row
  against itself would refuse it), and a write whose index no longer exists is refused with its own
  message rather than overwriting whichever binding moved into that slot.
- **Adding happens in a panel.** ＋ opens a floating `NSPanel` (the model the Mouse page's mapping
  panel established) holding the action popup, the chord row and Cancel/OK; the page itself stays a
  plain list. The panel owns the draft until OK, so nothing is written before the user agrees. Two
  rules keep the panel honest: changing the action drops any chord recorded for the previous action,
  and OK re-reads the popup before writing, so a stale draft can never be confirmed against a
  different action. Leaving the page closes the panel and cancels the recording; so does closing
  settings. The panel is created `alloc`/`init` and `setReleasedWhenClosed: false`, and
  `close_binding_panel` clears every stored view slot *before* releasing it — the panel deallocates
  its content view's subtree, so a slot left filled would dangle.
- **e2e state.** `--e2e-state` publishes `key_bindings_entries`, `key_bindings_live` and
  `key_bindings_enabled`, so a scenario can assert the migration and that nothing is live while the
  master switch is off. It also still publishes `key_bindings_selected`, always `null` now, because
  the e2e (M2) snapshot schema requires the field to be present and makes no promise about its type.

## Switcher panel action keys (Cmd+W / M / H / Q)

Each of the four in-panel action keys is gated by its own switch under the App Switcher page
(`windows.panel_close_enabled` / `_minimize_enabled` / `_hide_enabled` / `_quit_enabled`, all off by
default: quitting an app is destructive and hiding one changes what the user is looking at).

- **Routing.** Command-modified key equivalents never reach `keyDown:`; AppKit offers them to
  `performKeyEquivalent:` first, so the overlay overrides it on its window (`src/overlay/panel_keys.rs`),
  the same mechanism the settings window uses for its own Cmd+Q.
- **Ownership, not outcome, decides consumption.** Once `panel_actions` has recorded a press as
  claimed, the handler consumes it even when the action can no longer run (the panel went invisible
  between the tap's pass-through and the main-thread call). Returning false there would hand a
  panel-claimed Cmd+Q to the app's own Quit menu item and quit oh-my-tab -- the failure the design
  round named -- so the action is cancelled instead.
- **The summon becomes sticky.** Pressing an action key keeps the panel open and stops a later release
  of the trigger modifier from committing a card; the user commits with Return or a click and dismisses
  with Esc. Every other exit clears the sticky state, so nothing outlives its summon.
- **Hiding or quitting moves the frontmost app**, which makes the non-activating panel resign key; the
  ordinary resign path would treat that as a click-away and close the panel. A time-boxed,
  consume-once guard (`ACTION_FOCUS_WINDOW`, 750 ms) suppresses only the resign the action caused.
- **Keys follow the layout.** The physical key for each action is resolved from the live input source
  on the main thread (`keycode_for_character`), with that action's ANSI position as a per-action
  fallback, so one unresolvable key never disables the other three.

## Quit on last window close

Two independent switches, both off by default, make a close performed *from this app* also quit the
application when that window was its last one: `windows.quit_on_last_window_close` (App Switcher page)
for the switcher's close button, Backspace and a configured panel Command+W, and
`dock_preview.quit_on_last_window_close` (Dock page, frozen while the Dock previews are off) for the
preview panel's close button. Closing the last window from inside the target application still leaves it
running: the narrow scope is the point -- a system-wide version needs a permanent per-application AX
observer, the machinery the reference utilities (DockDoor, vorssaint) built, and this app keeps to the
closes it initiates.

`window_collector/last_window.rs` owns the decision. A close starts a transaction:

1. **What a "user window" is.** A window the screen shows (CG `IsOnscreen`), a window Accessibility
   reports as minimized (`AXMinimized`) -- the screen does not show a minimized window, but the user can
   restore it, so it keeps the app alive -- and a window the window server places on ANOTHER desktop.
   The last one needs the Space query: such a window is off screen and invisible to AX (the list is
   Space-filtered), so the CG pass asks SkyLight for the window's Space memberships (the same evidence
   the switcher's admission policy uses) and blocks the quit for a window on another desktop or a
   fullscreen Space. A window with NO Space at all is an internal surface, and Space evidence that
   cannot be read makes the transaction decline. The app's own off-screen surfaces are NOT windows the
   user has: the window it just hid on close (TextEdit hides instead of destroying; several document
   apps do), and the untitled helper strips TextEdit keeps off screen. Counting those made the feature
   never fire for a plain document app and made a second close of the same app unjudgeable, which is why
   the rule is measured this way -- the same way both reference implementations do it. The AX list is
   read raw (no collector cache, no display filter).
2. **Pre-check, before the close.** The target must be a user window and the app's ONLY user window.
   This is the causal link: only a close that empties the app may schedule a quit, so a close of A cannot
   be credited with emptying an app whose B was closed inside the application. A pre-check that cannot
   prove this only disqualifies the auto-quit; the close itself is unchanged. Its budget is 250ms and the
   AX enumeration respects it.
3. **Two delayed readings.** 500ms after the close, and again 500ms later: the target is no longer on
   screen and no other user window is left. Two readings because Office apps and Chrome PWAs destroy and
   recreate windows during view transitions (DockDoor #1463). The whole transaction has a 2s budget and a
   late result may never request a quit.
4. **Commit.** A newer close replaces a pending candidate, but a request already in flight keeps its
   registration: one instance gets one request per overlapping close. Generation, deadline and "not
   already committed" are checked in one critical section. The `NSRunningApplication` is resolved and
   verified (`Retained`, so the object stays alive) BEFORE the ticket is spent, and the send goes to that
   same object.
5. **Nothing is required to be destroyed.** A WindowServer `Destroyed` notification is not part of the
   proof: an app that hides on close destroys nothing, and requiring it disabled the feature for those
   apps entirely. The two fresh readings absorb the transient-absence case the notification was meant to
   catch.

Exclusions: this process, Finder (its Quit is disabled in the system UI), and non-regular applications
(no Dock icon to reopen). A hidden application is never quit: every one of its windows is off screen, so
the reading would call it "closed". Known limits, documented rather than papered over: when the Space
query cannot say where an off-screen window lives, the transaction declines rather than guessing (so a
machine where that private query is unavailable simply never auto-quits); a save sheet or a cancelled
quit leaves the app running, and nothing removes its cards on the strength of a request; apps that keep
working after closing their last window (a screen recorder that closes its picker when capture starts) are
quit, which is what the switch promises.

The M2 runner `--smoke-last-window-quit` (`SMOKE_CELL=M2`, `SMOKE_DISTURBS=focus`) drives the real
transaction against TextEdit in a child process, binding the target by this run's document name and
cleaning up by instance identity. Three cases: both switches off (the window closes, the app stays);
the switcher on and the Dock switch off, then on (each surface reads its own switch); and one instance
with TWO windows, where closing the first must not quit and closing the last must. It refuses to run
when a user instance of TextEdit is already open.

## Settings pages: description, layout and rendering are three stages

`settings/page_view/` is pure over `PageInput` (`Config` + `ThemeInput` + the selected mouse
device). Three stages, in this order and never merged:

1. `page_view(&PageInput) -> PageView` produces one `RowSpec` per row — copy keys, control kind, an
   explicit `ControlId::{Field, Action}`, initial `Value`, options, dependency, group, and the row's
   search entry as a value. It creates no view, reads no config and writes nothing to the search
   index.
2. `layout_rows(&PageView, &LayoutInput, &PageMetrics) -> PageLayout` is the only layout
   computation. `LayoutInput` carries the content width, the document height (`doc_top`, what the
   rows are placed against), the visible page viewport, the page rectangle for the banner's final
   parent, `SettingsLayout` and the measured text.
3. `render_page` applies those boxes and nothing else.

A migrated page's controls are identified by the `ControlTable` the build produces, not by a
hand-written pointer comparison: `PageRegistrations` validates the whole page before it replaces
the old entries, so a duplicate aborts the build with the old views **and** the old mapping still
in place. `bind_page_controls` fills the `SettingsUi` fields the dispatcher, the refill and the
freeze lists still read, only after that validation succeeds. Placements are stored **relative to
their row's origin**, so a conditional row collapsing or the viewport changing moves the controls
with their row instead of leaving them at their build-time frame.

One pure update description (`page_update_description`) feeds both `load_settings_from` and the
in-place refresh; a `ControlUpdate` carries the control's value and its display text separately,
because a slider's stop is not its reading (the footer text size).

Command that reproduces the page description: `scripts/cargo-test.sh settings::page_view`.
## Settings backup (export and import)

"Export settings" writes the live config as ordinary TOML under a small comment header
(`# oh-my-tab settings export`, `# format = N`); the body is therefore also a valid `config.toml`.
"Import settings" parses it with the app's own loader rather than deserializing it directly, which is
what makes both directions survive a version difference: a field this build does not know is ignored,
one it knows but rejects falls back on its own, and an older file's legacy `[quick_actions]` /
`[window_control]` sections still seed the binding list. The header's format version guards the *file
protocol* only -- it rises when the meaning of the file changes, not when the app gains settings.

Two rules keep an import from doing damage. A file without the marker is refused, so a file that merely
happens to be valid TOML cannot import as "everything at its default" and wipe the user's settings; and
`restore_local_fields` keeps this machine's own values for the login item, the absolute log path, the
keystroke panel's saved position, and the clipboard storage decisions (`enabled`, `max_entries`,
`auto_expire_days`, `clear_on_quit`) -- importing `clipboard.enabled = false` over a machine that has it
on would otherwise run the feature's disable path and delete the stored history. A re-export is
lossless for what this build understands, not for the bytes: unknown fields have nowhere to live in the
live `Config`.

## Menu-bar icon and reopening

"Hide menu bar icon" (`startup.hide_menu_bar_icon`) calls `NSStatusItem.isVisible = NO` on the live
item instead of destroying it, so menu-title refreshes, the clipboard pin's check state and the main
menu's key equivalents keep working while the icon is hidden. The switch travels with export/import
(it is a display preference, not a per-machine registration, unlike launch-at-login).

With the icon hidden the app must not become unreachable: the switcher's footer gear and the clipboard
panel's gear open the relevant settings page, and activating the app again (Finder, Spotlight,
`open -a`) is handled by `applicationShouldHandleReopen:hasVisibleWindows:`, which opens Settings
with that callback returning NO so AppKit does not also perform its generic reopen. Launching the
binary path directly is not that path: a second process is refused by the single-instance lock and
exits, so the running instance never sees it.

## Finder context menu (Finder Sync extension)

The right-click menu is the only feature with a **second process in its own bundle**. Finder Sync
extensions must run sandboxed and Finder only draws them from a plug-in it discovered, so the
extension can neither write a file nor launch an application. The split is therefore not a style
choice: the app builds the menu, the extension draws it, and every click comes back to the app.

**Message path.** The app pushes a `MenuModel` (titles already localized, icons as SF Symbol names,
each leaf carrying its action) over `<host bundle id>.finder.app2ext`. The extension caches the last
model, re-renders it per right-click, and reports a click over `<host bundle id>.finder.ext2app`.
Both directions carry the host bundle id and the app's launch instance; anything from another channel
or an earlier app process is dropped. A message larger than 64 KiB is refused before parsing.

**Why a click is not trusted.** A distributed notification can be posted by any local process, and
a menu can stay open across a settings change. The extension sends the action the user *clicked*
(from the item's `representedObject`), and the app checks it against the live config (feature on,
file type still offered, terminal still enabled) before doing anything. That is the security story
of this feature: the action set is deliberately non-destructive (create an empty file in a folder
the user right-clicked, open a configured terminal, write the clipboard), and the app re-validates
rather than trusting the message.

**Multi-selection.** The copy actions are two sets of items in one model: `Copy Path` and
`Copy SHA-256` for exactly one item (`MenuTarget::Single`, `SingleRegularFile`), and four items for
two or more (`MenuTarget::Multiple`) — paths one per line, paths on one comma-separated line, bare
digests, and `digest  name` lines. The extension filters the cached model per right-click, so the
menu is two items or four without rebuilding anything.

The two shapes are also separated in the action (`CopyPath`/`CopySha256` versus
`CopyPaths`/`CopySha256Many`), because the app has to re-validate a click after a menu may have
outlived its selection: a click whose path count no longer matches the action's promise is refused
with a message instead of doing something the label did not say. The newline layout is the raw
`join("\n")` in Finder's selection order (which is not guaranteed to be the list's display order).
The single-line layout joins with `", "` and adds no quoting: it is a list to read and paste into a
message, not a command line, so `a, b, c` is three items and a path containing `", "` is the one
ambiguity it accepts (the per-line form is the answer to that). The named digest lines follow
GNU `sha256sum`'s rule — a line prefixed with `\` when the name contains a backslash, a newline or a
carriage return, with those three characters escaped (`cksum.c`'s `strcspn (s, "\\\n\r")`, measured
2026-11-23). Which verifier can undo that is a property of the verifier, not of the text: GNU's
`sha256sum -c` undoes all three, macOS's `/usr/bin/shasum` (Perl) undoes `\\` and `\n` but not `\r`,
and macOS 26's own `/sbin/sha256sum` undoes none of them (it reads a name with an escape as a literal
path and reports the line as improperly formatted). A name containing a carriage return is therefore
verifiable with GNU coreutils only. The bare-digest form keeps the selection order, so a skipped
entry shifts every later line; the result message therefore names the skipped count whenever there
is one.

A multiple selection is not stat-ed while the menu is being built. `SingleRegularFile` stats its one
item (as before), but the four multi items are offered for any two or more, and the app skips
whatever is not a regular file when the click arrives: the menu is built on Finder's thread, and one
stalled volume must not hold it open. The bottom line is the user's: a folder in the selection is
reported as skipped, and a selection with no readable file at all gets a refusal bubble.

**The clipboard commit happens on the main thread.** The hashing worker only produces digests; the
pasteboard write, the result message and the release of the single-flight flag all run in the main
thread callback (`finishPendingSha256`), so the next click cannot replace the clipboard under a
result that is still being committed. AppKit and `NSPasteboard` are main-thread only, which the old
single-file path got wrong by copying from the worker.

**The 64 KiB cap is a product limit, not an internal detail.** A click is one notification, and
`encode` refuses anything larger; a folder's worth of paths can exceed it, so "select the whole
folder, Copy Paths" is a real case. The extension therefore encodes first and, when the click does
not fit, posts a small `ClickRefused` (never a truncated click, which would look like success). The
app answers it with a refusal bubble — but only after the same live-config check a click gets, so a
stale menu cannot speak about a feature the user has switched off. The message says the selection
carries too much data rather than blaming a count, because the cap is on the encoded message; the
settings page states the limit under the master switch. The refusal carries the same host/instance
identity as a click, so one from an earlier app process is dropped like a stale click.

**A protocol bump is answered, not cut.** v3 added the targets, the two "many" actions and
`ClickRefused`. The appex ships inside the app, but the appex *process* Finder started before an
update keeps running with v2 and would reject a v3 model — an empty menu until Finder replaced it.
The app therefore accepts a v2 `Sync` and answers it with the two single-selection items in v2's own
shapes (`targets: any` / `single_regular_file`, actions `copy_path` / `copy_sha256`), which the old
process still renders and still executes in the new app. Its `Copy Path` item is `any` in v2, so it
still appears for a multi-selection there; the click check is protocol-aware and keeps v2's
copy-the-first-path behavior instead of applying v3's "exactly one" rule to it, which would take a
working action away for the length of the window. Its next model, after Finder restarts the
extension, is the v3 one. A broadcast (config change) is v3 and is simply dropped by a v2 process
until its next `Sync`.

**Staleness / offline.** The extension syncs every 10 s. If no app message has arrived for 45 s the
model is treated as stale and no items are offered — an idle app is not mistaken for a dead one
because the sync itself keeps the timestamp fresh, and a crash expires the menu instead of leaving
clickable items behind. On an orderly quit the app sends `quit` and the extension clears at once.

**Localization.** All menu titles are localized in the app and shipped as strings, so the extension
has no `.strings`/`.xcstrings` of its own and the three locales cannot drift between the two
processes.

**Signing.** The extension needs `com.apple.security.app-sandbox`; the app does not. Sign
**inside-out**: the extension first, the app last, and the app **without** `--deep`. `codesign --deep`
on the app re-signs nested code and drops that entitlement (measured: the appex comes out with no
entitlements, and Finder then refuses to load it), and it seals the nested bundle by cdhash, so
re-signing the extension afterwards makes the parent invalid ("nested code is modified or invalid").
Inside-out leaves the parent recording the extension by requirement, so `--verify --deep --strict`
passes. `scripts/release.sh` additionally proves the staged appex still carries the entitlement and
shares the app's team.

**Election after an update.** Replacing the app makes macOS disable the extension (the system keeps
the user's election for the plugin instance it discovered, not for the new bundle). The main app
restores it once, through `pluginkit -e use`, but only when it can prove the election belonged to the
user before *our own* update: the SPUUpdaterDelegate install hooks (`willInstallUpdate:`,
`willInstallUpdateOnQuit:`) record a transaction with the appcast item's CFBundleVersion as the
expected target build, the election observed then, and the feature switch; the first launch whose
build equals that target restores it and records the attempt. A cancelled installation (the
install-phase Skip button, `SUInstallationCanceledError`) revokes the transaction; Later/Dismiss keeps
it (the update may still install at quit). Manual replacement, a different build and a missing
transaction are deliberately not restored: the user's post-quit changes are indistinguishable from an
update's, so the app only restores what it can attribute to its own update. The dev channel writes
the same record from `scripts/dev-restart.sh` before it deletes the bundle, sharing the bytes with the
Rust parser through `testdata/finder-ext-transaction.toml`. `!` (the debug election) and unknown
states are left alone. The settings row says "Disabled after the update" when the attempt failed, so
the user still knows to act.

**Rebuilds.** Finder caches the extension process. `scripts/dev-restart.sh` registers the new appex
with `pluginkit`, stops only the process whose executable is *this* worktree's appex, and prints the
election state; restarting Finder (which makes a rebuilt menu appear reliably, but closes every
window) is opt-in as `--reload-finder-extension`. A dev and a release extension enabled at the same
time put two copies of the menu in Finder; the script reports that rather than changing the user's
choice.

**A registered extension is not a working one (measured 2026-10-23).** Finder does not run the
appex itself: it asks launchd for a per-request service instance named
`gui/<uid>/<appex bundle id>.<request uuid>`, and launchd caches that instance's executable path.
A worktree that ran the extension once leaves such an instance pointing at *its* appex; delete the
worktree and every later request re-bootstraps the same bundle id, gets "will use existing" with the
dead path, then `Missing executable detected`, and the spawn fails. PlugInKit still reports the
extension as elected (`+`), System Settings still shows the switch on, and the menu is silently
empty — nothing but the unified log says otherwise. `pluginkit -a` cannot repair that: it adds a
record, it does not replace a pinned instance.

`scripts/lib/finder-extension.sh` (sourced by `dev-restart.sh`, self-tested by
`scripts/finder-extension-selftest.sh`) removes a per-request instance ***only* when the program path
launchd has pinned for it no longer exists on disk, launchd does not report a live process for it, and
its state is not `running`** (the self-test narrows removal to the labels it created through an optional
allowlist, so the production rule can be exercised without touching another app's services) — the one state Finder cannot recover from, and
the shape the incident had. An instance whose program still exists is left running, whoever owns it.
What the script does do, after registering the freshly signed appex, is stop the extension process
of *its own* appex (Finder may have started the previous build while cargo ran). Finder is restarted
only when that appex then has no extension process at all — a restart closes every Finder window —
or when `--reload-finder-extension` asks for one. Two things are never touched: the host app's own
launchd instance (`application.<host bundle id>.<pid>.<pid>`; booting it out leaves the app running
with unlinked log fds, and `--whose-instance` then reports UNVERIFIED) and an extension process of a
different appex (the packaged install, another worktree). The script reports whether the extension
process is up instead of letting "elected" stand for "works".

**Terminal adapters.** Terminals differ in how they accept a directory: a running Terminal.app or
iTerm2 opens a folder URL, while Ghostty/WezTerm/kitty/Alacritty need a fresh instance with their own
argument. `finder_menu/terminals.rs` owns one adapter per known bundle id; `open_arguments` is pure and
unit-tested, and the settings page only offers terminals LaunchServices reports as installed.

## Building and testing

`scripts/dev-restart.sh` is the normal way to run the app during development. It builds the development `.app` and re-assembles and re-signs it only when its inputs change (the built binary, the bundled resources, the signing identity), using the Apple-issued identity when one is installed (`CODESIGN_IDENTITY` overrides the discovery; signing is done without a secure timestamp so a local build never depends on Apple's timestamp service), then launches it through the per-user `launchd` domain. **Only two identities are accepted -- the Apple-issued one and the self-signed one; ad-hoc is refused**, and a failure to sign with the Apple identity fails the build unless `--allow-signing-fallback` asks for the self-signed identity on purpose. A stable signing identity is what keeps the Accessibility, Screen Recording and keychain grants alive across rebuilds; when nothing changed the existing bundle is reused, so a restart does not reset them.

**A launch is verified from the running process, never from the plist on disk.** The script waits for the app's own `[launch] pid=… executable=… version=… bundle=…` record -- written by the process itself, so it can only describe the process that wrote it -- and fails when the pid, the executable path or the version disagree, or when the process exited right after writing it. When the log window is unusable (rotated, truncated, unreadable) the run reports `build timestamp: unverified` instead of passing; that is a report, not a pass. Report the `build-version` the script prints, which is the one the process reported. `--check` verifies such a launch and then stops it, leaving neither the process nor its launchd job behind.

**One build/test/launch transaction at a time, across worktrees.** Every worktree shares one bundle id, one launchd label and one app log -- that is what keeps the TCC grants and the keychain ACL valid across rebuilds -- so two concurrent runs fight over one instance. The script takes a `lockf` claim in the git common directory before it stops anything and waits up to `--lock-wait=<sec>` (default 900) before failing with exit 75. The claim covers the transaction only: the app the script leaves running is not protected, and the next run may replace it. `scripts/dev-lock-selftest.sh` checks the claim offline, including the cross-worktree case.

The unit-test suite is headless-safe by default; clipboard image and history fixtures use isolated temporary directories per process and thread. Run it through `scripts/cargo-test.sh`: a `cargo test` filter that matches nothing exits 0 while printing `running 0 tests ... ok`, so a typo in a filter reads as a pass — the wrapper counts the executed tests and fails the run when the count is zero. It forwards every argument to `cargo test`, so a filter keeps the guard.

The CG/AX **smoke tests** are marked `#[ignore]` and need a GUI session plus an Accessibility grant:

```sh
cargo test -- --ignored
```

On a macOS GUI session, the real AppKit settings smoke test can traverse every settings page and run the post-layout checks without manual clicking:

```sh
cargo build
cargo test settings_layout_smoke -- --ignored
```

It runs the debug binary with `--smoke-settings-layout`, opens the actual settings window on the main thread, visits every page, validates their descendant view frames, and exits.

The Finder Menu settings page has its own smoke (`cargo test finder_menu_page_smoke -- --ignored`, or
`./target/debug/oh-my-tab --smoke-finder-menu`): it opens the real window on that page and asserts the
page's own contract against the live view tree. It is separate from the all-pages layout smoke because
that runner currently stops on an earlier clipboard-page assertion (see `docs/review-backlog.md`).

The overlay runtime path also has an ignored child-process smoke test. Run `cargo build` first, then `cargo test overlay_runtime_smoke -- --ignored`; its `--smoke-overlay` switch bypasses the single-instance guard so an already-running development app cannot turn the test into a false pass.

The **M2 e2e scenarios** live in `scripts/e2e/*.sh` and run through `scripts/e2e/run-all.sh`, which discovers every executable script in that directory and runs the selected ones in order. Each scenario declares the disturbances it causes in its header, one exact line per kind, and each kind has its own switch: `# E2E_STEALS_FOCUS=1` (injects a real global hotkey through the system event stream, or activates the app) needs `--include-focus`; `# E2E_COVERS_SCREEN=1` (pins a full-screen backdrop over the desktop, or captures screen content) needs `--include-screen`; `# E2E_CHANGES_PREFS=1` (touches a system preference or the user's config) needs `--include-prefs`. The gates are independent and stack -- a scenario runs only when every declaration it makes has been authorised, because agreeing to switch the frontmost app is not agreeing to have the desktop covered or a system setting changed. A marker is an exact header line: one with a trailing comment is not a marker. `--list` prints what this run would execute. The app writes the facts a scenario cannot read back through Accessibility — `--e2e-state=<path>` JSON snapshots — and the scripts assert on those plus real WindowServer state; a scenario that asserts encryption must still read the stored file itself, because a self-report is not evidence.

### Update prompt layout QA

Four development switches reach the update UI without a published release. All go through the
`scripts/dev-restart.sh` argv passthrough (it forwards any flag it does not own to the app) and
apply to that launch only.

**The prompt has two layouts, and a heading defect exists in only one of them.** With the settings
window closed the update flow renders into a standalone 640pt window; with the window open on the
About page it renders inline, in a host view the log reports as 415pt wide
(`[update-inline] host frame w=415.0`). The inline layout installs every authored frame scaled by
`415/640 = 0.648`, so the title's 576pt column becomes 373.5pt — narrower than the zh-Hans title
`有新的 Oh-My-Tab Dev 版本可用！`, which measures 387pt at 26pt bold. A check that only looks at the
standalone window therefore cannot see the defect: measure and verify the inline path.

Every prompt heading now comes from `prompt_heading_frame` and `prompt_heading_field`, which size the
field from the window width, wrap instead of truncating, and measure their height at the width the
heading is installed at (authored width times the install scale). The five constructors this replaced
each hardcoded their own width and height (456, 496 or 576pt by 28 or 32pt).

`--dump-update-prompts=<dir>` renders each update prompt state -- available, downloaded, installing,
and the information-only variant, in every locale -- to a PNG under `<dir>`. It is read by the
`--smoke-update-prompts` runner, which builds the states:

```sh
cargo build
./target/debug/oh-my-tab --smoke-update-prompts --dump-update-prompts=/tmp/prompts
```

The runner shows the real view hierarchy and tears it down inside one launch, so a screen capture
cannot catch it; `cacheDisplayInRect:` records the view instead, which makes a layout defect a file a
reviewer can open. The bare `target/debug` binary has no bundle, so its heading shows the fallback
app name instead of `Oh-My-Tab Dev`.

`--check-update-on-launch` runs one real update check one second after launch, the same call the
About page's button makes. It refuses to run unless the About page is the visible page, so the
prompt renders inline instead of in a standalone window:

```sh
SPARKLE_BUILD_VERSION=20261101000000 scripts/dev-restart.sh \
  --no-onboarding --open-settings=about --check-update-on-launch
```

The delay is required, not cosmetic. `run()` reaches that point before `NSApplication run`, and
`check_for_updates` hands Sparkle a deferred `performSelectorOnMainThread:`, which is dropped while
no run loop spins. The inline call this switch first used logged `Sparkle checkForUpdates selector
scheduled` and then nothing; the one-shot `NSTimer` fires only once the loop is running, and the log
then shows `canCheckForUpdates=true`, `Sparkle update check started` and the request context.

A check presents a prompt only when the build number is older than what the feed serves. The dev
bundle is repackaged with a fresh UTC timestamp build number only when its inputs change, and
`SPARKLE_BUILD_VERSION` is NOT part of that fingerprint (see "Building and testing"). A reused
bundle therefore keeps the number it was packaged with -- normally the one the feed already carries
-- and the check reports "up to date" with no prompt. Passing an older `SPARKLE_BUILD_VERSION`
changes the number only when the same run also repackages, which happens when the binary or a
bundled resource changed. Touch a source file first, or read the `build-version:` line the script
prints and confirm it is older than the feed's newest item before expecting a prompt.
`~/Library/Logs/oh-my-tab/oh-my-tab.log` records the whole sequence, so a check that produced no
prompt is diagnosed from that file rather than from the screen.

Two switches photograph the inline layout, which no screen capture can reach while it renders:

`--dump-inline-prompt=<dir>` writes the About page's host view to `<dir>/inline-<locale>.png` right
after the prompt is built, and `--scroll-about-to-updates` scrolls that page to the expanded update
card two seconds after launch, for a window shorter than the page. Together they show the real
inline prompt:

```sh
SPARKLE_BUILD_VERSION=20261101000000 scripts/dev-restart.sh \
  --no-onboarding --open-settings=about \
  --check-update-on-launch --dump-inline-prompt=/tmp/out
```

The launch check refuses to run when the About page is not the visible page, so the prompt cannot
land in a standalone window by accident; `--open-settings=about` is what makes the inline path
reachable. Neither switch applies to a normal launch.

**A +0 return is not an owned object.** `bitmapImageRepForCachingDisplayInRect:` and
`representationUsingType:properties:` both return autoreleased objects; the dump helper released the
bitmap once and the next run-loop autorelease-pool pop crashed in `objc_release` with
`EXC_BAD_ACCESS`. An `alloc`/`init` object is +1 and must be released after `addSubview:` retains it —
`prompt_heading_field` balances that in each caller.

### Localization and layout QA

The Debug app built by `scripts/dev-restart.sh` adds a `[TEST] English x3` option to the language selector. Selecting it repeats every English UI string three times, so long dropdown values and their surrounding rows and cards can be checked in the real settings window. The optimized development package built by `scripts/release-dev.sh` includes the same fixture through the `dev-long-text` Cargo feature; the production release scripts do not enable it. The older `--pseudo-locale` switch is still available for debug-only punctuation-based expansion.

Launch a debug build with `--layout-debug` to enable runtime settings-page assertions; peer controls crossing labels or controls, and frames escaping the document, fail fast with the page name and offending frames. Internal views inside native controls are excluded from peer comparisons.
