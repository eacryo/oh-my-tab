//! Capture pipeline (flume queue + single serial-rate-limited worker), focused prewarm, and geometry retries.

use super::*;

/// How many shared-capture jobs one Dock preview panel may have queued or running. The preview
/// asks one card at a time and the ledger is the only owner of this number: a preview that asked
/// after a stale ledger read cannot exceed it, because the check and the insert share one lock.
const MAX_DOCK_IN_FLIGHT: usize = 4;

/// Capture priority. Higher values run first; equal priorities retain initial FIFO
/// order. Startup prewarm work can be promoted in place by later selected/visible
/// requests without duplicating the job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CapturePriority {
    Startup,
    FocusedPrewarm,
    NewWindow,
    Prefetch,
    Visible,
    Activation,
    Selected,
}

impl CapturePriority {
    fn label(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::NewWindow => "new-window",
            Self::FocusedPrewarm => "focused-prewarm",
            Self::Prefetch => "prefetch",
            Self::Visible => "visible",
            Self::Activation => "activation",
            Self::Selected => "selected",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FocusedPrewarmTarget {
    pub(super) pid: i32,
    pub(super) wid: u32,
    pub(super) pid_generation: u64,
    pub(super) target_revision: u64,
    pub(super) needs_resolution: bool,
    pub(super) consecutive_failures: u8,
    pub(super) next_attempt: Instant,
}

/// The hidden-overlay prewarm has one resident utility thread and one latest target;
/// it never creates a thread per capture and stale PID generations are rejected by the
/// normal capture-state gate.
pub(super) static FOCUSED_PREWARM_TARGET: LazyLock<Mutex<Option<FocusedPrewarmTarget>>> =
    LazyLock::new(|| Mutex::new(None));
static FOCUSED_PREWARM_TARGET_REVISION: AtomicU64 = AtomicU64::new(0);
pub(super) static FOCUSED_PREWARM_WORKER_STARTED: AtomicBool = AtomicBool::new(false);
pub(super) static FOCUSED_PREWARM_EPOCH: AtomicU64 = AtomicU64::new(0);
pub(super) static FOCUSED_PREWARM_ACTIVE_GENERATION: AtomicU64 = AtomicU64::new(0);
static FOCUSED_PREWARM_WAKE: LazyLock<(Mutex<()>, Condvar)> =
    LazyLock::new(|| (Mutex::new(()), Condvar::new()));

fn focused_prewarm_enabled() -> bool {
    crate::config::focused_thumbnail_prewarm_enabled() && crate::theme::thumbnails_enabled_setting()
}

pub(super) fn next_focused_prewarm_target_revision() -> u64 {
    FOCUSED_PREWARM_TARGET_REVISION
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1)
        .max(1)
}

pub(super) fn focused_prewarm_revision_is_current(revision: Option<u64>) -> bool {
    revision
        .is_none_or(|revision| FOCUSED_PREWARM_TARGET_REVISION.load(Ordering::Acquire) == revision)
}

pub(super) fn invalidate_focused_prewarm_target(
    should_clear: impl FnOnce(Option<&FocusedPrewarmTarget>) -> bool,
    reason: &str,
) -> bool {
    let mut target_guard = FOCUSED_PREWARM_TARGET.lock().unwrap();
    if !should_clear(target_guard.as_ref()) {
        return false;
    }
    let cleared = target_guard.take();
    let revision = next_focused_prewarm_target_revision();
    if let Some(target) = cleared {
        log_debug!(
            "[thumb] focused prewarm target invalidated pid={} wid={} revision={} reason={}",
            target.pid,
            target.wid,
            revision,
            reason
        );
    } else {
        log_debug!(
            "[thumb] focused prewarm target invalidated revision={} reason={}",
            revision,
            reason
        );
    }
    true
}

pub(super) fn focused_prewarm_due(
    now: Instant,
    last_capture: Option<Instant>,
    next_attempt: Instant,
) -> bool {
    focused_prewarm_ready_at(last_capture, next_attempt) <= now
}

pub(super) fn focused_prewarm_ready_at(
    last_capture: Option<Instant>,
    next_attempt: Instant,
) -> Instant {
    last_capture
        .map(|captured| captured + Duration::from_millis(FOCUSED_PREWARM_INTERVAL_MS))
        .map_or(next_attempt, |cache_ready| cache_ready.max(next_attempt))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FocusedPrewarmExitAction {
    Stopped,
    Restart,
}

pub(super) fn focused_prewarm_exit_action(
    worker_epoch: u64,
    current_epoch: u64,
    prewarm_enabled: bool,
    target_present: bool,
) -> FocusedPrewarmExitAction {
    if prewarm_enabled && target_present && worker_epoch != current_epoch {
        // A changed epoch means stop/re-enable raced with cleanup. Panic exits are deliberately
        // fail-stop: a poisoned mutex must not trigger an automatic restart loop.
        return FocusedPrewarmExitAction::Restart;
    }
    FocusedPrewarmExitAction::Stopped
}

pub(super) fn claim_focused_prewarm_worker(epoch: u64) -> bool {
    if FOCUSED_PREWARM_WORKER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    let active_generation = epoch.wrapping_add(1).max(1);
    FOCUSED_PREWARM_ACTIVE_GENERATION.store(active_generation, Ordering::Release);
    true
}

pub(super) fn release_focused_prewarm_worker(worker_generation: u64) -> bool {
    let active_generation = worker_generation.wrapping_add(1).max(1);
    if FOCUSED_PREWARM_ACTIVE_GENERATION
        .compare_exchange(active_generation, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // A different generation owns the worker slot; an old worker must not clear it.
        return false;
    }
    FOCUSED_PREWARM_WORKER_STARTED
        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

fn finish_focused_prewarm_worker(worker_generation: u64, panicked: bool) {
    if !release_focused_prewarm_worker(worker_generation) {
        return;
    }
    if panicked {
        // Do not touch any mutex after a worker panic: the panic may have poisoned the lock that
        // caused it. A later activation can create a fresh target and explicitly retry.
        log_info!("[thumb] focused prewarm worker panicked; automatic restart disabled");
        return;
    }
    let action = focused_prewarm_exit_action(
        worker_generation,
        FOCUSED_PREWARM_EPOCH.load(Ordering::Acquire),
        focused_prewarm_enabled(),
        FOCUSED_PREWARM_TARGET.lock().unwrap().is_some(),
    );
    if action == FocusedPrewarmExitAction::Restart {
        start_focused_prewarm_worker();
    }
}

#[derive(Clone, Copy)]
pub(super) struct PendingCapture {
    pub(super) target_px_h: u32,
    pub(super) priority: CapturePriority,
    pub(super) sequence: u64,
    pub(super) token: u64,
    pub(super) pid_generation: u64,
    pub(super) activation_at: Option<Instant>,
    freshness_sequence: u64,
    pub(super) enqueued_at: Instant,
    pub(super) ready_since: Instant,
    pub(super) running: bool,
    pub(super) geometry_retry_not_before: Option<Instant>,
    pub(super) geometry_retry_attempts: u8,
    pub(super) geometry_retry_started_at: Option<Instant>,
    /// Dock-preview capture epoch this request belongs to, `None` for every other producer.
    /// Checked immediately before a capture so a request from a panel that was already replaced
    /// (or whose feature was turned off) never reaches the system capture call.
    pub(super) dock_ticket: Option<u64>,
    focused_target_revision: Option<u64>,
    /// Appearance (light/dark) transition recapture: blank frames MAY overwrite the
    /// cached frame -- a stale-appearance frame clashes with every other card worse
    /// than a temporary blank. Merging requests propagates the flag with OR.
    pub(super) appearance_refresh: bool,
    /// The task owns a blank-retry slot; the worker releases it when the task terminates
    /// without reaching the normal cache-store path.
    pub(super) blank_retry: bool,
}

#[derive(Clone, Copy)]
pub(super) struct CaptureJob {
    pub(super) key: ThumbKey,
    pub(super) target_px_h: u32,
    pub(super) priority: CapturePriority,
    pub(super) token: u64,
    pub(super) pid_generation: u64,
    pub(super) activation_at: Option<Instant>,
    pub(super) freshness_sequence: u64,
    pub(super) enqueued_at: Instant,
    pub(super) ready_since: Instant,
    pub(super) appearance_refresh: bool,
    pub(super) focused_target_revision: Option<u64>,
    pub(super) blank_retry: bool,
    pub(super) dock_ticket: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureJobResult {
    Finished,
    BlankRetryScheduled,
    GeometryDeferred,
    SpaceTransitionDeferred(Instant),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActivationRequestResult {
    Enqueued,
    Merged { running: bool },
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BlankRetryEnqueueResult {
    Enqueued,
    Merged,
    Dropped,
}

#[derive(Clone, Copy, Debug, Eq)]
pub(super) struct GeometryRetryDeadline {
    pub(super) deadline: Instant,
    pub(super) sequence: u64,
    pub(super) attempt: u8,
}

impl PartialEq for GeometryRetryDeadline {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline && self.sequence == other.sequence
    }
}

// `attempt` is diagnostic metadata only; equality and ordering identify a wake by

impl Ord for GeometryRetryDeadline {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        other
            .deadline
            .cmp(&self.deadline)
            .then_with(|| self.sequence.cmp(&other.sequence))
    }
}

impl PartialOrd for GeometryRetryDeadline {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GeometryDeferResult {
    Deferred(GeometryRetryDeadline),
    Exhausted,
    Stale,
}

/// Tracks the highest target, priority, and lifecycle token for queued/in-flight
/// requests. The channel is only a count/wakeup mechanism; on each wake the worker
/// selects the highest-priority job here instead of inheriting channel FIFO order.
/// One row per PID: its incarnation counter and whether it was terminated.
///
/// Both live in one map so there is no second container to bound, and no capacity is used as race
/// protection: correctness comes from `generation`, which a stale observation cannot move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct PidRow {
    pub(super) generation: u64,
    pub(super) terminated: bool,
}

/// The process-local generation allocator. It only increases and is never reclaimed, so a reclaimed
/// PID's next generation is greater than any it ever had -- which is what keeps a stale job from
/// being re-admitted when its row comes back.
static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
#[derive(Default)]
pub(super) struct CaptureState {
    pub(super) desired: HashMap<ThumbKey, PendingCapture>,
    /// One row per PID: generation and terminate mark together (see `PidRow`).
    ledger: HashMap<i32, PidRow>,
    /// Set when an entry point created a row; the caller reclaims after releasing the lock.
    grew_since_reclaim: bool,
    next_sequence: u64,
    next_token: u64,
    next_freshness_sequence: u64,
}

impl CaptureState {
    fn next_counter(counter: &mut u64) -> u64 {
        *counter = counter.wrapping_add(1);
        if *counter == 0 {
            *counter = 1;
        }
        *counter
    }

    #[cfg(test)]
    pub(super) fn request(
        &mut self,
        key: ThumbKey,
        target_px_h: u32,
        priority: CapturePriority,
    ) -> bool {
        let pid_generation = self.pid_generation(key.pid);
        self.request_for_generation(key, target_px_h, priority, pid_generation, false, None)
    }

    pub(super) fn request_for_generation(
        &mut self,
        key: ThumbKey,
        target_px_h: u32,
        priority: CapturePriority,
        pid_generation: u64,
        appearance_refresh: bool,
        dock_ticket: Option<u64>,
    ) -> bool {
        if !self.job_is_current(key.pid, pid_generation) {
            return false;
        }
        let freshness_sequence = Self::next_counter(&mut self.next_freshness_sequence);
        match self.desired.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                let sequence = Self::next_counter(&mut self.next_sequence);
                let token = Self::next_counter(&mut self.next_token);
                let now = Instant::now();
                entry.insert(PendingCapture {
                    target_px_h,
                    priority,
                    sequence,
                    token,
                    pid_generation,
                    activation_at: None,
                    freshness_sequence: 0,
                    enqueued_at: now,
                    ready_since: now,
                    running: false,
                    geometry_retry_not_before: None,
                    geometry_retry_attempts: 0,
                    geometry_retry_started_at: None,
                    dock_ticket,
                    focused_target_revision: None,
                    appearance_refresh,
                    blank_retry: false,
                });
                true
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let pending = entry.get_mut();
                pending.target_px_h = pending.target_px_h.max(target_px_h);
                pending.priority = pending.priority.max(priority);
                pending.appearance_refresh |= appearance_refresh;
                // A merged Dock-preview request moves to the newest epoch of that producer. A
                // request from another producer clears the Dock ticket instead of inheriting it:
                // the shared job must never be dropped because a preview that queued it first went
                // away, or the switcher's own frame would be lost with it.
                match (dock_ticket, pending.dock_ticket) {
                    (Some(ticket), Some(_)) => pending.dock_ticket = Some(ticket),
                    (Some(_), None) => {}
                    (None, _) => pending.dock_ticket = None,
                }
                if priority == CapturePriority::Selected && pending.activation_at.take().is_some() {
                    pending.freshness_sequence = freshness_sequence;
                }
                false
            }
        }
    }

    fn set_focused_target_revision(&mut self, key: ThumbKey, target_revision: u64) {
        if let Some(pending) = self.desired.get_mut(&key) {
            if pending.priority == CapturePriority::FocusedPrewarm {
                pending.focused_target_revision = Some(target_revision);
            }
        }
    }

    pub(super) fn request_activation(
        &mut self,
        key: ThumbKey,
        target_px_h: u32,
        activated_at: Instant,
        pid_generation: u64,
    ) -> ActivationRequestResult {
        if !self.job_is_current(key.pid, pid_generation) {
            return ActivationRequestResult::Rejected;
        }
        let inserted = self.request_for_generation(
            key,
            target_px_h,
            CapturePriority::Activation,
            pid_generation,
            false,
            None,
        );
        if let Some(pending) = self.desired.get_mut(&key) {
            // Duplicate scheduling of the SAME activation token (the 808 path and
            // the backstop path arriving within one external activation) must not
            // advance freshness: it would append a redundant follow-up capture to
            // the running job. A genuinely new activation (different token) still
            // advances it.
            if pending.activation_at != Some(activated_at) {
                let freshness_sequence = Self::next_counter(&mut self.next_freshness_sequence);
                pending.activation_at = Some(activated_at);
                pending.freshness_sequence = freshness_sequence;
            }
        }
        if inserted {
            ActivationRequestResult::Enqueued
        } else {
            ActivationRequestResult::Merged {
                running: self
                    .desired
                    .get(&key)
                    .is_some_and(|pending| pending.running),
            }
        }
    }

    #[cfg(test)]
    pub(super) fn take_next(&mut self) -> Option<CaptureJob> {
        self.take_next_for(false)
    }

    #[cfg(test)]
    pub(super) fn take_next_for(&mut self, interaction_active: bool) -> Option<CaptureJob> {
        self.take_next_for_at(interaction_active, Instant::now())
    }

    fn geometry_retry_ready(pending: &PendingCapture, now: Instant) -> bool {
        pending
            .geometry_retry_not_before
            .is_none_or(|not_before| not_before <= now)
    }

    pub(super) fn take_next_for_at(
        &mut self,
        interaction_active: bool,
        now: Instant,
    ) -> Option<CaptureJob> {
        let key = self
            .desired
            .iter()
            .filter(|(_, pending)| {
                !pending.running
                    && (!interaction_active || pending.priority >= CapturePriority::Visible)
                    && Self::geometry_retry_ready(pending, now)
            })
            .min_by_key(|(_, pending)| (Reverse(pending.priority), pending.sequence))
            .map(|(key, _)| *key)?;
        let pending = self.desired.get_mut(&key)?;
        pending.running = true;
        pending.geometry_retry_not_before = None;
        Some(CaptureJob {
            key,
            target_px_h: pending.target_px_h,
            priority: pending.priority,
            token: pending.token,
            pid_generation: pending.pid_generation,
            activation_at: pending.activation_at,
            freshness_sequence: pending.freshness_sequence,
            enqueued_at: pending.enqueued_at,
            ready_since: pending.ready_since,
            appearance_refresh: pending.appearance_refresh,
            focused_target_revision: pending.focused_target_revision,
            blank_retry: pending.blank_retry,
            dock_ticket: pending.dock_ticket,
        })
    }

    pub(super) fn is_current(&self, job: CaptureJob) -> bool {
        self.job_is_current(job.key.pid, job.pid_generation)
            && self
                .desired
                .get(&job.key)
                .is_some_and(|pending| pending.token == job.token)
    }

    pub(super) fn defer_geometry_transition(
        &mut self,
        job: CaptureJob,
        now: Instant,
    ) -> GeometryDeferResult {
        let started_at = self
            .desired
            .get(&job.key)
            .and_then(|pending| pending.geometry_retry_started_at)
            .unwrap_or(now);
        let attempt = self
            .desired
            .get(&job.key)
            .map_or(0, |pending| pending.geometry_retry_attempts);
        self.defer_transition_until(job, now, now + geometry_retry_delay(attempt), started_at)
    }

    pub(super) fn defer_space_transition(
        &mut self,
        job: CaptureJob,
        now: Instant,
        deadline: Instant,
    ) -> GeometryDeferResult {
        let started_at = self
            .desired
            .get(&job.key)
            .and_then(|pending| pending.geometry_retry_started_at)
            .unwrap_or(now);
        self.defer_transition_until(job, now, deadline.max(now), started_at)
    }

    fn defer_transition_until(
        &mut self,
        job: CaptureJob,
        now: Instant,
        deadline: Instant,
        started_at: Instant,
    ) -> GeometryDeferResult {
        if !self.is_current(job) {
            return GeometryDeferResult::Stale;
        }
        let Some(pending) = self.desired.get_mut(&job.key) else {
            return GeometryDeferResult::Stale;
        };
        if !pending.running {
            return GeometryDeferResult::Stale;
        }
        // Restore only the same live job during a geometry transition; a token or generation
        // mismatch must never resurrect stale or cancelled work.
        pending.geometry_retry_started_at.get_or_insert(started_at);
        if pending.geometry_retry_attempts >= GEOMETRY_RETRY_MAX_ATTEMPTS
            || now.duration_since(started_at) >= GEOMETRY_RETRY_BUDGET
        {
            self.desired.remove(&job.key);
            return GeometryDeferResult::Exhausted;
        }
        let attempt = pending.geometry_retry_attempts;
        pending.geometry_retry_attempts += 1;
        pending.running = false;
        pending.geometry_retry_not_before = Some(deadline);
        pending.ready_since = deadline;
        GeometryDeferResult::Deferred(GeometryRetryDeadline {
            deadline,
            sequence: next_geometry_retry_sequence(),
            attempt: attempt + 1,
        })
    }

    /// The final gate before a job reaches the system capture call. A Dock job's ticket may have
    /// been replaced by a newer preview epoch (both then stale) or cleared by a normal producer
    /// merging into it; the ledger, not the job's copy, decides.
    pub(super) fn dock_job_may_capture(&mut self, key: ThumbKey, ticket: Option<u64>) -> bool {
        let Some(ticket) = ticket else {
            return true;
        };
        match self
            .desired
            .get(&key)
            .and_then(|pending| pending.dock_ticket)
        {
            // A normal producer merged: the frame is still owed to it.
            None => true,
            Some(ledger_ticket) => {
                let current = crate::thumbnail::current_dock_capture_epoch();
                if ledger_ticket == current {
                    true
                } else {
                    let _ = ticket;
                    self.desired.remove(&key);
                    false
                }
            }
        }
    }

    pub(super) fn finish(&mut self, job: CaptureJob) -> bool {
        let Some(pending) = self.desired.get_mut(&job.key) else {
            return false;
        };
        if pending.token != job.token || pending.pid_generation != job.pid_generation {
            return false;
        }
        if pending.target_px_h > job.target_px_h
            || pending.priority > job.priority
            || pending.freshness_sequence > job.freshness_sequence
            // The job ran for the Dock preview (or a Dock ticket merged away); if the ledger's
            // ticket no longer matches the job's copy, another producer's request has merged and
            // must be kept for the worker instead of being finished off by this job.
            || pending.dock_ticket != job.dock_ticket
            // An appearance refresh merging into a running job changes none of the
            // three fields above, so it needs its own check -- otherwise finish()
            // silently swallows the theme recapture and the window keeps a
            // stale-appearance frame.
            || (pending.appearance_refresh && !job.appearance_refresh)
        {
            pending.running = false;
            pending.ready_since = Instant::now();
            pending.geometry_retry_not_before = None;
            pending.geometry_retry_attempts = 0;
            pending.geometry_retry_started_at = None;
            true
        } else {
            self.desired.remove(&job.key);
            false
        }
    }

    pub(super) fn clear_blank_retry_marker(&mut self, job: CaptureJob) -> bool {
        if !job.blank_retry {
            return false;
        }
        let Some(pending) = self.desired.get_mut(&job.key) else {
            return false;
        };
        if pending.token != job.token || pending.pid_generation != job.pid_generation {
            return false;
        }
        let was_set = pending.blank_retry;
        pending.blank_retry = false;
        was_set
    }

    fn discard_deferred(&mut self, job: CaptureJob) -> bool {
        if !self.is_current(job) {
            return false;
        }
        let Some(pending) = self.desired.get(&job.key) else {
            return false;
        };
        if pending.running || pending.geometry_retry_not_before.is_none() {
            return false;
        }
        self.desired.remove(&job.key);
        true
    }

    /// Whether a job stamped with `generation` still describes the pid's current incarnation.
    ///
    /// The generation -- not the terminate mark alone -- is what decides: a reclaimed pid comes back
    /// with a higher generation, so an old job cannot be re-admitted, and a terminated pid is refused
    /// whatever its generation.
    fn job_is_current(&self, pid: i32, generation: u64) -> bool {
        // A MISSING row approves nothing. It used to mean "the pid was never seen, so generation 0
        // is current", which re-admitted an old job after its terminated row was reclaimed: the
        // job had captured generation 0 before any row existed, and the row's later removal made
        // that value legal again. `pid_generation` now creates the row on first use (see below), so
        // a caller that holds a generation is always paired with a row.
        match self.ledger.get(&pid) {
            Some(row) => !row.terminated && row.generation == generation,
            None => false,
        }
    }

    /// Whether the pid had no row before this call (the growth trigger for reclaim).
    pub(super) fn cancel_pid(&mut self, pid: i32) -> bool {
        let is_new = !self.ledger.contains_key(&pid);
        let row = self.ledger.entry(pid).or_default();
        row.generation = next_generation();
        row.terminated = true;
        self.desired.retain(|key, _| key.pid != pid);
        is_new
    }

    pub(super) fn invalidate_window(&mut self, key: ThumbKey) -> bool {
        self.desired.remove(&key).is_some()
    }

    /// Whether the pid had no row before this call.
    pub(super) fn activate_pid(&mut self, pid: i32) -> bool {
        let is_new = !self.ledger.contains_key(&pid);
        let row = self.ledger.entry(pid).or_default();
        row.generation = next_generation();
        row.terminated = false;
        self.desired.retain(|key, _| key.pid != pid);
        is_new
    }

    pub(super) fn cancel_all(&mut self) {
        self.desired.clear();
    }

    /// The pid's current generation, minting a row (with a unique generation) on first use.
    ///
    /// Minting here is what makes "no row" unambiguous: a generation handed to a job always refers
    /// to a row, so reclaiming that row can never make the value legal again.
    /// The pid's current generation, minting a row (with a unique generation) on first use.
    ///
    /// Minting here is what makes "no row" unambiguous: a generation handed to a job always
    /// refers to a row, so reclaiming that row can never make the value legal again.
    ///
    /// A NEW row is a growth event, so this triggers a reclaim once the caller releases the lock.
    /// Doing it here rather than at each call site matters: this is the entry point every
    /// ordinary enqueue, activation refresh, prewarm and AX notification uses, and a single
    /// forgotten caller is how a pid's whole lifecycle ends up never reclaiming anything.
    /// The number of jobs the ledger currently considers in flight. The Dock preview budgets its
    /// own requests against the real number instead of guessing from its card timers.
    pub(super) fn in_flight(&self) -> usize {
        self.desired
            .values()
            .filter(|pending| pending.running)
            .count()
    }

    pub(super) fn pid_generation(&mut self, pid: i32) -> u64 {
        let (generation, grew) = self.pid_generation_reporting_growth(pid);
        if grew {
            self.grew_since_reclaim = true;
        }
        generation
    }

    /// The pid's generation, and whether this call CREATED the row.
    ///
    /// Every growth entry point has to report growth, not just `activate_pid`/`cancel_pid`: a
    /// first generation query can create a row before a launch notification arrives, and if only
    /// those two triggered reclaim the pid's whole lifecycle would never reclaim anything.
    pub(super) fn pid_generation_reporting_growth(&mut self, pid: i32) -> (u64, bool) {
        match self.ledger.get(&pid) {
            Some(row) => (row.generation, false),
            None => {
                let generation = next_generation();
                self.ledger.insert(
                    pid,
                    PidRow {
                        generation,
                        terminated: false,
                    },
                );
                (generation, true)
            }
        }
    }

    /// The ledger's pids, for the bound assertion.
    #[cfg(test)]
    pub(super) fn ledger_pids(&self) -> std::collections::HashSet<i32> {
        self.ledger.keys().copied().collect()
    }

    /// Drop rows the observation proved dead, using a generation-stamped observation.
    ///
    /// `observed` records each row's generation AT QUERY TIME. A row is only eligible when its
    /// generation still matches: a row created or bumped while the query ran was never looked at,
    /// so acting on the old answer would delete a fresh incarnation or clear a newer terminate
    /// mark. Without this the reclaim is itself a time-of-check / time-of-use hole.
    pub(super) fn reclaim(
        &mut self,
        observed: &std::collections::HashMap<i32, u64>,
        live_pids: &std::collections::HashSet<i32>,
    ) {
        // Clear the request that this query was started for, but keep any growth that happened WHILE
        // it ran: those rows were never observed, so they still need a reclaim of their own.
        // Ask BEFORE the retain: afterwards an unobserved row may already be gone, so the question
        // would answer "nothing pending" exactly when something is.
        let unobserved_growth = self.ledger.keys().any(|pid| !observed.contains_key(pid));
        self.grew_since_reclaim = unobserved_growth;
        let referenced: std::collections::HashSet<i32> =
            self.desired.keys().map(|key| key.pid).collect();
        self.ledger.retain(|pid, row| {
            let unchanged = observed.get(pid) == Some(&row.generation);
            // A row the query never saw, or one whose generation moved, stays.
            !unchanged || live_pids.contains(pid) || referenced.contains(pid)
        });
    }

    /// The generations as they are now, for a query to carry back and compare.
    /// Whether an entry point created a row since the last reclaim.
    pub(super) fn growth_pending(&self) -> bool {
        self.grew_since_reclaim
    }

    /// Whether the pid has a row.
    #[cfg(test)]
    pub(super) fn has_row(&self, pid: i32) -> bool {
        self.ledger.contains_key(&pid)
    }

    pub(super) fn generations_snapshot(&self) -> std::collections::HashMap<i32, u64> {
        self.ledger
            .iter()
            .map(|(pid, row)| (*pid, row.generation))
            .collect()
    }
}

pub(super) static CAPTURE_STATE: LazyLock<Mutex<CaptureState>> =
    LazyLock::new(|| Mutex::new(CaptureState::default()));

/// The process generation the ledger holds for `pid` right now. A collector records it with the
/// window list, so a preview capture is bound to the process instance that was actually collected.
pub(super) fn pid_generation_now(pid: i32) -> u64 {
    CAPTURE_STATE.lock().unwrap().pid_generation(pid)
}

/// Window keys with a queued or running capture job.
pub(super) fn pending_window_keys() -> Vec<(i32, u32)> {
    CAPTURE_STATE
        .lock()
        .unwrap()
        .desired
        .keys()
        .map(|key| (key.pid, key.wid))
        .collect()
}

/// How many capture jobs the ledger currently has running, for the Dock preview's in-flight budget.
pub(super) fn in_flight_now() -> usize {
    CAPTURE_STATE.lock().unwrap().in_flight()
}
static JOB_TX: OnceLock<flume::Sender<()>> = OnceLock::new();
static THUMB_ENQUEUED: AtomicU64 = AtomicU64::new(0);
static THUMB_INTERACTION_DEFERRED: AtomicU64 = AtomicU64::new(0);
static THUMB_TRANSITION_DEFERRED: AtomicU64 = AtomicU64::new(0);
static THUMB_GEOMETRY_RETRY_EXHAUSTED: AtomicU64 = AtomicU64::new(0);
static THUMB_COMPLETED: AtomicU64 = AtomicU64::new(0);
static THUMB_CAPTURE_FAILED: AtomicU64 = AtomicU64::new(0);
static THUMB_QUEUE_TOTAL_MS: AtomicU64 = AtomicU64::new(0);
static THUMB_QUEUE_MAX_MS: AtomicU64 = AtomicU64::new(0);
static THUMB_QUEUE_SAMPLES: AtomicU64 = AtomicU64::new(0);
static THUMB_CAPTURE_TOTAL_MS: AtomicU64 = AtomicU64::new(0);
static THUMB_CAPTURE_MAX_MS: AtomicU64 = AtomicU64::new(0);
static THUMB_GEOMETRY_REJECTED: AtomicU64 = AtomicU64::new(0);
static THUMB_GEOMETRY_TOO_SMALL: AtomicU64 = AtomicU64::new(0);
static THUMB_GEOMETRY_SOURCE_ASPECT: AtomicU64 = AtomicU64::new(0);
static THUMB_GEOMETRY_EXPECTED_ASPECT: AtomicU64 = AtomicU64::new(0);
static THUMB_OFFSCREEN_FULL: AtomicU64 = AtomicU64::new(0);
static THUMB_OFFSCREEN_FALLBACK: AtomicU64 = AtomicU64::new(0);
static THUMB_OFFSCREEN_ASPECT_ANOMALY: AtomicU64 = AtomicU64::new(0);
static GEOMETRY_RETRY_SCHEDULER: OnceLock<flume::Sender<GeometryRetryDeadline>> = OnceLock::new();
static GEOMETRY_RETRY_SEQUENCE: AtomicU64 = AtomicU64::new(0);
const GEOMETRY_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(300);
const GEOMETRY_RETRY_MAX_DELAY: Duration = Duration::from_secs(2);
pub(super) const GEOMETRY_RETRY_MAX_ATTEMPTS: u8 = 6;
const GEOMETRY_RETRY_BUDGET: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct GeometryTransitionProbeState {
    space_signature: Vec<u32>,
    unstable_streak: u8,
    stable_streak: u8,
    pub(super) active: bool,
}

#[derive(Clone, Debug, Default)]
pub(super) struct GeometryProbeSnapshot {
    pub(super) active: bool,
    pub(super) abnormal_windows: HashSet<u32>,
    pub(super) abnormal_details: HashMap<u32, GeometryAnomaly>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct GeometryAnomaly {
    pub(super) center_residual: (f64, f64),
    pub(super) center_shift: bool,
    pub(super) transform_changed: bool,
    pub(super) heavily_clipped: bool,
}

/// Normalize the CGS presentation bounds into the public CG window-bounds space.
/// On current macOS, CGSGetOnscreenWindowBounds returns the opposite origin from
/// kCGWindowBounds, so their centers must not be compared directly; presentation
/// width and height are still used as reported.
fn normalized_presentation_center(presentation_bounds: CGRect) -> (f64, f64) {
    (
        -presentation_bounds.x + presentation_bounds.w / 2.0,
        -presentation_bounds.y + presentation_bounds.h / 2.0,
    )
}

/// Return the residual between the normalized presentation center and public center.
pub(super) fn normalized_center_residual(
    public_bounds: (f64, f64, f64, f64),
    presentation_bounds: CGRect,
) -> (f64, f64) {
    let public_center = (
        public_bounds.0 + public_bounds.2 / 2.0,
        public_bounds.1 + public_bounds.3 / 2.0,
    );
    let presentation_center = normalized_presentation_center(presentation_bounds);
    (
        presentation_center.0 - public_center.0,
        presentation_center.1 - public_center.1,
    )
}

pub(super) fn center_shift_exceeds(bounds: (f64, f64, f64, f64), residual: (f64, f64)) -> bool {
    residual.0.abs() > (bounds.2 * 0.25).max(80.0) || residual.1.abs() > (bounds.3 * 0.25).max(80.0)
}

pub(super) fn presentation_is_heavily_clipped(
    public_bounds: (f64, f64, f64, f64),
    presentation_bounds: CGRect,
) -> bool {
    let normal_area = public_bounds.2.max(0.0) * public_bounds.3.max(0.0);
    let visible_area = presentation_bounds.w.max(0.0) * presentation_bounds.h.max(0.0);
    normal_area > 0.0 && visible_area / normal_area < 0.25
}

pub(super) fn geometry_anomaly(
    public_bounds: (f64, f64, f64, f64),
    transform: skylight::CGAffineTransform,
    presentation_bounds: CGRect,
) -> Option<GeometryAnomaly> {
    let center_residual = normalized_center_residual(public_bounds, presentation_bounds);
    let center_shift = center_shift_exceeds(public_bounds, center_residual);
    let transform_changed = (transform.a - 1.0).abs()
        + (transform.d - 1.0).abs()
        + transform.b.abs()
        + transform.c.abs()
        > 0.15;
    let heavily_clipped = presentation_is_heavily_clipped(public_bounds, presentation_bounds);
    (center_shift || transform_changed || heavily_clipped).then_some(GeometryAnomaly {
        center_residual,
        center_shift,
        transform_changed,
        heavily_clipped,
    })
}

pub(super) fn geometry_capture_should_defer(
    snapshot: &GeometryProbeSnapshot,
    window_id: u32,
) -> bool {
    // During a global transition guard every window; after hysteresis exits, guard only
    // the target window still abnormal in this sample.
    snapshot.active || snapshot.abnormal_windows.contains(&window_id)
}

/// The detector is intentionally heuristic: private CGS geometry is sampled together
/// with the public current-Space window set. A Space change clears only the old window
/// set's evidence; the current set may still activate on its own sample.
static GEOMETRY_TRANSITION_PROBE: LazyLock<Mutex<GeometryTransitionProbeState>> =
    LazyLock::new(|| Mutex::new(GeometryTransitionProbeState::default()));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GeometryProbeTransition {
    None,
    Activated,
    Deactivated,
}

pub(super) fn update_geometry_probe_state(
    state: &mut GeometryTransitionProbeState,
    signature: &[u32],
    abnormal_count: usize,
) -> GeometryProbeTransition {
    if state.space_signature != signature {
        // A Space change clears evidence for the old window set; the current new set may
        // still activate independently if this sample reaches the abnormality threshold.
        state.space_signature = signature.to_vec();
        state.unstable_streak = 0;
        state.stable_streak = 0;
        state.active = false;
    }

    if abnormal_count >= 2 {
        state.unstable_streak = state.unstable_streak.saturating_add(1);
        state.stable_streak = 0;
        if !state.active {
            state.active = true;
            return GeometryProbeTransition::Activated;
        }
    } else if state.active {
        state.stable_streak = state.stable_streak.saturating_add(1);
        if state.stable_streak >= 2 {
            state.active = false;
            state.unstable_streak = 0;
            return GeometryProbeTransition::Deactivated;
        }
    } else {
        state.stable_streak = 0;
    }
    GeometryProbeTransition::None
}

/// Sample up to three ordinary windows in the current Space and detect simultaneous
/// abnormal transforms. Two consecutive samples below the abnormal threshold are required
/// to leave the state; a Space change clears only the old set's evidence.
fn window_server_geometry_transition_snapshot() -> GeometryProbeSnapshot {
    let windows = crate::window_collector::ordinary_onscreen_window_bounds();
    let mut signature: Vec<u32> = windows.iter().map(|(wid, _)| *wid).collect();
    signature.sort_unstable();
    let Some(connection) = skylight::cgs_main_connection() else {
        return GeometryProbeSnapshot::default();
    };

    let mut abnormal_windows = HashSet::new();
    let mut abnormal_details = HashMap::new();
    for (window_id, bounds) in &windows {
        let Some((transform, onscreen_bounds)) =
            skylight::cgs_window_presentation_geometry(connection, *window_id)
        else {
            return GeometryProbeSnapshot::default();
        };
        if let Some(anomaly) = geometry_anomaly(*bounds, transform, onscreen_bounds) {
            abnormal_windows.insert(*window_id);
            abnormal_details.insert(*window_id, anomaly);
        }
    }

    let abnormal_count = abnormal_windows.len();
    let mut state = GEOMETRY_TRANSITION_PROBE.lock().unwrap();
    let transition = update_geometry_probe_state(&mut state, &signature, abnormal_count);
    match transition {
        GeometryProbeTransition::Activated => {
            let center_count = abnormal_details
                .values()
                .filter(|detail| detail.center_shift)
                .count();
            let transform_count = abnormal_details
                .values()
                .filter(|detail| detail.transform_changed)
                .count();
            let clipped_count = abnormal_details
                .values()
                .filter(|detail| detail.heavily_clipped)
                .count();
            log_debug!(
                "[geometry-transition] WindowServer geometry transition active abnormal_windows={} center={} transform={} clipped={} sample_streak={}",
                abnormal_count,
                center_count,
                transform_count,
                clipped_count,
                state.unstable_streak
            )
        }
        GeometryProbeTransition::Deactivated => {
            log_debug!(
                "[geometry-transition] WindowServer geometry transition inactive after below-threshold samples"
            )
        }
        GeometryProbeTransition::None => {}
    }
    GeometryProbeSnapshot {
        active: state.active,
        abnormal_windows,
        abnormal_details,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GeometryRejectReason {
    SourceTooSmall,
    SourceAspect,
    ExpectedAspect,
}

impl GeometryRejectReason {
    fn label(self) -> &'static str {
        match self {
            Self::SourceTooSmall => "source-too-small",
            Self::SourceAspect => "source-aspect",
            Self::ExpectedAspect => "expected-aspect",
        }
    }
}

pub(super) fn geometry_reject_reason(
    source_w_px: u32,
    source_h_px: u32,
    expected_bounds: Option<(f64, f64, f64, f64)>,
) -> Option<GeometryRejectReason> {
    if source_w_px < 64 || source_h_px < 64 {
        return Some(GeometryRejectReason::SourceTooSmall);
    }
    let source_aspect = source_w_px as f64 / source_h_px as f64;
    if !(0.08..=12.0).contains(&source_aspect) {
        return Some(GeometryRejectReason::SourceAspect);
    }
    let (_, _, expected_w, expected_h) = expected_bounds?;
    if expected_w <= 0.0 || expected_h <= 0.0 {
        return None;
    }
    let expected_aspect = expected_w / expected_h;
    let aspect_ratio = source_aspect / expected_aspect;
    if (0.25..=4.0).contains(&aspect_ratio) {
        None
    } else {
        Some(GeometryRejectReason::ExpectedAspect)
    }
}

/// How much of a window lies outside the display set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WindowExtent {
    /// Every point of the window is inside the union of the display rectangles.
    FullyOnScreen,
    /// Part of the window lies outside every display: only a full-window capture can show it.
    PartlyOffScreen,
    /// The display set or the window's bounds could not be read. The incumbent capture path is
    /// kept, because "could not tell" must never be read as "partly off screen".
    Unknown,
}

/// The displays' bounds in CG global coordinates, or None when the set could not be read.
///
/// A failed enumeration, an empty list or a list that filled the buffer (so there may be more
/// displays) is None, never an empty set: the caller must keep its incumbent path rather than
/// conclude anything about the window.
fn display_bounds() -> Option<Vec<(f64, f64, f64, f64)>> {
    const MAX_DISPLAYS: u32 = 16;
    let mut ids = [0u32; MAX_DISPLAYS as usize];
    let mut count: u32 = 0;
    let error = unsafe { CGGetActiveDisplayList(MAX_DISPLAYS, ids.as_mut_ptr(), &mut count) };
    if error != 0 || count == 0 || count >= MAX_DISPLAYS {
        return None;
    }
    let mut bounds = Vec::with_capacity(count as usize);
    for id in &ids[..count as usize] {
        let rect = unsafe { CGDisplayBounds(*id) };
        if rect.w > 0.0 && rect.h > 0.0 {
            bounds.push((rect.x, rect.y, rect.w, rect.h));
        }
    }
    (!bounds.is_empty()).then_some(bounds)
}

/// The window's extent against the display set as it is now (reads the displays itself).
pub(super) fn current_window_extent(window: Option<(f64, f64, f64, f64)>) -> WindowExtent {
    window_extent(window, display_bounds().as_deref())
}

/// The window's extent against the display set.
pub(super) fn window_extent(
    window: Option<(f64, f64, f64, f64)>,
    displays: Option<&[(f64, f64, f64, f64)]>,
) -> WindowExtent {
    let Some(window) = window else {
        return WindowExtent::Unknown;
    };
    let Some(displays) = displays else {
        return WindowExtent::Unknown;
    };
    match rect_covered_by_rects(window, displays) {
        Some(true) => WindowExtent::FullyOnScreen,
        Some(false) => WindowExtent::PartlyOffScreen,
        None => WindowExtent::Unknown,
    }
}

/// Whether `rect` is fully covered by the union of `covers`, measured by area.
///
/// The union is measured rather than approximated: a bounding box would call a window that straddles
/// two displays' gap "covered", and "one display contains it" would call a window that straddles two
/// adjacent displays "off screen". Both answers would pick the wrong capture path. None means the
/// question cannot be answered (degenerate inputs, no covers).
pub(super) fn rect_covered_by_rects(
    rect: (f64, f64, f64, f64),
    covers: &[(f64, f64, f64, f64)],
) -> Option<bool> {
    let (x, y, w, h) = rect;
    if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) || w <= 0.0 || h <= 0.0 {
        return None;
    }
    if covers.is_empty() {
        return None;
    }
    // Sweep the distinct x edges of the rect and of the covers clipped to it, and for each slab add
    // the length of the merged y intervals of the covers that span it. A handful of displays keeps
    // this trivial, and it is exact for axis-aligned rectangles.
    let mut xs: Vec<f64> = vec![x, x + w];
    for (cx, _, cw, _) in covers {
        if cx.is_finite() && cw.is_finite() && *cw > 0.0 {
            let left = cx.max(x);
            let right = (cx + cw).min(x + w);
            if right > left {
                xs.push(left);
                xs.push(right);
            }
        }
    }
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    xs.dedup();
    let mut covered = 0.0;
    for pair in xs.windows(2) {
        let (left, right) = (pair[0], pair[1]);
        let width = right - left;
        if !width.is_finite() || width <= 0.0 {
            continue;
        }
        let mid = (left + right) / 2.0;
        let mut intervals: Vec<(f64, f64)> = covers
            .iter()
            .filter_map(|(cx, cy, cw, ch)| {
                let inside_x = mid >= *cx && mid <= cx + cw && *cw > 0.0;
                let inside_y = *ch > 0.0;
                (inside_x && inside_y)
                    .then(|| (cy.max(y), (cy + ch).min(y + h)))
                    .filter(|(bottom, top)| top > bottom)
            })
            .collect();
        intervals.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut union_len = 0.0;
        let mut current: Option<(f64, f64)> = None;
        for (bottom, top) in intervals {
            match current {
                Some((start, end)) if bottom <= end => current = Some((start, end.max(top))),
                Some((start, end)) => {
                    union_len += end - start;
                    current = Some((bottom, top));
                }
                None => current = Some((bottom, top)),
            }
        }
        if let Some((start, end)) = current {
            union_len += end - start;
        }
        covered += width * union_len;
    }
    let area = w * h;
    Some(covered >= area - area.max(1.0) * 1e-6)
}

/// How far a full-window frame's aspect may drift from the window's own before it is recorded as
/// anomalous. The full-window call reproduces the window's bounds, so the only legitimate drift is a
/// resize during the capture; a frame clipped to the visible part is off by roughly the visible
/// fraction and lands far outside this band.
pub(super) const FULL_WINDOW_ASPECT_TOLERANCE: f64 = 0.25;

/// Whether a captured frame has the window's own aspect ratio.
///
/// An anomaly is evidence that the frame was clipped to the visible part, but a match is not proof
/// of completeness: a proportional clip keeps the aspect, and a resize during the capture can make a
/// complete frame look anomalous. It is a diagnostic, never a gate on whether a frame is stored.
/// None when either side is unusable.
pub(super) fn capture_matches_window_aspect(
    source_w_px: u32,
    source_h_px: u32,
    window: (f64, f64, f64, f64),
) -> Option<bool> {
    let (_, _, window_w, window_h) = window;
    if source_w_px == 0
        || source_h_px == 0
        || !(window_w.is_finite() && window_h.is_finite())
        || window_w <= 0.0
        || window_h <= 0.0
    {
        return None;
    }
    let ratio = (source_w_px as f64 / source_h_px as f64) / (window_w / window_h);
    Some((1.0 - FULL_WINDOW_ASPECT_TOLERANCE..=1.0 + FULL_WINDOW_ASPECT_TOLERANCE).contains(&ratio))
}

/// Which entry point produced a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptureBackend {
    /// The private SkyLight list call: it clips a window to the display it is visible on.
    PrivateWindowList,
    /// The full-window call, for a window that lies partly outside every display.
    FullWindow,
    /// The full-window call could not produce a usable frame, so the private call ran instead and
    /// the result may be clipped.
    FullWindowFallback,
}

impl CaptureBackend {
    fn label(self) -> &'static str {
        match self {
            Self::PrivateWindowList => "private",
            Self::FullWindow => "full-window",
            Self::FullWindowFallback => "full-window-fallback",
        }
    }
}

/// Reject thin or clipped source frames and keep independent counters per reason.
fn capture_geometry_reject_reason(
    key: ThumbKey,
    captured: &CapturedWindow,
) -> Option<GeometryRejectReason> {
    let expected_bounds = crate::window_collector::ordinary_onscreen_window_bounds()
        .into_iter()
        .find_map(|(wid, bounds)| (wid == key.wid).then_some(bounds));
    geometry_reject_reason(captured.source_w_px, captured.source_h_px, expected_bounds)
}

/// Record how the off-screen capture path ended, for the metrics line and the logs.
fn record_offscreen_capture(outcome: CaptureBackend, matched_aspect: Option<bool>) {
    match outcome {
        CaptureBackend::FullWindow => {
            THUMB_OFFSCREEN_FULL.fetch_add(1, Ordering::Relaxed);
            if matched_aspect == Some(false) {
                THUMB_OFFSCREEN_ASPECT_ANOMALY.fetch_add(1, Ordering::Relaxed);
            }
        }
        CaptureBackend::FullWindowFallback => {
            THUMB_OFFSCREEN_FALLBACK.fetch_add(1, Ordering::Relaxed);
        }
        CaptureBackend::PrivateWindowList => {}
    }
}

fn record_geometry_rejection(reason: GeometryRejectReason) {
    THUMB_GEOMETRY_REJECTED.fetch_add(1, Ordering::Relaxed);
    match reason {
        GeometryRejectReason::SourceTooSmall => {
            THUMB_GEOMETRY_TOO_SMALL.fetch_add(1, Ordering::Relaxed);
        }
        GeometryRejectReason::SourceAspect => {
            THUMB_GEOMETRY_SOURCE_ASPECT.fetch_add(1, Ordering::Relaxed);
        }
        GeometryRejectReason::ExpectedAspect => {
            THUMB_GEOMETRY_EXPECTED_ASPECT.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn update_max(metric: &AtomicU64, value: u64) {
    let mut current = metric.load(Ordering::Relaxed);
    while value > current {
        match metric.compare_exchange_weak(current, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(next) => current = next,
        }
    }
}

fn record_thumb_queue_wait(queue_ms: u64) {
    THUMB_QUEUE_SAMPLES.fetch_add(1, Ordering::Relaxed);
    THUMB_QUEUE_TOTAL_MS.fetch_add(queue_ms, Ordering::Relaxed);
    update_max(&THUMB_QUEUE_MAX_MS, queue_ms);
}

fn record_thumb_capture(capture_ms: u64) {
    THUMB_COMPLETED.fetch_add(1, Ordering::Relaxed);
    THUMB_CAPTURE_TOTAL_MS.fetch_add(capture_ms, Ordering::Relaxed);
    update_max(&THUMB_CAPTURE_MAX_MS, capture_ms);
}

fn record_thumb_capture_failed() {
    THUMB_CAPTURE_FAILED.fetch_add(1, Ordering::Relaxed);
}

pub(super) fn geometry_retry_delay(attempt: u8) -> Duration {
    match attempt {
        0 => GEOMETRY_RETRY_INITIAL_DELAY,
        1 => Duration::from_millis(600),
        2 => Duration::from_millis(1_200),
        _ => GEOMETRY_RETRY_MAX_DELAY,
    }
}

fn next_geometry_retry_sequence() -> u64 {
    let mut current = GEOMETRY_RETRY_SEQUENCE.load(Ordering::Relaxed);
    loop {
        let next = current.wrapping_add(1).max(1);
        match GEOMETRY_RETRY_SEQUENCE.compare_exchange_weak(
            current,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(observed) => current = observed,
        }
    }
}

pub(super) fn run_geometry_retry_scheduler(
    rx: flume::Receiver<GeometryRetryDeadline>,
    job_tx: flume::Sender<()>,
) {
    let mut deadlines = std::collections::BinaryHeap::new();
    loop {
        let Some(next) = deadlines.peek().copied() else {
            match rx.recv() {
                Ok(deadline) => deadlines.push(deadline),
                Err(_) => return,
            }
            continue;
        };

        let wait = next.deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(deadline) => deadlines.push(deadline),
            Err(flume::RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                let mut due = false;
                while deadlines
                    .peek()
                    .is_some_and(|deadline| deadline.deadline <= now)
                {
                    deadlines.pop();
                    due = true;
                }
                if due {
                    // The scheduler only wakes the worker; CaptureState remains authoritative
                    // for token, generation, and retry_not_before, so stale deadlines are safe.
                    // `Full` means a wake is already queued. The worker drains CaptureState
                    // and rereads Instant::now() every round, so coalescing this wake is safe.
                    match job_tx.try_send(()) {
                        Ok(()) | Err(flume::TrySendError::Full(_)) => {}
                        Err(flume::TrySendError::Disconnected(_)) => return,
                    }
                }
            }
            Err(flume::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn schedule_geometry_retry(deadline: GeometryRetryDeadline, job_tx: flume::Sender<()>) -> bool {
    if let Some(scheduler) = GEOMETRY_RETRY_SCHEDULER.get() {
        return scheduler.send(deadline).is_ok();
    }
    let (scheduler_tx, rx) = flume::unbounded();
    if std::thread::Builder::new()
        .name("thumb-geometry-scheduler".into())
        .spawn(move || run_geometry_retry_scheduler(rx, job_tx))
        .is_err()
    {
        log_debug!(
            "[geometry-transition] failed to start retry scheduler; deferred job will be dropped"
        );
        return false;
    }
    let _ = GEOMETRY_RETRY_SCHEDULER.set(scheduler_tx);
    let Some(scheduler) = GEOMETRY_RETRY_SCHEDULER.get() else {
        log_debug!(
            "[geometry-transition] retry scheduler became unavailable; deferred job will be dropped"
        );
        return false;
    };
    if scheduler.send(deadline).is_err() {
        log_debug!(
            "[geometry-transition] retry scheduler rejected deadline; deferred job will be dropped"
        );
        false
    } else {
        true
    }
}

pub(crate) fn log_capture_metrics(context: &str) {
    let enqueued = THUMB_ENQUEUED.load(Ordering::Relaxed);
    let completed = THUMB_COMPLETED.load(Ordering::Relaxed);
    let queue_total = THUMB_QUEUE_TOTAL_MS.load(Ordering::Relaxed);
    let capture_total = THUMB_CAPTURE_TOTAL_MS.load(Ordering::Relaxed);
    let queue_samples = THUMB_QUEUE_SAMPLES.load(Ordering::Relaxed);
    let avg_queue_ms = queue_total.checked_div(queue_samples.max(1)).unwrap_or(0);
    let avg_capture_ms = capture_total.checked_div(completed.max(1)).unwrap_or(0);
    log_debug!(
        "[perf] thumbnail metrics context={} enqueued={} completed={} failed={} geometry_rejected={} geometry_too_small={} geometry_source_aspect={} geometry_expected_aspect={} offscreen_full={} offscreen_fallback={} offscreen_aspect_anomaly={} queue_samples={} interaction_deferred={} transition_deferred={} transition_retry_exhausted={} avg_queue_ms={} max_queue_ms={} avg_capture_ms={} max_capture_ms={}",
        context,
        enqueued,
        completed,
        THUMB_CAPTURE_FAILED.load(Ordering::Relaxed),
        THUMB_GEOMETRY_REJECTED.load(Ordering::Relaxed),
        THUMB_GEOMETRY_TOO_SMALL.load(Ordering::Relaxed),
        THUMB_GEOMETRY_SOURCE_ASPECT.load(Ordering::Relaxed),
        THUMB_GEOMETRY_EXPECTED_ASPECT.load(Ordering::Relaxed),
        THUMB_OFFSCREEN_FULL.load(Ordering::Relaxed),
        THUMB_OFFSCREEN_FALLBACK.load(Ordering::Relaxed),
        THUMB_OFFSCREEN_ASPECT_ANOMALY.load(Ordering::Relaxed),
        queue_samples,
        THUMB_INTERACTION_DEFERRED.load(Ordering::Relaxed),
        THUMB_TRANSITION_DEFERRED.load(Ordering::Relaxed),
        THUMB_GEOMETRY_RETRY_EXHAUSTED.load(Ordering::Relaxed),
        avg_queue_ms,
        THUMB_QUEUE_MAX_MS.load(Ordering::Relaxed),
        avg_capture_ms,
        THUMB_CAPTURE_MAX_MS.load(Ordering::Relaxed)
    );
}

/// Wake the capture worker after the interaction gate is lifted so deferred background jobs can
/// resume without waiting for another thumbnail request.
pub(crate) fn wake_capture_worker() {
    if let Some(tx) = JOB_TX.get() {
        // One wake is enough: the worker drains CaptureState itself. Do not enqueue one token
        // per pending job, which would replay a burst of stale wakes after interaction ends.
        let _ = tx.try_send(());
    }
}

/// Try to schedule one capture; false means the same window is already pending/in-flight,
/// or the worker has exited.
pub(super) fn enqueue_job(pid: i32, wid: u32, target_px_h: u32, priority: CapturePriority) -> bool {
    enqueue_job_inner(pid, wid, target_px_h, priority, None, false, None)
}

/// Appearance (light/dark) transition recapture: blank frames may overwrite the
/// cached frame (stale-appearance pixels clash harder than a temporary blank).
pub(super) fn enqueue_appearance_job(
    pid: i32,
    wid: u32,
    target_px_h: u32,
    priority: CapturePriority,
) -> bool {
    enqueue_job_inner(pid, wid, target_px_h, priority, None, true, None)
}

/// Enqueue only while the PID remains in the generation observed by the producer,
/// preventing delayed work from an old process from contaminating a reused PID.
pub(super) fn enqueue_job_for_generation(
    pid: i32,
    wid: u32,
    target_px_h: u32,
    priority: CapturePriority,
    pid_generation: u64,
) -> bool {
    enqueue_job_inner(
        pid,
        wid,
        target_px_h,
        priority,
        Some(pid_generation),
        false,
        None,
    )
}

fn enqueue_focused_prewarm_job(target: &FocusedPrewarmTarget, target_px_h: u32) -> bool {
    if !focused_prewarm_revision_is_current(Some(target.target_revision)) {
        return false;
    }
    enqueue_job_inner(
        target.pid,
        target.wid,
        target_px_h,
        CapturePriority::FocusedPrewarm,
        Some(target.pid_generation),
        false,
        Some(target.target_revision),
    )
}

fn current_frontmost_pid() -> Option<i32> {
    let pid = crate::ffi::frontmost_app_info().1;
    (pid > 0).then_some(pid)
}

/// Record the frontmost PID/focused-window hint and start the single prewarm worker.
pub(crate) fn schedule_focused_prewarm(pid: i32, wid: u32) {
    if !focused_prewarm_enabled() {
        return;
    }

    // Activation callbacks may run on the main thread; record only a cheap hint here and let
    // the worker resolve switchability and captureability off the main thread.
    let frontmost_pid = current_frontmost_pid().unwrap_or(pid);
    let target_pid_generation = CAPTURE_STATE.lock().unwrap().pid_generation(frontmost_pid);
    // Publish the reclaim notice here: this path may return without enqueueing.
    crate::thumbnail::pregen::reclaim_if_growth_pending();
    let mut target_guard = FOCUSED_PREWARM_TARGET.lock().unwrap();
    let same_target = target_guard.as_ref().filter(|target| {
        target.pid == frontmost_pid
            && target.wid == wid
            && target.pid_generation == target_pid_generation
    });
    let target_revision = same_target
        .map(|target| target.target_revision)
        .unwrap_or_else(next_focused_prewarm_target_revision);
    let needs_resolution = same_target.is_none_or(|target| target.needs_resolution);
    *target_guard = Some(FocusedPrewarmTarget {
        pid: frontmost_pid,
        wid,
        pid_generation: target_pid_generation,
        target_revision,
        needs_resolution,
        consecutive_failures: 0,
        next_attempt: Instant::now(),
    });
    drop(target_guard);
    start_focused_prewarm_worker();
}

/// Start the prewarm worker for the most recently recorded target; this is also used when the
/// setting is enabled at runtime.
pub(crate) fn start_focused_prewarm_worker() {
    if !focused_prewarm_enabled() || FOCUSED_PREWARM_TARGET.lock().unwrap().is_none() {
        return;
    }
    let epoch = FOCUSED_PREWARM_EPOCH.load(Ordering::Acquire);
    if !claim_focused_prewarm_worker(epoch) {
        return;
    }
    if std::thread::Builder::new()
        .name("oh-my-tab-thumb-prewarm".into())
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| run_focused_prewarm(epoch)));
            let panicked = result.is_err();
            finish_focused_prewarm_worker(epoch, panicked);
        })
        .is_err()
    {
        let _ = release_focused_prewarm_worker(epoch);
        FOCUSED_PREWARM_EPOCH.fetch_add(1, Ordering::AcqRel);
        log_debug!("[thumb] failed to start focused prewarm worker");
    }
}

/// Stop promptly and leave the target intact so enabling the setting can restart the worker.
pub(crate) fn stop_focused_prewarm_worker() {
    FOCUSED_PREWARM_EPOCH.fetch_add(1, Ordering::AcqRel);
    // Keep the started bit reserved until the worker observes the epoch. If the setting is
    // re-enabled immediately, that same worker adopts the new epoch; two workers cannot overlap.
    FOCUSED_PREWARM_WAKE.1.notify_all();
}

pub(super) fn focused_prewarm_failure_backoff(consecutive_failures: u8) -> Option<Duration> {
    if consecutive_failures == 0 || consecutive_failures >= FOCUSED_PREWARM_MAX_FAILURES {
        None
    } else {
        Some(Duration::from_millis(
            FOCUSED_PREWARM_INTERVAL_MS
                .saturating_mul(1u64 << consecutive_failures.saturating_sub(1).min(5)),
        ))
    }
}

fn note_focused_prewarm_failure(key: ThumbKey, reason: &str) {
    let mut target_guard = FOCUSED_PREWARM_TARGET.lock().unwrap();
    let Some(target) = target_guard.as_mut() else {
        return;
    };
    if target.pid != key.pid || target.wid != key.wid {
        return;
    }
    target.consecutive_failures = target.consecutive_failures.saturating_add(1);
    // The failure counter is one-based; the third consecutive failure reaches the convergence
    // limit and clears the target immediately.
    let Some(backoff) = focused_prewarm_failure_backoff(target.consecutive_failures) else {
        let consecutive_failures = target.consecutive_failures;
        drop(target_guard);
        let cleared = invalidate_focused_prewarm_target(
            |target| target.is_some_and(|target| target.pid == key.pid && target.wid == key.wid),
            "failure-limit",
        );
        if cleared {
            log_debug!(
                "[thumb] focused prewarm target cleared after {} consecutive failures pid={} wid={} reason={}",
                consecutive_failures,
                key.pid,
                key.wid,
                reason
            );
        }
        return;
    };
    target.next_attempt = Instant::now() + backoff;
    log_debug!(
        "[thumb] focused prewarm failure pid={} wid={} count={} backoff_ms={} reason={}",
        key.pid,
        key.wid,
        target.consecutive_failures,
        backoff.as_millis(),
        reason
    );
}

fn note_focused_prewarm_success(key: ThumbKey) {
    let mut target_guard = FOCUSED_PREWARM_TARGET.lock().unwrap();
    if let Some(target) = target_guard.as_mut() {
        if target.pid == key.pid && target.wid == key.wid {
            target.consecutive_failures = 0;
            target.next_attempt =
                Instant::now() + Duration::from_millis(FOCUSED_PREWARM_INTERVAL_MS);
        }
    }
}

fn clear_focused_prewarm_if(key: ThumbKey, reason: &str) {
    let _ = invalidate_focused_prewarm_target(
        |target| target.is_some_and(|target| target.pid == key.pid && target.wid == key.wid),
        reason,
    );
}

pub(super) fn update_focused_prewarm_target_if_current(
    expected: &FocusedPrewarmTarget,
    selected_wid: u32,
) -> Option<FocusedPrewarmTarget> {
    let mut target_guard = FOCUSED_PREWARM_TARGET.lock().unwrap();
    let target = target_guard.as_mut()?;
    if target.pid != expected.pid
        || target.wid != expected.wid
        || target.target_revision != expected.target_revision
    {
        return None;
    }
    if selected_wid != target.wid {
        target.wid = selected_wid;
        target.consecutive_failures = 0;
        target.next_attempt = Instant::now();
        target.target_revision = next_focused_prewarm_target_revision();
        log_debug!(
            "[thumb] focused prewarm target switched to live AX window pid={} wid={}",
            target.pid,
            target.wid
        );
    }
    target.needs_resolution = false;
    Some(target.clone())
}

fn run_focused_prewarm(epoch: u64) {
    crate::performance::set_current_thread_qos(crate::performance::ThreadQos::Utility);
    let mut epoch = epoch;
    let mut wait_for = Duration::from_millis(FOCUSED_PREWARM_INTERVAL_MS);
    loop {
        let guard = FOCUSED_PREWARM_WAKE.0.lock().unwrap();
        let _ = FOCUSED_PREWARM_WAKE
            .1
            .wait_timeout(guard, wait_for)
            .unwrap();
        wait_for = Duration::from_millis(FOCUSED_PREWARM_INTERVAL_MS);
        let current_epoch = FOCUSED_PREWARM_EPOCH.load(Ordering::Acquire);
        if current_epoch != epoch {
            if focused_prewarm_enabled() {
                epoch = current_epoch;
            } else {
                return;
            }
        }
        if !focused_prewarm_enabled() {
            // Leave STARTED owned until finish_focused_prewarm_worker performs the generation-checked
            // handoff. Clearing it here would let immediate re-enable race with this exit and
            // strand the enabled target without a worker.
            return;
        }
        if crate::performance::switcher_interaction_active() || !capture_allowed() {
            continue;
        }

        let Some(frontmost_pid) = current_frontmost_pid() else {
            continue;
        };
        let Some(target) = FOCUSED_PREWARM_TARGET.lock().unwrap().clone() else {
            continue;
        };
        if target.pid != frontmost_pid {
            continue;
        }
        let last_capture = CACHE
            .lock()
            .unwrap()
            .peek(&ThumbKey {
                pid: target.pid,
                wid: target.wid,
            })
            .map(|thumb| thumb.captured);
        let now = Instant::now();
        if !target.needs_resolution && !focused_prewarm_due(now, last_capture, target.next_attempt)
        {
            // Capture finishes asynchronously a few milliseconds after this thread enqueues it.
            // Wait only until the exact freshness deadline so a near miss does not turn a
            // five-second interval into ten seconds.
            wait_for = focused_prewarm_ready_at(last_capture, target.next_attempt)
                .saturating_duration_since(now);
            continue;
        }

        // Re-enumerate the switchable AX windows and current CG geometry. This rejects a
        // disappeared/thin helper surface and follows an in-app window change without trusting
        // the stale focus-tracking id alone.
        let Some(window) =
            crate::window_collector::switchable_capture_window_for_pid(frontmost_pid, target.wid)
        else {
            note_focused_prewarm_failure(
                ThumbKey {
                    pid: target.pid,
                    wid: target.wid,
                },
                "no captureable switchable window",
            );
            continue;
        };
        let selected_wid = window.window_id;
        let Some(target) = update_focused_prewarm_target_if_current(&target, selected_wid) else {
            log_debug!(
                "[thumb] focused prewarm target changed during window enumeration; capture skipped"
            );
            continue;
        };
        // Recheck the revision immediately before enqueueing. The target mutex is released
        // before entering CAPTURE_STATE to preserve the existing lock order.
        if !focused_prewarm_revision_is_current(Some(target.target_revision)) {
            continue;
        }
        // Hidden prewarm deliberately stays at the baseline thumbnail height; summon/activation
        // paths separately request the larger display-specific target when the user needs it.
        let target_px_h = cached_target_px_height(target.pid, target.wid).min(BASE_TARGET_PX_H);
        let _ = enqueue_focused_prewarm_job(&target, target_px_h);
    }
}

pub(super) fn enqueue_activation_job(
    pid: i32,
    wid: u32,
    target_px_h: u32,
    activated_at: Instant,
    pid_generation: u64,
) -> bool {
    let key = ThumbKey { pid, wid };
    let tx = ensure_capture_worker();
    let request = CAPTURE_STATE.lock().unwrap().request_activation(
        key,
        target_px_h,
        activated_at,
        pid_generation,
    );
    if matches!(request, ActivationRequestResult::Rejected) {
        return false;
    }
    THUMB_ENQUEUED.fetch_add(1, Ordering::Relaxed);
    if matches!(tx.try_send(()), Err(flume::TrySendError::Disconnected(_))) {
        if matches!(request, ActivationRequestResult::Enqueued) {
            CAPTURE_STATE.lock().unwrap().desired.remove(&key);
        }
        return false;
    }
    // A first generation query in this path mints a row; reclaim after release.
    crate::thumbnail::pregen::reclaim_if_growth_pending();
    true
}

/// Enqueue a delayed blank-frame retry only while its slot still belongs to this window.
/// The lifecycle lock is acquired before the retry-slot lock so window destruction can race
/// safely with the sleeper: either the retry is queued and then invalidated, or it is skipped.
pub(super) fn enqueue_blank_retry_job(
    key: ThumbKey,
    target_px_h: u32,
    activated_at: Instant,
    pid_generation: u64,
) -> Option<BlankRetryEnqueueResult> {
    // Every exit path (including the early returns below) must publish a pending reclaim: a
    // first generation query can mint a row here, and a dropped request would leave the ledger
    // with no reclaim trigger at all.
    struct ReclaimOnDrop;
    impl Drop for ReclaimOnDrop {
        fn drop(&mut self) {
            crate::thumbnail::pregen::reclaim_if_growth_pending();
        }
    }
    let _reclaim = ReclaimOnDrop;
    let tx = ensure_capture_worker();
    let mut state = CAPTURE_STATE.lock().unwrap();
    if !PENDING_BLANK_RETRIES.lock().unwrap().contains(&key) {
        return None;
    }
    let request = state.request_activation(key, target_px_h, activated_at, pid_generation);
    if matches!(request, ActivationRequestResult::Rejected) {
        PENDING_BLANK_RETRIES.lock().unwrap().remove(&key);
        return Some(BlankRetryEnqueueResult::Dropped);
    }
    let merged_running = matches!(request, ActivationRequestResult::Merged { running: true });
    if merged_running {
        // A running task already owns its copied CaptureJob and cannot take over the
        // blank_retry marker; let it finish, but release this delayed slot now.
        PENDING_BLANK_RETRIES.lock().unwrap().remove(&key);
        return Some(BlankRetryEnqueueResult::Merged);
    }
    let Some(pending) = state.desired.get_mut(&key) else {
        PENDING_BLANK_RETRIES.lock().unwrap().remove(&key);
        return Some(BlankRetryEnqueueResult::Dropped);
    };
    pending.blank_retry = true;
    THUMB_ENQUEUED.fetch_add(1, Ordering::Relaxed);
    if matches!(tx.try_send(()), Err(flume::TrySendError::Disconnected(_))) {
        if matches!(request, ActivationRequestResult::Enqueued) {
            state.desired.remove(&key);
        }
        PENDING_BLANK_RETRIES.lock().unwrap().remove(&key);
        return Some(BlankRetryEnqueueResult::Dropped);
    }
    Some(if matches!(request, ActivationRequestResult::Enqueued) {
        BlankRetryEnqueueResult::Enqueued
    } else {
        BlankRetryEnqueueResult::Merged
    })
}

/// A capture request owned by the Dock preview: it is dropped before the capture call when the
/// panel that asked for it is no longer the current one (`super::current_dock_capture_epoch`).
pub(super) fn request_dock_preview(
    pid: i32,
    wid: u32,
    target_px_h: u32,
    dock_ticket: u64,
    expected_generation: u64,
) -> bool {
    let key = ThumbKey { pid, wid };
    let tx = ensure_capture_worker();
    let accepted = {
        let mut state = CAPTURE_STATE.lock().unwrap();
        // One lock covers the identity check, the budget and the insert: a request from a process
        // instance that has already been replaced, or one that would exceed the preview's share of
        // the worker, is rejected here rather than after it has consumed a slot.
        if state.pid_generation(pid) != expected_generation {
            return false;
        }
        let already_mine = state
            .desired
            .get(&key)
            .is_some_and(|pending| pending.dock_ticket == Some(dock_ticket));
        let dock_jobs = state
            .desired
            .values()
            .filter(|pending| pending.dock_ticket.is_some())
            .count();
        if !already_mine && dock_jobs >= MAX_DOCK_IN_FLIGHT {
            return false;
        }
        state.request_for_generation(
            key,
            target_px_h,
            CapturePriority::Visible,
            expected_generation,
            false,
            Some(dock_ticket),
        )
    };
    if !accepted {
        return false;
    }
    THUMB_ENQUEUED.fetch_add(1, Ordering::Relaxed);
    if matches!(tx.try_send(()), Err(flume::TrySendError::Disconnected(_))) {
        CAPTURE_STATE.lock().unwrap().desired.remove(&key);
        return false;
    }
    crate::thumbnail::pregen::reclaim_if_growth_pending();
    true
}

fn enqueue_job_inner(
    pid: i32,
    wid: u32,
    target_px_h: u32,
    priority: CapturePriority,
    expected_generation: Option<u64>,
    appearance_refresh: bool,
    focused_target_revision: Option<u64>,
) -> bool {
    let key = ThumbKey { pid, wid };
    let tx = ensure_capture_worker();
    let accepted = {
        let mut state = CAPTURE_STATE.lock().unwrap();
        // Without an expected generation, resolve the current one (equivalent to the
        // old request(); the terminated check still applies inside
        // request_for_generation).
        let generation = expected_generation.unwrap_or_else(|| state.pid_generation(key.pid));
        let accepted = state.request_for_generation(
            key,
            target_px_h,
            priority,
            generation,
            appearance_refresh,
            None,
        );
        if let Some(target_revision) = focused_target_revision {
            state.set_focused_target_revision(key, target_revision);
        }
        accepted
    };
    if !accepted {
        return false;
    }
    THUMB_ENQUEUED.fetch_add(1, Ordering::Relaxed);
    if matches!(tx.try_send(()), Err(flume::TrySendError::Disconnected(_))) {
        CAPTURE_STATE.lock().unwrap().desired.remove(&key);
        return false;
    }
    // A first generation query above mints a row; reclaim once the lock is released.
    crate::thumbnail::pregen::reclaim_if_growth_pending();
    true
}

fn ensure_capture_worker() -> &'static flume::Sender<()> {
    JOB_TX.get_or_init(|| {
        let (tx, rx) = flume::bounded::<()>(1);
        let worker_tx = tx.clone();
        std::thread::Builder::new()
            .name("thumb-capture".into())
            .spawn(move || {
                crate::performance::set_current_thread_qos(crate::performance::ThreadQos::Utility);
                log_debug!("[thumb] capture worker online");
                for () in rx.iter() {
                    let interaction_active = crate::performance::switcher_interaction_active();
                    let drain_started = Instant::now();
                    let mut drained_jobs = 0usize;
                    // One wake token starts a drain. Because the bounded channel coalesces
                    // later wakes, keep consuming CaptureState in this round; otherwise
                    // startup prewarm processes only the first couple of jobs while the rest
                    // remain in `desired` with no token left to wake the worker.
                    loop {
                        let now = Instant::now();
                        let Some(job) = CAPTURE_STATE
                            .lock()
                            .unwrap()
                            .take_next_for_at(interaction_active, now)
                        else {
                            if interaction_active {
                                let pending_background = CAPTURE_STATE
                                    .lock()
                                    .unwrap()
                                    .desired
                                    .values()
                                    .any(|pending| {
                                        !pending.running
                                            && pending.priority < CapturePriority::Visible
                                            && CaptureState::geometry_retry_ready(pending, now)
                                    });
                                if pending_background {
                                    let deferred =
                                        THUMB_INTERACTION_DEFERRED.fetch_add(1, Ordering::Relaxed)
                                            + 1;
                                    if deferred == 1 || deferred.is_multiple_of(16) {
                                        log_debug!(
                                            "[perf] thumbnail background work deferred during interaction count={}",
                                            deferred
                                        );
                                    }
                                }
                            }
                            break;
                        };
                        // Measure only the time spent waiting until this attempt became ready;
                        // capture execution time is recorded separately by run_capture_job.
                        record_thumb_queue_wait(
                            Instant::now()
                                .saturating_duration_since(job.ready_since)
                                .as_millis() as u64,
                        );
                        match run_capture_job(job) {
                            CaptureJobResult::Finished => {
                                let mut state = CAPTURE_STATE.lock().unwrap();
                                let _ = state.finish(job);
                                if job.blank_retry {
                                    state.clear_blank_retry_marker(job);
                                }
                                drop(state);
                                if job.blank_retry {
                                    PENDING_BLANK_RETRIES.lock().unwrap().remove(&job.key);
                                }
                            }
                            CaptureJobResult::BlankRetryScheduled => {
                                let mut state = CAPTURE_STATE.lock().unwrap();
                                let _ = state.finish(job);
                                // The delayed retry owns the slot now; clear the marker on the
                                // completed job so a merged follow-up cannot release that slot.
                                state.clear_blank_retry_marker(job);
                            }
                            deferred @ (CaptureJobResult::GeometryDeferred
                            | CaptureJobResult::SpaceTransitionDeferred(_)) => {
                                let space_transition_deferred = matches!(
                                    deferred,
                                    CaptureJobResult::SpaceTransitionDeferred(_)
                                );
                                let now = Instant::now();
                                let result = {
                                    let mut state = CAPTURE_STATE.lock().unwrap();
                                    match deferred {
                                        CaptureJobResult::SpaceTransitionDeferred(deadline) => {
                                            state.defer_space_transition(job, now, deadline)
                                        }
                                        CaptureJobResult::GeometryDeferred => {
                                            state.defer_geometry_transition(job, now)
                                        }
                                        _ => unreachable!(),
                                    }
                                };
                                match result {
                                    GeometryDeferResult::Deferred(deadline) => {
                                        let deferred = THUMB_TRANSITION_DEFERRED
                                            .fetch_add(1, Ordering::Relaxed)
                                            + 1;
                                        if deferred == 1 || deferred.is_multiple_of(16) {
                                            log_debug!(
                                                "[capture-transition] thumbnail capture deferred reason={} count={} retry_attempt={}",
                                                if space_transition_deferred { "space-settle" } else { "window-server-geometry" },
                                                deferred,
                                                deadline.attempt
                                            );
                                        }
                                        if !schedule_geometry_retry(deadline, worker_tx.clone()) {
                                            let mut state = CAPTURE_STATE.lock().unwrap();
                                            let removed = state.discard_deferred(job);
                                            state.clear_blank_retry_marker(job);
                                            drop(state);
                                            if job.blank_retry {
                                                PENDING_BLANK_RETRIES.lock().unwrap().remove(&job.key);
                                            }
                                            log_debug!(
                                                "[capture-transition] retry scheduling failed pid={} wid={} deferred_job_removed={}",
                                                job.key.pid,
                                                job.key.wid,
                                                removed
                                            );
                                        }
                                    }
                                    GeometryDeferResult::Exhausted => {
                                        if job.blank_retry {
                                            let mut state = CAPTURE_STATE.lock().unwrap();
                                            state.clear_blank_retry_marker(job);
                                            drop(state);
                                        }
                                        if job.blank_retry {
                                            PENDING_BLANK_RETRIES.lock().unwrap().remove(&job.key);
                                        }
                                        let exhausted = THUMB_GEOMETRY_RETRY_EXHAUSTED
                                            .fetch_add(1, Ordering::Relaxed)
                                            + 1;
                                        log_debug!(
                                            "[capture-transition] thumbnail capture retry budget exhausted pid={} wid={} elapsed_ms={} count={}",
                                            job.key.pid,
                                            job.key.wid,
                                            job.enqueued_at.elapsed().as_millis(),
                                            exhausted
                                        );
                                    }
                                    GeometryDeferResult::Stale => {
                                        if job.blank_retry {
                                            let mut state = CAPTURE_STATE.lock().unwrap();
                                            state.clear_blank_retry_marker(job);
                                            drop(state);
                                        }
                                        if job.blank_retry {
                                            PENDING_BLANK_RETRIES.lock().unwrap().remove(&job.key);
                                        }
                                        log_debug!(
                                            "[capture-transition] stale deferred thumbnail job dropped pid={} wid={}",
                                            job.key.pid,
                                            job.key.wid
                                        );
                                    }
                                }
                            }
                        }
                        drained_jobs += 1;
                    }
                    if drained_jobs > 0 {
                        let (pending, in_flight, ready) = capture_pipeline_stats();
                        let (cache_items, cache_bytes) = cache_stats();
                        log_debug!(
                            "[perf] thumbnail drain complete jobs={} elapsed_ms={} pending={} in_flight={} ready={} cache_items={} cache_bytes={}",
                            drained_jobs,
                            drain_started.elapsed().as_millis(),
                            pending,
                            in_flight,
                            ready,
                            cache_items,
                            cache_bytes,
                        );
                        log_capture_metrics("drain");
                        crate::mem::log_debug_snapshot("thumb-drain-complete");
                    }
                }
            })
            .expect("spawn thumb-capture worker");
        tx
    })
}

fn run_capture_job(job: CaptureJob) -> CaptureJobResult {
    let key = job.key;
    if !CAPTURE_STATE.lock().unwrap().is_current(job) {
        log_debug!(
            "[thumb] job skipped stale pid={} wid={} priority={}",
            key.pid,
            key.wid,
            job.priority.label()
        );
        return CaptureJobResult::Finished;
    }
    // The Dock preview's request is bound to the panel that asked for it. A request from a panel
    // that has since been replaced, hidden or disabled must not reach the capture call: that call
    // is what raises the system's screen-recording indicator.
    if let Some(ticket) = job.dock_ticket {
        if ticket != super::current_dock_capture_epoch() {
            // The job was taken from the queue with the Dock ticket still on it. A normal request
            // may have merged since (which clears the ledger's ticket): the capture is still owed
            // to that producer, so only a ledger that still carries this exact ticket is dropped.
            let mut state = CAPTURE_STATE.lock().unwrap();
            let ledger_ticket = state
                .desired
                .get(&key)
                .and_then(|pending| pending.dock_ticket);
            if ledger_ticket == Some(ticket) {
                state.desired.remove(&key);
                log_debug!(
                    "[thumb] dock-preview job dropped after panel change pid={} wid={}",
                    key.pid,
                    key.wid
                );
                return CaptureJobResult::Finished;
            }
        }
    }
    if job.priority == CapturePriority::FocusedPrewarm
        && crate::performance::switcher_interaction_active()
    {
        return CaptureJobResult::Finished;
    }
    if job.priority == CapturePriority::FocusedPrewarm {
        if !focused_prewarm_revision_is_current(job.focused_target_revision) {
            log_debug!(
                "[thumb] focused prewarm job skipped after target revision changed pid={} wid={}",
                key.pid,
                key.wid
            );
            return CaptureJobResult::Finished;
        }
        // The live target was selected from the AX switchable set plus current geometry. Do not
        // require AXFocusedWindow to remain equal here: browsers can report a thin helper as
        // focused while their real content window is the capture target.
        if !pid_is_frontmost(key.pid) {
            clear_focused_prewarm_if(key, "app-no-longer-frontmost");
            return CaptureJobResult::Finished;
        }
    }
    let space_transition_at_start = crate::space_transition::snapshot();
    if space_transition_at_start.active {
        return CaptureJobResult::SpaceTransitionDeferred(
            space_transition_at_start
                .deadline
                .unwrap_or_else(|| Instant::now() + Duration::from_millis(20)),
        );
    }
    // Probe again immediately before capture to cover the race between job selection
    // and the WindowServer call when the animation starts.
    let geometry = window_server_geometry_transition_snapshot();
    if geometry_capture_should_defer(&geometry, key.wid) {
        let anomaly = geometry
            .abnormal_details
            .get(&key.wid)
            .copied()
            .unwrap_or_default();
        log_debug!(
            "[geometry-transition] capture deferred during WindowServer geometry transition pid={} wid={} priority={} global_active={} target_abnormal={} center_shift={} center_residual=({:.1},{:.1}) transform_changed={} clipped={}",
            key.pid,
            key.wid,
            job.priority.label(),
            geometry.active,
            geometry.abnormal_windows.contains(&key.wid),
            anomaly.center_shift,
            anomaly.center_residual.0,
            anomaly.center_residual.1,
            anomaly.transform_changed,
            anomaly.heavily_clipped
        );
        return CaptureJobResult::GeometryDeferred;
    }
    // Re-preflight per job: silently skip while unauthorized (auto-resumes once
    // granted mid-run). The overlay's display mode gates only its own jobs: a Dock-preview
    // request (one carrying a dock ticket) is admitted by the preview's own rules, because the
    // preview's cards are its feature's shape and capture whenever the permission allows, even
    // while the overlay presents icons only.
    let allowed = capture_allowed();
    let enabled = crate::theme::thumbnails_enabled_setting() || job.dock_ticket.is_some();
    if !allowed || !enabled {
        log_debug!(
            "[thumb] job skipped (allowed={}, enabled={})",
            allowed,
            enabled
        );
        return CaptureJobResult::Finished;
    }
    // A job can be queued while the window is still on this desktop and run after it moved: the
    // registry is re-checked here, because a capture off the active desktop returns nothing useful
    // and the request would only spend WindowServer work.
    if is_other_desktop_key(&key) {
        log_debug!(
            "[thumb] job skipped: window moved to another desktop pid={} wid={}",
            key.pid,
            key.wid
        );
        return CaptureJobResult::Finished;
    }
    if job
        .activation_at
        .is_some_and(|activated_at| !activation_capture_is_valid_now(key.pid, activated_at))
    {
        log_debug!(
            "[thumb] activation job skipped after losing frontmost pid={} wid={}",
            key.pid,
            key.wid
        );
        return CaptureJobResult::Finished;
    }
    let job_started = Instant::now();
    // The entry point depends on where the window lies, so its public bounds are read at capture
    // time rather than taken from the (possibly stale) collection pass. None keeps the incumbent
    // private path: a window the WindowServer will not describe is not treated as off screen.
    let window_bounds = crate::window_collector::window_public_bounds(key.wid);
    // Last checkpoint: the preview may have been hidden or replaced while the probes above ran,
    // and the capture call is what raises the system's recording indicator.
    if !CAPTURE_STATE
        .lock()
        .unwrap()
        .dock_job_may_capture(key, job.dock_ticket)
    {
        log_debug!(
            "[thumb] dock-preview job dropped at the capture call pid={} wid={}",
            key.pid,
            key.wid
        );
        return CaptureJobResult::Finished;
    }
    let Some(captured) = (unsafe { capture_window(key.wid, job.target_px_h, window_bounds) })
    else {
        record_thumb_capture_failed();
        if job.priority == CapturePriority::FocusedPrewarm {
            note_focused_prewarm_failure(key, "capture-failed");
        }
        log_debug!(
            "[thumb] capture failed pid={} wid={} priority={}",
            key.pid,
            key.wid,
            job.priority.label()
        );
        return CaptureJobResult::Finished;
    };
    let space_transition_after_capture = crate::space_transition::snapshot();
    if space_transition_after_capture.active
        || space_transition_after_capture.generation != space_transition_at_start.generation
    {
        unsafe {
            CFRelease(captured.thumb.img);
        }
        return CaptureJobResult::SpaceTransitionDeferred(
            space_transition_after_capture
                .deadline
                .unwrap_or_else(|| Instant::now() + Duration::from_millis(20)),
        );
    }
    log_debug!(
        "[thumb] capture result pid={} wid={} source={}x{} cached={}x{} target_h={} priority={} backend={}",
        key.pid,
        key.wid,
        captured.source_w_px,
        captured.source_h_px,
        captured.thumb.w_px,
        captured.thumb.h_px,
        job.target_px_h,
        job.priority.label(),
        captured.backend.label()
    );
    if let Some(reason) = capture_geometry_reject_reason(key, &captured) {
        unsafe {
            CFRelease(captured.thumb.img);
        }
        record_geometry_rejection(reason);
        if job.priority == CapturePriority::FocusedPrewarm {
            note_focused_prewarm_failure(key, reason.label());
        }
        log_debug!(
            "[thumb] captured result discarded by geometry guard pid={} wid={} source={}x{} reason={} priority={}",
            key.pid,
            key.wid,
            captured.source_w_px,
            captured.source_h_px,
            reason.label(),
            job.priority.label()
        );
        return CaptureJobResult::Finished;
    }
    // A job can be queued while the window is still on this desktop and run after it moved: the
    // registry is re-checked here, because a capture off the active desktop returns nothing useful
    // and the request would only spend WindowServer work.
    if is_other_desktop_key(&key) {
        // The capture has already happened at this point, so its image is ours and must be released
        // on this exit like every other post-capture discard.
        unsafe {
            CFRelease(captured.thumb.img);
        }
        log_debug!(
            "[thumb] captured result discarded after the window moved to another desktop pid={} wid={}",
            key.pid,
            key.wid
        );
        return CaptureJobResult::Finished;
    }
    if job
        .activation_at
        .is_some_and(|activated_at| !activation_capture_is_valid_now(key.pid, activated_at))
    {
        unsafe {
            CFRelease(captured.thumb.img);
        }
        log_debug!(
            "[thumb] activation result discarded after losing frontmost pid={} wid={}",
            key.pid,
            key.wid
        );
        return CaptureJobResult::Finished;
    }
    record_thumb_capture(job_started.elapsed().as_millis() as u64);
    // Blank-frame gating: a background-suspended WKWebView (Tauri/Electron et al.)
    // captures as title bar + solid content only; such a frame must never clobber
    // the cached last-known-good image. A blank frontmost window is real and is
    // stored as-is.
    if unsafe { frame_blankness(captured.thumb.img, captured.thumb.w_px, captured.thumb.h_px) }
        .unwrap_or(false)
    {
        let frontmost = pid_is_frontmost(key.pid);
        let cache_has_frame = CACHE.lock().unwrap().peek(&key).is_some();
        let retry_slot_acquired = job.activation_at.is_some()
            && frontmost
            && cache_has_frame
            && PENDING_BLANK_RETRIES.lock().unwrap().insert(key);
        match blank_frame_action(
            frontmost,
            job.activation_at.is_some(),
            cache_has_frame,
            retry_slot_acquired,
            job.appearance_refresh,
        ) {
            BlankFrameAction::Store => {}
            BlankFrameAction::StoreSeed => {
                log_debug!(
                    "[thumb] blank first frame stored as placeholder seed pid={} wid={}",
                    key.pid,
                    key.wid
                );
            }
            BlankFrameAction::StoreAppearanceRefresh => {
                log_debug!(
                    "[thumb] blank frame stored for appearance refresh pid={} wid={}",
                    key.pid,
                    key.wid
                );
            }
            BlankFrameAction::DiscardKeepLastGood => {
                unsafe {
                    CFRelease(captured.thumb.img);
                }
                log_debug!(
                    "[thumb] blank frame discarded, keeping last-known-good pid={} wid={} priority={}",
                    key.pid,
                    key.wid,
                    job.priority.label()
                );
                if job.priority == CapturePriority::FocusedPrewarm {
                    note_focused_prewarm_failure(key, "blank-background");
                }
                return CaptureJobResult::Finished;
            }
            BlankFrameAction::DiscardRetryActivation => {
                unsafe {
                    CFRelease(captured.thumb.img);
                }
                schedule_blank_activation_retry(job);
                log_debug!(
                    "[thumb] blank activation frame discarded, retry scheduled pid={} wid={}",
                    key.pid,
                    key.wid
                );
                if job.priority == CapturePriority::FocusedPrewarm {
                    note_focused_prewarm_failure(key, "blank-activation");
                }
                return CaptureJobResult::BlankRetryScheduled;
            }
        }
    }
    // Validate lifecycle and write the cache while holding CAPTURE_STATE. Termination
    // takes the same lock before cancellation/cache eviction, so a result cannot be
    // inserted again after removal.
    let mut thumb_to_store = Some(captured.thumb);
    let stored =
        crate::space_transition::while_stable(space_transition_at_start.generation, || {
            let mut state = CAPTURE_STATE.lock().unwrap();
            if !state.is_current(job) {
                return false;
            }
            // Only a task carrying the explicit blank_retry ownership marker may release the slot;
            // an ordinary activation task must not clear another task's slot.
            if job.blank_retry {
                PENDING_BLANK_RETRIES.lock().unwrap().remove(&key);
                state.clear_blank_retry_marker(job);
            }
            cache_store(
                key.pid,
                key.wid,
                thumb_to_store
                    .take()
                    .expect("captured thumbnail is stored once"),
            );
            if job.priority == CapturePriority::FocusedPrewarm {
                note_focused_prewarm_success(key);
            }
            true
        });
    match stored {
        None => {
            if let Some(thumb) = thumb_to_store.take() {
                unsafe {
                    CFRelease(thumb.img);
                }
            }
            let transition = crate::space_transition::snapshot();
            return CaptureJobResult::SpaceTransitionDeferred(
                transition
                    .deadline
                    .unwrap_or_else(|| Instant::now() + Duration::from_millis(20)),
            );
        }
        Some(false) => {
            if let Some(thumb) = thumb_to_store.take() {
                unsafe {
                    CFRelease(thumb.img);
                }
            }
            log_debug!(
                "[thumb] captured result discarded stale pid={} wid={} priority={}",
                key.pid,
                key.wid,
                job.priority.label()
            );
            return CaptureJobResult::Finished;
        }
        Some(true) => {}
    }
    // Do not decide delivery from the request source: startup pre-generation may
    // also finish after the overlay has opened.
    // Let the main thread validate visibility and card membership. The capture worker no longer
    // reads TAB_STATE, and the main-thread handler quickly drops notifications while hidden.
    enqueue_ready_delivery(key);
    CaptureJobResult::Finished
}

/// Activation refresh validity: the activation token is current AND the app is
/// still the system-frontmost one right now.
pub(super) fn activation_capture_is_valid_now(pid: i32, activated_at: Instant) -> bool {
    crate::window_collector::app_activation_is_current(pid, activated_at) && pid_is_frontmost(pid)
}

/// Whether NSWorkspace currently reports the given PID as the frontmost app.
/// Called from the capture worker and delayed refresh threads; these read-only
/// NSWorkspace messages are thread-safe and do not require the AppKit main thread.
pub(super) fn pid_is_frontmost(pid: i32) -> bool {
    unsafe {
        let pool: *mut AnyObject = msg_send![class!(NSAutoreleasePool), new];
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let app: *mut AnyObject = msg_send![workspace, frontmostApplication];
        let frontmost = if app.is_null() {
            false
        } else {
            let frontmost_pid: i32 = msg_send![app, processIdentifier];
            frontmost_pid == pid
        };
        let _: () = msg_send![pool, drain];
        frontmost
    }
}

/// Main-thread callback entry (the controller's thumbnailReady:): drains the
/// pending queue, re-verifies each key, and rebuilds the affected cards in place.
/// The user may have arrowed away or closed the overlay mid-generation, so every
/// key is re-verified.
pub(crate) fn handle_ready_main() {
    if !crate::theme::thumbnails_enabled_setting() {
        READY_QUEUE.lock().unwrap().clear();
        READY_DELIVERY_SCHEDULED.store(false, Ordering::Release);
        return;
    }
    // Clear scheduled and drain under the same queue lock. Otherwise a worker can
    // observe the old true between those steps, append a key, and leave it without
    // a future callback.
    let keys: Vec<ThumbKey> = {
        let mut ready = READY_QUEUE.lock().unwrap();
        let keys = std::mem::take(&mut *ready);
        READY_DELIVERY_SCHEDULED.store(false, Ordering::Release);
        keys
    };
    if keys.is_empty() {
        return;
    }
    let ready_batch_size = keys.len();
    let visible = crate::overlay::thumbnail_visible_range();
    let keys: HashSet<ThumbKey> = keys.into_iter().collect();
    let Some(ready_keys) = crate::with_tab_state(|state_opt| {
        let state = state_opt.as_ref()?;
        if !state.visible {
            return None;
        }
        Some(
            state
                .windows
                .iter()
                .enumerate()
                .filter(|(index, window)| {
                    keys.contains(&ThumbKey {
                        pid: window.pid,
                        wid: window.window_id,
                    }) && visible.as_ref().is_none_or(|range| range.contains(index))
                })
                .map(|(_, window)| (window.pid, window.window_id))
                .collect::<Vec<_>>(),
        )
    }) else {
        return;
    };
    if !ready_keys.is_empty() {
        log_debug!(
            "[perf] thumbnail ready batch={} matched_visible={}",
            ready_batch_size,
            ready_keys.len()
        );
        crate::overlay::refresh_thumbnail_previews(&ready_keys);
    }
}

pub(super) static READY_QUEUE: Mutex<Vec<ThumbKey>> = Mutex::new(Vec::new());
pub(super) static READY_DELIVERY_SCHEDULED: AtomicBool = AtomicBool::new(false);

/// Multiple worker completions share one outstanding main-thread selector; the
/// handler drains the current key batch in one pass.
fn enqueue_ready_delivery(key: ThumbKey) {
    READY_QUEUE.lock().unwrap().push(key);
    if READY_DELIVERY_SCHEDULED.swap(true, Ordering::AcqRel) {
        return;
    }
    let ctrl = match *crate::CONTROLLER.lock().unwrap() {
        Some(c) => c.0,
        None => {
            READY_DELIVERY_SCHEDULED.store(false, Ordering::Release);
            return;
        }
    };
    unsafe {
        let _: () = msg_send![
            ctrl,
            performSelectorOnMainThread: sel!(thumbnailReady:),
            withObject: std::ptr::null::<AnyObject>(),
            waitUntilDone: false
        ];
    }
}

/// Capture one window -> one CGImage -> proportionally downscale to the target pixel height
/// (native retina frames can reach tens of MB).
pub(super) struct CapturedWindow {
    pub(super) source_w_px: u32,
    pub(super) source_h_px: u32,
    /// Which entry point produced the frame; recorded so a clipped fallback is visible in the log
    /// and never mistaken for a complete window.
    pub(super) backend: CaptureBackend,
    pub(super) thumb: CachedThumb,
}
static CONNECTION_ID: OnceLock<u32> = OnceLock::new();

/// Capture through the private SkyLight list call, which clips a window to the display it is
/// visible on. Returns an owned CGImage.
pub(super) unsafe fn capture_private_window(wid: u32) -> Option<*const c_void> {
    let cap = *CGS_CAPTURE_LIST.as_ref()?;
    // The connection ID is process-wide constant; cache it once (0 = unavailable).
    let cid = *CONNECTION_ID.get_or_init(|| skylight::cgs_main_connection().unwrap_or(0));
    if cid == 0 {
        return None;
    }
    let wids = [wid];
    // Explicitly request native Retina pixels. nominalResolution only returns point-sized
    // content, so small windows stay blurry on 4K/5K displays even with a larger target later.
    let opts = CGS_CAPTURE_BEST_RESOLUTION | CGS_CAPTURE_IGNORE_GLOBAL_CLIP_SHAPE;
    let arr = cap(cid, wids.as_ptr(), 1, opts);
    if arr.is_null() {
        return None;
    }
    let n = CFArrayGetCount(arr);
    let raw = if n > 0 {
        CFArrayGetValueAtIndex(arr, 0)
    } else {
        std::ptr::null()
    };
    if raw.is_null() {
        CFRelease(arr);
        return None;
    }
    CFRetain(raw); // the array goes away; keep our own ref
    CFRelease(arr);
    Some(raw)
}

/// Whether the full-window entry point resolved at all (false = the symbol is gone on this macOS).
pub(super) fn full_window_capture_symbol_available() -> bool {
    CG_WINDOW_LIST_CREATE_IMAGE.is_some()
}

/// Capture the whole window through `CGWindowListCreateImage`, off-screen part included.
///
/// Returns an owned CGImage, or None when the symbol is gone, the call fails, the frame is
/// degenerate, or it is the transparent black image the header documents for a window that could
/// not be read (a window with sharing type `kCGWindowSharingNone`, for instance) -- an invalid
/// result, not a blank window, so the caller must keep its fallback.
unsafe fn capture_full_window(wid: u32) -> Option<*const c_void> {
    let create = *CG_WINDOW_LIST_CREATE_IMAGE.as_ref()?;
    let raw = create(
        CG_RECT_NULL,
        K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW,
        wid,
        K_CG_WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING,
    );
    if raw.is_null() {
        return None;
    }
    let width = CGImageGetWidth(raw) as u32;
    let height = CGImageGetHeight(raw) as u32;
    if width == 0 || height == 0 || frame_is_fully_transparent(raw, width, height).unwrap_or(false)
    {
        CFRelease(raw);
        return None;
    }
    Some(raw)
}

/// Capture one window: choose the entry point from the window's extent against the display set,
/// then downscale. `window_bounds` is the window's public CG bounds read at capture time; None (a
/// window the WindowServer would not describe) keeps the incumbent private path.
pub(super) unsafe fn capture_window(
    wid: u32,
    target_px_h: u32,
    window_bounds: Option<(f64, f64, f64, f64)>,
) -> Option<CapturedWindow> {
    let (raw, backend) = match current_window_extent(window_bounds) {
        // Only a window that really extends past every display takes the full-window call: for an
        // on-screen window the private call is the incumbent, validated path, and for an unknown
        // extent the app must not guess.
        WindowExtent::PartlyOffScreen => match capture_full_window(wid) {
            Some(raw) => {
                let matched = window_bounds.and_then(|window| {
                    capture_matches_window_aspect(
                        CGImageGetWidth(raw) as u32,
                        CGImageGetHeight(raw) as u32,
                        window,
                    )
                });
                if matched == Some(false) {
                    log_debug!(
                        "[thumb] full-window capture aspect anomaly wid={} source={}x{} expected={:?} (suspected clipped frame)",
                        wid,
                        CGImageGetWidth(raw),
                        CGImageGetHeight(raw),
                        window_bounds
                    );
                }
                record_offscreen_capture(CaptureBackend::FullWindow, matched);
                (raw, CaptureBackend::FullWindow)
            }
            None => {
                log_debug!(
                    "[thumb] full-window capture unavailable wid={} extent=partly-offscreen; falling back to the clipped private path",
                    wid
                );
                record_offscreen_capture(CaptureBackend::FullWindowFallback, None);
                (
                    capture_private_window(wid)?,
                    CaptureBackend::FullWindowFallback,
                )
            }
        },
        WindowExtent::FullyOnScreen | WindowExtent::Unknown => (
            capture_private_window(wid)?,
            CaptureBackend::PrivateWindowList,
        ),
    };
    let src_w = CGImageGetWidth(raw) as u32;
    let src_h = CGImageGetHeight(raw) as u32;
    let target_px_h = target_px_h.clamp(BASE_TARGET_PX_H, MAX_TARGET_PX_H);
    let (tw, th) = fit_target(src_w, src_h, target_px_h);
    let img = if tw == src_w && th == src_h {
        raw
    } else {
        let scaled = downscale_cgimage(raw, tw, th);
        CFRelease(raw);
        if scaled.is_null() {
            return None;
        }
        scaled
    };
    if img.is_null() {
        return None;
    }
    Some(CapturedWindow {
        source_w_px: src_w,
        source_h_px: src_h,
        backend,
        thumb: CachedThumb {
            img,
            w_px: tw,
            h_px: th,
            captured_for_px_h: target_px_h,
            captured: Instant::now(),
            // Placeholder; the real version is assigned centrally in cache_store.
            epoch: 0,
        },
    })
}

/// Downscale by redrawing through a CGBitmapContext (pure CoreGraphics,
/// thread-safe; orientation matches the source).
unsafe fn downscale_cgimage(src: *const c_void, tw: u32, th: u32) -> *const c_void {
    if tw == 0 || th == 0 {
        return std::ptr::null();
    }
    let cs = DEVICE_RGB_COLOR_SPACE.ptr;
    let ctx = CGBitmapContextCreate(
        std::ptr::null_mut(),
        tw as usize,
        th as usize,
        8,
        (tw as usize) * 4,
        cs,
        BITMAP_PREMULTIPLIED_LAST,
    );
    if ctx.is_null() {
        return std::ptr::null();
    }
    CGContextDrawImage(
        ctx,
        CGRect {
            x: 0.0,
            y: 0.0,
            w: tw as f64,
            h: th as f64,
        },
        src,
    );
    let out = CGBitmapContextCreateImage(ctx);
    CFRelease(ctx);
    out
}

#[cfg(test)]
mod dock_ticket_tests {
    use super::*;

    /// A shared capture job must not inherit a Dock-preview lifetime from a producer that is no
    /// longer the one asking: the worker drops jobs whose Dock epoch is stale, which would take an
    /// unrelated producer's frame with it.
    #[test]
    fn a_normal_request_that_merges_into_a_dock_job_clears_the_dock_ticket() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 4242, wid: 7 };
        let generation = state.pid_generation(key.pid);
        assert!(state.request_for_generation(
            key,
            120,
            CapturePriority::Visible,
            generation,
            false,
            Some(11),
        ));
        let _merged = state.request_for_generation(
            key,
            120,
            CapturePriority::Visible,
            generation,
            false,
            None,
        );
        let pending = state.desired.get(&key).expect("one pending job");
        assert_eq!(
            pending.dock_ticket, None,
            "a normal requester must not inherit the Dock preview's epoch"
        );
    }

    #[test]
    fn a_job_taken_before_a_normal_request_merged_still_runs_for_it() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 4245, wid: 10 };
        let generation = state.pid_generation(key.pid);
        let ticket = crate::thumbnail::begin_dock_capture_epoch();
        let _ = state.request_for_generation(
            key,
            120,
            CapturePriority::Visible,
            generation,
            false,
            Some(ticket),
        );
        // The normal producer merges after the worker took the job: the ledger's ticket is gone.
        let _ = state.request_for_generation(
            key,
            120,
            CapturePriority::Visible,
            generation,
            false,
            None,
        );
        assert!(state.dock_job_may_capture(key, Some(ticket)));
    }

    #[test]
    fn a_job_whose_epoch_was_replaced_twice_is_dropped() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 4246, wid: 11 };
        let generation = state.pid_generation(key.pid);
        let first = crate::thumbnail::begin_dock_capture_epoch();
        let _ = state.request_for_generation(
            key,
            120,
            CapturePriority::Visible,
            generation,
            false,
            Some(first),
        );
        let second = crate::thumbnail::begin_dock_capture_epoch();
        let _ = state.request_for_generation(
            key,
            120,
            CapturePriority::Visible,
            generation,
            false,
            Some(second),
        );
        // A newer preview replaced the ticket and that newer preview was then replaced as well.
        let _ = crate::thumbnail::begin_dock_capture_epoch();
        assert!(!state.dock_job_may_capture(key, Some(first)));
    }

    #[test]
    fn a_second_dock_request_moves_the_job_to_the_newer_epoch() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 4243, wid: 8 };
        let generation = state.pid_generation(key.pid);
        assert!(state.request_for_generation(
            key,
            120,
            CapturePriority::Visible,
            generation,
            false,
            Some(11),
        ));
        let _merged = state.request_for_generation(
            key,
            120,
            CapturePriority::Visible,
            generation,
            false,
            Some(12),
        );
        let pending = state.desired.get(&key).expect("one pending job");
        assert_eq!(pending.dock_ticket, Some(12));
    }

    #[test]
    fn a_dock_request_never_takes_over_a_normal_job() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 4244, wid: 9 };
        let generation = state.pid_generation(key.pid);
        assert!(state.request_for_generation(
            key,
            120,
            CapturePriority::Visible,
            generation,
            false,
            None,
        ));
        let _merged = state.request_for_generation(
            key,
            120,
            CapturePriority::Visible,
            generation,
            false,
            Some(11),
        );
        let pending = state.desired.get(&key).expect("one pending job");
        assert_eq!(pending.dock_ticket, None);
    }
}
