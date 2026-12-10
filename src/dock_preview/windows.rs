//! The window set behind one Dock preview panel.
//!
//! Collection is a directed Accessibility pass for one process, run on a worker thread (never on
//! the AppKit main thread: an unresponsive app would otherwise stall the panel open). It uses the
//! same collector as the switcher with a wider admission policy -- minimized, hidden and
//! other-desktop windows -- and keeps each window's identity so activation and close can be
//! re-checked against the app instance that was hovered, not against whatever holds that PID later.

use crate::app_identity;
use crate::dock_preview::decisions::WindowPresence;
use crate::window_collector::{self, MruMap};

/// One window card's data. Frames and images are added by the panel layer; this is what the
/// collector and the pure sorting rules agree on.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PreviewWindow {
    pub(crate) pid: i32,
    pub(crate) wid: u32,
    pub(crate) title: String,
    pub(crate) minimized: bool,
    pub(crate) app_hidden: bool,
    pub(crate) other_desktop: bool,
    /// The window is the app's focused one when it was collected.
    pub(crate) active: bool,
    /// The window's own width/height from its WindowServer bounds. A single-card panel uses it to
    /// give the card the thumbnail's own shape instead of letterboxing the preview.
    pub(crate) aspect: Option<f64>,
    /// At least one capture path can produce a frame for it now. A minimized window can show a
    /// frame if the cache still holds the last one; it cannot ask for a new capture.
    pub(crate) may_capture: bool,
}

/// One app's collected windows plus the process identity they belong to.
#[derive(Clone, Debug)]
pub(crate) struct CollectedWindows {
    pub(crate) pid: i32,
    pub(crate) identity_key: String,
    pub(crate) process_start_time_us: Option<u64>,
    /// The capture ledger's generation for this process at collection time. The preview binds its
    /// capture requests to it, so a window list from a dead process instance cannot capture a
    /// window of a newer instance that happens to reuse the PID.
    pub(crate) thumbnail_generation: u64,
    pub(crate) windows: Vec<PreviewWindow>,
}

/// Collect one app's windows for the Dock preview. Call from a worker thread.
pub(crate) fn collect(pid: i32) -> Option<CollectedWindows> {
    let focused_cgwid = unsafe { window_collector::focused_window_cgwid(pid) }.unwrap_or(0);
    let mut mru = MruMap::new();
    let collected =
        window_collector::collect_windows_for_dock_preview(&mut mru, pid, focused_cgwid);
    // This pass stages thumbnail capture scope on the calling thread; consume it on every path,
    // success or not, or the worker keeps its observations alive forever.
    drop(crate::thumbnail::take_current_scope_pass());

    let collected = collected?;
    let identity = unsafe { app_identity::resolve_app_identity(pid) };
    let mut windows: Vec<PreviewWindow> = collected
        .windows
        .into_iter()
        .filter(|window| window.window_id != 0)
        .map(|window| {
            let title = if window.window_title.trim().is_empty() {
                window.app_name.clone()
            } else {
                window.window_title.clone()
            };
            PreviewWindow {
                pid: window.pid,
                wid: window.window_id,
                title,
                minimized: window.minimized,
                app_hidden: window.app_hidden,
                other_desktop: window.on_other_desktop,
                active: window.is_active,
                aspect: {
                    let (_, _, width, height) = window.bounds;
                    (width > 1.0 && height > 1.0).then_some(width / height)
                },
                // A capture of a minimized, hidden or off-desktop window cannot succeed; those
                // cards use a cached frame when one exists, otherwise an icon placeholder.
                may_capture: !window.minimized && !window.app_hidden && !window.on_other_desktop,
            }
        })
        .collect();
    sort_windows(&mut windows);
    let anchor = windows
        .iter()
        .find(|window| !window.minimized && !window.app_hidden && !window.other_desktop)
        .or_else(|| windows.first())
        .map(|window| window.wid);
    if let Some(anchor) = anchor {
        super::dock_click::note_click_window_seed(pid, identity.process_start_time_us, anchor);
    }
    Some(CollectedWindows {
        pid,
        identity_key: identity.key,
        process_start_time_us: identity.process_start_time_us,
        thumbnail_generation: crate::thumbnail::pid_generation_now(pid),
        windows,
    })
}

/// Sort the preview's cards: the app's focused window first, everything else in the collector's
/// order (which is the MRU order when history exists and a stable AX order when it does not).
/// `sort_by` is stable, so a window without history keeps its relative place.
pub(crate) fn sort_windows(windows: &mut [PreviewWindow]) {
    windows.sort_by_key(|window| std::cmp::Reverse(window.active));
}

/// Whether the process the panel was built for is still the same instance.
///
/// The PID alone is not identity (PIDs are reused), and an unreadable start time is not proof of
/// the same instance: an action that cannot establish identity is refused rather than allowed.
pub(crate) fn process_identity_matches(
    pid: i32,
    expected_key: &str,
    expected_start_time_us: Option<u64>,
) -> bool {
    process_is_running(pid)
        && app_identity::is_same_instance(pid, expected_key, expected_start_time_us)
}

/// What CoreGraphics alone says about a window. The two refusals are kept apart because they
/// authorize different things: one may still be confirmed with Accessibility, the other may not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CgPresence {
    /// Listed, and owned by the process the card belongs to.
    Present,
    /// The WindowServer does not list the window. Accessibility can still address it (the collector
    /// admits AX-only windows), so this alone is not a refusal.
    NotListed,
    /// The WindowServer lists this id for a DIFFERENT process. That is the recycled-id case the
    /// identity check exists for: acting on it would hit someone else's window.
    OtherOwner,
    /// The query itself failed: nothing is known.
    Unreadable,
}

/// Whether the window still exists and still belongs to `pid`.
///
/// `Unknown` is not "gone": a failed query must not remove a card or claim a close succeeded.
pub(crate) fn window_presence(pid: i32, wid: u32) -> WindowPresence {
    confirm_presence(cg_presence(pid, wid), wid, || fresh_ax_window_ids(pid))
}

/// The rule [`window_presence`] applies to the CoreGraphics answer, split out so it can be asserted
/// without Accessibility. It runs on the click and close workers, never on the main thread -- the
/// tick uses the fast variant.
fn confirm_presence(
    cg: CgPresence,
    wid: u32,
    ax_window_ids: impl FnOnce() -> Option<Vec<u32>>,
) -> WindowPresence {
    match cg {
        CgPresence::Present => WindowPresence::Present,
        // An id the WindowServer assigns to another process is not something an Accessibility answer
        // may override, however recently that answer was read: it is the recycled-id refusal.
        CgPresence::OtherOwner => WindowPresence::Gone,
        // The WindowServer not listing a window is not proof the application cannot be asked about
        // it: the collector admits AX-only windows that CG does not list (the orderOut'd settings
        // dialog in `collect.rs`), and such a card is shown, so it has to stay clickable.
        CgPresence::NotListed | CgPresence::Unreadable => match ax_window_ids() {
            Some(ids) if ids.contains(&wid) => WindowPresence::Present,
            // A missing window, or a scan that could not complete, is unknown -- never "gone".
            _ => WindowPresence::Unknown,
        },
    }
}

/// The application's window ids from a scan taken now, bypassing the collector's short snapshot
/// cache: that cache can still name a window destroyed inside its window, and a click must not act
/// on one.
fn fresh_ax_window_ids(pid: i32) -> Option<Vec<u32>> {
    window_collector::get_ax_windows_for_pid_fresh(pid)
        .map(|scan| scan.windows.into_iter().map(|(cgwid, ..)| cgwid).collect())
}

/// Presence from CoreGraphics alone: no Accessibility round trip, so the main-thread tick can
/// afford it.
pub(crate) fn window_presence_fast(pid: i32, wid: u32) -> WindowPresence {
    match cg_presence(pid, wid) {
        CgPresence::Present => WindowPresence::Present,
        CgPresence::NotListed | CgPresence::OtherOwner => WindowPresence::Gone,
        CgPresence::Unreadable => WindowPresence::Unknown,
    }
}

fn cg_presence(pid: i32, wid: u32) -> CgPresence {
    match window_collector::window_presence_now(wid) {
        None => CgPresence::Unreadable,
        Some((false, _)) => CgPresence::NotListed,
        Some((true, _)) => match window_collector::owner_pid_for_cgwid(wid) {
            Some(owner) if owner == pid => CgPresence::Present,
            Some(_) => CgPresence::OtherOwner,
            None => CgPresence::Unreadable,
        },
    }
}

/// Whether the window is still something a peek may show, with "could not tell" kept apart from
/// "no longer there".
///
/// `window_presence_fast` answers "does the WindowServer still list it, owned by this process", which
/// a MINIMIZED window also satisfies: it is listed, it is just not on screen any more. So the
/// on-screen field is read as well. The three answers matter separately: a query that failed is not
/// evidence that the peek is over, and treating it as one discarded the origin in the middle of a
/// peek, which is the window a later restore has to give the front back to.
pub(crate) fn previewability_now(pid: i32, wid: u32) -> Previewability {
    match window_presence_fast(pid, wid) {
        WindowPresence::Gone => Previewability::Gone,
        WindowPresence::Unknown => Previewability::Unknown,
        WindowPresence::Present => match window_collector::window_presence_now(wid) {
            Some((false, _)) => Previewability::Gone,
            // Listed, but no longer on screen: minimized, or on another Space now.
            Some((true, Some(false))) => Previewability::Gone,
            Some((true, Some(true))) => Previewability::Present,
            // Listed without an on-screen field: it exists, but "is it on the desktop the peek would
            // raise it on" is not answered. A live peek keeps its state on that; a commit waits for a
            // positive answer rather than raising a window it cannot see.
            Some((true, None)) | None => Previewability::Unknown,
        },
    }
}

/// What a window's current state says about showing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Previewability {
    /// It can be shown now.
    Present,
    /// It cannot, and that is confirmed: closed, minimized or moved off this Space.
    Gone,
    /// The query failed or could not answer. Not evidence either way.
    Unknown,
}

/// Whether the PID currently names a live application process.
pub(crate) fn process_is_running(pid: i32) -> bool {
    unsafe {
        let app: *mut objc2::runtime::AnyObject = objc2::msg_send![
            objc2::class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: pid
        ];
        if app.is_null() {
            return false;
        }
        let terminated: objc2::runtime::Bool = objc2::msg_send![app, isTerminated];
        terminated == objc2::runtime::Bool::NO
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(wid: u32, active: bool, title: &str) -> PreviewWindow {
        PreviewWindow {
            pid: 7,
            wid,
            title: title.to_string(),
            minimized: false,
            app_hidden: false,
            other_desktop: false,
            active,
            aspect: None,
            may_capture: true,
        }
    }

    #[test]
    fn the_focused_window_leads_and_the_rest_keep_their_order() {
        let mut windows = vec![
            window(3, false, "third"),
            window(1, true, "focused"),
            window(2, false, "second"),
        ];
        sort_windows(&mut windows);
        let titles: Vec<&str> = windows.iter().map(|w| w.title.as_str()).collect();
        assert_eq!(titles, vec!["focused", "third", "second"]);
        assert_eq!(windows[0].wid, 1);
    }

    #[test]
    fn an_empty_app_has_no_cards() {
        let mut windows: Vec<PreviewWindow> = Vec::new();
        sort_windows(&mut windows);
        assert!(windows.is_empty());
    }

    /// A window the WindowServer lists needs no Accessibility round trip: the click worker would
    /// otherwise pay an AX enumeration on every activation.
    #[test]
    fn a_listed_window_does_not_ask_accessibility() {
        let answer = confirm_presence(CgPresence::Present, 11, || {
            panic!("a listed window must not trigger an AX enumeration")
        });
        assert_eq!(answer, WindowPresence::Present);
    }

    /// The reported class of defect: the collector admits AX-only windows the WindowServer does not
    /// list (an orderOut'd settings dialog), and such a card is shown. CG saying "not listed" must
    /// therefore be confirmed with Accessibility instead of refusing the click.
    #[test]
    fn an_ax_only_window_is_confirmed_present() {
        let answer = confirm_presence(CgPresence::NotListed, 11, || Some(vec![11]));
        assert_eq!(answer, WindowPresence::Present);
    }

    /// The recycled-id refusal: the WindowServer says this id belongs to another process, so no
    /// Accessibility answer may bring the click back -- it would act on someone else's window.
    #[test]
    fn a_window_owned_by_another_process_is_gone_even_when_accessibility_names_it() {
        let answer = confirm_presence(CgPresence::OtherOwner, 11, || Some(vec![11]));
        assert_eq!(answer, WindowPresence::Gone);
    }

    /// Accessibility answering without the window is not proof of absence either, and it must never
    /// be reported as "gone".
    #[test]
    fn a_window_accessibility_does_not_name_stays_unknown() {
        let answer = confirm_presence(CgPresence::NotListed, 11, || Some(vec![12]));
        assert_eq!(answer, WindowPresence::Unknown);
    }

    /// An AX scan that could not run is unknown, never "gone": that is what keeps a card from being
    /// discarded or a close from being reported as succeeded.
    #[test]
    fn an_unreadable_ax_scan_is_unknown() {
        let answer = confirm_presence(CgPresence::NotListed, 11, || None);
        assert_eq!(answer, WindowPresence::Unknown);
    }

    /// A failed CoreGraphics query is not destruction either: the same Accessibility confirmation
    /// decides it.
    #[test]
    fn an_unreadable_cg_query_is_confirmed_by_accessibility() {
        let answer = confirm_presence(CgPresence::Unreadable, 11, || Some(vec![11]));
        assert_eq!(answer, WindowPresence::Present);
    }
}
