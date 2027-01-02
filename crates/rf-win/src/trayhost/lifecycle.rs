//! The life of the tray window, in an order that cannot be got wrong: start makes the window and THEN asks programs to add their
//! icons; stop destroys the window FIRST and THEN broadcasts, so that the programs that answer the broadcast find Explorer's window
//! first and every one of them is back with Explorer. `Drop` is a stop. A stop that finds nothing to stop does nothing, not even the
//! broadcast.
//!
//! It also decides what the periodic tick (250 ms, on the host's own thread) does: keep ours the first `Shell_TrayWnd` a program
//! finds, copy Explorer's rectangles onto ours now and then, and say when it is time for the sweep of dead owners. The tick takes no
//! clock: the counts are the schedule.

use super::traits::{Broadcast, TrayWindow};

/// The tick period.
pub const TICK_MS: u32 = 250;
/// Mirror Explorer's rectangles every this many ticks (4 s).
pub const MIRROR_EVERY: u32 = 16;
/// Sweep for dead owners every this many ticks (5 s).
pub const SWEEP_EVERY: u32 = 20;
/// Maximum `TICK_MS` polls to wait for Explorer's taskbar at sign-in in beside-Explorer mode (30 s, issue 4145).
pub const EXPLORER_WAIT_MAX_POLLS: u32 = 120;
/// Ticks (`TICK_MS` each) to let running programs finish answering a wave before collecting or verifying catch-up (1.0 s).
pub const CATCHUP_SETTLE_TICKS: u32 = 4;
/// How many ticks (`TICK_MS` each) one catch-up pass spreads its uncaptured candidate notifications across (8 * 250 ms = 2.0 s).
pub const CATCHUP_BATCHES: usize = 8;
/// Maximum number of startup catch-up passes after the initial broadcast. Pass 2 runs only when pass 1 gained at least one new icon.
pub const MAX_CATCHUP_PASSES: u8 = 2;

/// Result of waiting for Explorer's tray window before creating ours in beside-Explorer mode (issue 4145).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplorerWait {
    /// Explorer's `Shell_TrayWnd` is present and ready.
    Found(isize),
    /// The host was stopped (or gave up) before Explorer's taskbar appeared; no window should be created.
    Cancelled,
    /// Explorer's taskbar did not appear within the wait limit; proceed without it (e.g. Explorer closed manually).
    TimedOut,
}

/// Whether the host should wait for Explorer's `Shell_TrayWnd` before creating its own window (issue 4145).
/// In full shell mode Explorer is not expected to start; beside Explorer we avoid creating a competing `Shell_TrayWnd` before
/// Explorer has finished initializing its own taskbar at sign-in.
pub fn should_wait_for_explorer(shell_mode: bool, explorer_tray: Option<isize>) -> bool {
    !shell_mode && explorer_tray.is_none()
}

/// Polls up to `max_polls` times for Explorer's ready tray window, calling `on_poll` before each check (so the host heartbeat
/// keeps moving) and `wait_cancel` between polls (returning `true` when stopped). Pure over closures so every outcome is tested.
pub fn wait_for_explorer(
    max_polls: u32,
    mut probe: impl FnMut() -> Option<isize>,
    mut on_poll: impl FnMut(),
    mut wait_cancel: impl FnMut() -> bool,
) -> ExplorerWait {
    for _ in 0..max_polls {
        on_poll();
        if let Some(hwnd) = probe() {
            return ExplorerWait::Found(hwnd);
        }
        if wait_cancel() {
            return ExplorerWait::Cancelled;
        }
    }
    on_poll();
    match probe() {
        Some(hwnd) => ExplorerWait::Found(hwnd),
        None => ExplorerWait::TimedOut,
    }
}

/// Whether a window property of Explorer's `Shell_TrayWnd` is copied onto ours. Programs (and Windows' own parts) that find the
/// taskbar through the first `Shell_TrayWnd` read FACTS about it from these: the window of the taskbar buttons (`TaskbandHWND`, which
/// ITaskbarList progress and overlay messages are sent to), its monitor, whether it is shown or auto-hidden, its DPI. Everything else
/// on Explorer's window is its own state and means nothing, or something wrong, on ours: the OLE drop-target interface pointer and
/// end-point id, the accessibility (`MSAA_*`) marker, `SysSetRedraw`, the `WindowOnEdge:*` docking state, the focus-consent flag.
///
/// The names are the 21 that Explorer's window has on this machine (read-only probe, build 26300). A name this does not know is not
/// copied: a missing fact is better than a wrong one.
pub fn should_mirror_prop(name: &str) -> bool {
    matches!(name, "TaskbandHWND" | "TaskbarMonitor" | "TaskbarVisible" | "IsAutoHideEnabled" | "LastAutoHideBarStuckMonitor") || name.starts_with("TaskbarDPI_")
}

/// Whether a window of this class crashes its program when `TaskbarCreated` is sent to it directly (issue 8034).
pub fn announcement_crashes(class: &str) -> bool {
    class.starts_with("Loupedeck") && class.contains("MessageOnlyWindow")
}

/// Of the properties we copied onto our window (`ours`, names with their NUL), those Explorer's window no longer has: they are removed
/// from ours, or a fact Explorer withdrew (`TaskbarVisible`) would stay on ours for good. When Explorer's list is EMPTY nothing is
/// removed: no taskbar window has no properties, so an empty list means the enumeration failed, not that every fact went away.
pub fn props_to_remove(ours: &[Vec<u16>], explorer: &[Vec<u16>]) -> Vec<Vec<u16>> {
    if explorer.is_empty() {
        return Vec::new();
    }
    ours.iter().filter(|o| !explorer.contains(o)).cloned().collect()
}

/// A candidate window whose process did not show up in the tray model after the initial broadcast.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatchUpTarget {
    pub hwnd: isize,
    pub pid: u32,
}

/// Result of taking the one-shot initial start broadcast after the lifecycle is installed in thread-local storage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InitialBroadcast {
    /// Whether the caller should run the initial `TaskbarCreated` broadcast now (outside any borrow of `Lifecycle`).
    pub send: bool,
    /// Whether our tray window was not first and had to be raised right before broadcasting.
    pub raised: bool,
}

/// Startup catch-up action for a single tick, executed by the caller outside any borrow of `Lifecycle`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CatchUpWork {
    #[default]
    None,
    /// Snapshot uncaptured candidate windows and hand them back via [`Lifecycle::load_catchup`].
    Collect { pass: u8 },
    /// Send a paced `TaskbarCreated` nudge to this strided slice of candidate windows.
    Notify { pass: u8, batch: Vec<CatchUpTarget> },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TickWork {
    /// The window was not first and was raised.
    pub raised: bool,
    pub mirrored: bool,
    /// The caller should sweep for dead owners now.
    pub sweep: bool,
    /// Startup catch-up action for this tick, if any.
    pub catchup: CatchUpWork,
}

#[derive(Debug, Default)]
enum Discovery {
    #[default]
    Done,
    PendingInitial,
    WaitingCollect {
        pass: u8,
        ticks_left: u32,
    },
    AwaitingCandidates {
        pass: u8,
    },
    Draining {
        pass: u8,
        baseline_adds: u64,
        candidates: Vec<CatchUpTarget>,
        num_batches: usize,
        batch_idx: usize,
    },
    WaitingVerify {
        pass: u8,
        baseline_adds: u64,
        ticks_left: u32,
    },
}

pub struct Lifecycle<W: TrayWindow, B: Broadcast> {
    window: W,
    broadcast: B,
    started: bool,
    ticks: u32,
    broadcast_on_start: bool,
    discovery: Discovery,
}

impl<W: TrayWindow, B: Broadcast> Lifecycle<W, B> {
    pub fn new(window: W, broadcast: B, broadcast_on_start: bool) -> Lifecycle<W, B> {
        Lifecycle { window, broadcast, started: false, ticks: 0, broadcast_on_start, discovery: Discovery::Done }
    }

    /// Creates and mirrors the window and ensures it sits first in Z-order, without broadcasting yet.
    /// The real host calls this before installing `Lifecycle` into thread-local storage and starting the message loop, then
    /// calls [`Self::take_initial_broadcast`] from inside the running loop so re-entrant `WM_COPYDATA` calls can always raise our
    /// window back to #1 immediately.
    pub fn open(&mut self, explorer_tray: Option<isize>) -> Result<(), String> {
        if self.started {
            return Ok(());
        }
        self.window.create()?;
        self.started = true;
        self.window.mirror(explorer_tray);
        let _ = self.keep_first();
        self.discovery = if self.broadcast_on_start { Discovery::PendingInitial } else { Discovery::Done };
        Ok(())
    }

    /// Consumes the one-shot initial start announcement (raising our window first if needed) and arms startup catch-up.
    /// The caller sends the actual `TaskbarCreated` broadcast only after releasing any borrow of `Lifecycle`.
    pub fn take_initial_broadcast(&mut self) -> InitialBroadcast {
        if !self.started || !matches!(self.discovery, Discovery::PendingInitial) {
            return InitialBroadcast::default();
        }
        let raised = self.keep_first();
        self.discovery = Discovery::WaitingCollect { pass: 1, ticks_left: CATCHUP_SETTLE_TICKS };
        InitialBroadcast { send: true, raised }
    }

    /// Makes the window, then (unless configured off) asks every program to add its icons again. If the window cannot be made
    /// nothing is broadcast.
    pub fn start(&mut self, explorer_tray: Option<isize>) -> Result<(), String> {
        self.open(explorer_tray)?;
        if self.take_initial_broadcast().send {
            self.broadcast.taskbar_created();
        }
        Ok(())
    }

    /// Loads the uncaptured candidate windows collected for `pass`, together with the monotonic icon-add counter right after collection.
    pub fn load_catchup(&mut self, pass: u8, candidates: Vec<CatchUpTarget>, baseline_adds: u64) {
        if !self.started || !matches!(self.discovery, Discovery::AwaitingCandidates { pass: p } if p == pass) {
            return;
        }
        if candidates.is_empty() {
            self.discovery = Discovery::Done;
            return;
        }
        let num_batches = candidates.len().min(CATCHUP_BATCHES).max(1);
        self.discovery = Discovery::Draining { pass, baseline_adds, candidates, num_batches, batch_idx: 0 };
    }

    /// Destroys the window first, then broadcasts. Safe to call twice and when `start` failed: then nothing happens at all.
    pub fn stop(&mut self) {
        self.discovery = Discovery::Done;
        if !self.started {
            // (a window could still exist if `start` made it and failed afterwards; destroying it is always right)
            self.window.destroy();
            return;
        }
        self.started = false;
        self.window.destroy();
        self.broadcast.taskbar_created();
    }

    pub fn is_started(&self) -> bool {
        self.started
    }

    pub fn window(&self) -> &W {
        &self.window
    }

    pub fn window_mut(&mut self) -> &mut W {
        &mut self.window
    }

    /// Whether the next [`Self::tick`] will mirror Explorer's tray window. Lets callers skip probing Explorer's handle on the
    /// `MIRROR_EVERY - 1` ticks that discard it.
    pub fn next_tick_mirrors(&self) -> bool {
        self.started && self.ticks.wrapping_add(1).is_multiple_of(MIRROR_EVERY)
    }

    /// One tick. `explorer_tray` is Explorer's tray window as the relay knows it.
    pub fn tick(&mut self, explorer_tray: Option<isize>) -> TickWork {
        self.tick_with_adds(explorer_tray, 0)
    }

    /// One tick, with the host's monotonic count of newly added/adopted icons so startup catch-up can decide whether a second pass
    /// is warranted.
    pub fn tick_with_adds(&mut self, explorer_tray: Option<isize>, adds_now: u64) -> TickWork {
        if !self.started {
            return TickWork::default();
        }
        self.ticks = self.ticks.wrapping_add(1);
        let mut work = TickWork { raised: self.keep_first(), ..TickWork::default() };
        if self.ticks.is_multiple_of(MIRROR_EVERY) {
            self.window.mirror(explorer_tray);
            work.mirrored = true;
        }
        work.sweep = self.ticks.is_multiple_of(SWEEP_EVERY);
        work.catchup = self.advance_discovery(adds_now);
        work
    }

    fn advance_discovery(&mut self, adds_now: u64) -> CatchUpWork {
        match &mut self.discovery {
            Discovery::Done | Discovery::PendingInitial | Discovery::AwaitingCandidates { .. } => CatchUpWork::None,
            Discovery::WaitingCollect { pass, ticks_left } => {
                if *ticks_left > 1 {
                    *ticks_left -= 1;
                    CatchUpWork::None
                } else {
                    let pass = *pass;
                    self.discovery = Discovery::AwaitingCandidates { pass };
                    CatchUpWork::Collect { pass }
                }
            }
            Discovery::Draining { pass, baseline_adds, candidates, num_batches, batch_idx } => {
                let pass = *pass;
                let baseline_adds = *baseline_adds;
                let stride = *num_batches;
                let idx = *batch_idx;
                let batch: Vec<CatchUpTarget> = candidates.iter().skip(idx).step_by(stride).copied().collect();
                let next = idx + 1;
                if next >= stride {
                    if pass >= MAX_CATCHUP_PASSES {
                        self.discovery = Discovery::Done;
                    } else {
                        self.discovery = Discovery::WaitingVerify { pass, baseline_adds, ticks_left: CATCHUP_SETTLE_TICKS };
                    }
                } else {
                    *batch_idx = next;
                }
                CatchUpWork::Notify { pass, batch }
            }
            Discovery::WaitingVerify { pass, baseline_adds, ticks_left } => {
                if *ticks_left > 1 {
                    *ticks_left -= 1;
                    CatchUpWork::None
                } else {
                    let next_pass = *pass + 1;
                    if adds_now > *baseline_adds && next_pass <= MAX_CATCHUP_PASSES {
                        self.discovery = Discovery::AwaitingCandidates { pass: next_pass };
                        CatchUpWork::Collect { pass: next_pass }
                    } else {
                        self.discovery = Discovery::Done;
                        CatchUpWork::None
                    }
                }
            }
        }
    }

    /// Puts ours back in front of Explorer's when it is not the first `Shell_TrayWnd`; says whether it had to. Asked by the tick and
    /// after every request passed on to Explorer: Explorer raises its own window while it handles one, and a program that sends the
    /// next request at once (`NIM_DELETE` and then `NIM_ADD`, the way Electron and others answer `TaskbarCreated`) found Explorer's
    /// window first and talked past the host. The icon was Explorer's only and never showed in the dock (Discord, after the dock's
    /// switch was turned off and on).
    pub fn keep_first(&mut self) -> bool {
        if !self.started || self.window.is_first() {
            return false;
        }
        self.window.raise();
        true
    }

    /// Explorer made its taskbar again (`TaskbarCreated` reached us): its window may be on top now, and its rectangles are new.
    pub fn on_taskbar_created(&mut self, explorer_tray: Option<isize>) {
        if !self.started {
            return;
        }
        if !self.window.is_first() {
            self.window.raise();
        }
        self.window.mirror(explorer_tray);
    }
}

impl<W: TrayWindow, B: Broadcast> Drop for Lifecycle<W, B> {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::super::fakes::{CallLog, FakeBroadcast, FakeWindow, new_log};
    use super::*;

    fn make(log: &CallLog, broadcast_on_start: bool) -> (Lifecycle<FakeWindow, FakeBroadcast>, FakeWindow) {
        let w = FakeWindow::new(log.clone());
        (Lifecycle::new(w.clone(), FakeBroadcast { log: log.clone() }, broadcast_on_start), w)
    }

    #[test]
    fn only_facts_about_the_taskbar_are_copied() {
        // the property names Explorer's window has on the research machine
        let all = [
            "LastAutoHideBarStuckMonitor",
            "AllowConsentToStealFocus",
            "TaskbarDPI_NotificationArea",
            "TaskbarDPI_Deskband",
            "TaskbarDPI_AllTaskbars",
            "TaskbarMonitor",
            "TaskbarVisible",
            "IsAutoHideEnabled",
            "MSAA_*FCFFFFFF00000000",
            "TaskbandHWND",
            "SysSetRedraw",
            "OleEndPointID",
            "OleDropTargetInterface",
            "WindowOnEdge:03300e5f:3",
            "WindowOnEdge:306b21a5:0",
        ];
        let copied: Vec<&str> = all.iter().copied().filter(|n| should_mirror_prop(n)).collect();
        assert_eq!(
            copied,
            vec!["LastAutoHideBarStuckMonitor", "TaskbarDPI_NotificationArea", "TaskbarDPI_Deskband", "TaskbarDPI_AllTaskbars", "TaskbarMonitor", "TaskbarVisible", "IsAutoHideEnabled", "TaskbandHWND"]
        );
        assert!(should_mirror_prop("TaskbandHWND"), "the one that matters most");
        assert!(!should_mirror_prop("taskbandhwnd"), "names compare exactly");
        assert!(!should_mirror_prop(""));
    }

    #[test]
    fn a_property_explorer_withdrew_is_removed_from_ours() {
        let n = |t: &str| -> Vec<u16> { t.encode_utf16().chain([0]).collect() };
        let ours = vec![n("TaskbandHWND"), n("TaskbarVisible")];
        assert_eq!(props_to_remove(&ours, &[n("TaskbandHWND"), n("SysSetRedraw")]), vec![n("TaskbarVisible")]);
        assert!(props_to_remove(&ours, &[n("TaskbarVisible"), n("TaskbandHWND")]).is_empty());
        assert!(props_to_remove(&ours, &[]).is_empty(), "an empty list is a failed enumeration, not a withdrawal of everything");
        assert!(props_to_remove(&[], &[n("TaskbandHWND")]).is_empty());
    }

    #[test]
    fn start_makes_the_window_then_asks_for_the_icons() {
        let log = new_log();
        let (mut l, _w) = make(&log, true);
        l.start(Some(5)).unwrap();
        assert_eq!(*log.lock(), vec!["window created", "window mirrored Some(5)", "broadcast TaskbarCreated"]);
        assert!(l.is_started());
    }

    #[test]
    fn stop_destroys_the_window_before_it_broadcasts() {
        let log = new_log();
        let (mut l, w) = make(&log, true);
        l.start(None).unwrap();
        log.lock().clear();
        l.stop();
        assert_eq!(*log.lock(), vec!["window destroyed", "broadcast TaskbarCreated"], "the order is the point");
        assert!(!w.exists());
        // a second stop does nothing at all
        log.lock().clear();
        l.stop();
        assert!(log.lock().is_empty());
    }

    #[test]
    fn drop_is_a_stop() {
        let log = new_log();
        let (mut l, w) = make(&log, false);
        l.start(None).unwrap();
        log.lock().clear();
        drop(l);
        assert_eq!(*log.lock(), vec!["window destroyed", "broadcast TaskbarCreated"]);
        assert!(!w.exists());
    }

    #[test]
    fn a_window_that_cannot_be_made_broadcasts_nothing_then_or_later() {
        let log = new_log();
        let (mut l, w) = make(&log, true);
        w.fail_create();
        assert!(l.start(None).is_err());
        assert!(!l.is_started());
        l.stop();
        drop(l);
        assert!(log.lock().is_empty(), "no window, no broadcast: {:?}", log.lock());
    }

    #[test]
    fn the_start_broadcast_can_be_left_out_but_the_stop_one_cannot() {
        let log = new_log();
        let (mut l, _w) = make(&log, false);
        l.start(None).unwrap();
        assert!(!log.lock().iter().any(|e| e.starts_with("broadcast")));
        l.stop();
        assert!(log.lock().iter().any(|e| e.starts_with("broadcast")));
    }

    #[test]
    fn start_twice_is_one_start() {
        let log = new_log();
        let (mut l, _w) = make(&log, true);
        l.start(None).unwrap();
        l.start(None).unwrap();
        assert_eq!(log.lock().iter().filter(|e| e.as_str() == "window created").count(), 1);
        assert_eq!(log.lock().iter().filter(|e| e.starts_with("broadcast")).count(), 1);
    }

    #[test]
    fn the_tick_raises_only_when_ours_is_not_first() {
        let log = new_log();
        let (mut l, w) = make(&log, false);
        l.start(None).unwrap();
        log.lock().clear();
        assert_eq!(l.tick(None), TickWork::default());
        assert!(log.lock().is_empty());
        w.set_first(false);
        let t = l.tick(None);
        assert!(t.raised);
        assert_eq!(*log.lock(), vec!["window raised"]);
        assert!(l.tick(None) == TickWork::default(), "raised once, first now");
    }

    #[test]
    fn keeping_first_raises_only_a_started_window_that_lost_the_place() {
        let log = new_log();
        let (mut l, w) = make(&log, false);
        w.set_first(false);
        assert!(!l.keep_first(), "not started: nothing to keep in front");
        l.start(None).unwrap();
        log.lock().clear();
        w.set_first(true);
        assert!(!l.keep_first());
        assert!(log.lock().is_empty());
        w.set_first(false);
        assert!(l.keep_first());
        assert_eq!(*log.lock(), vec!["window raised"]);
        assert!(!l.keep_first(), "first again after the raise");
    }

    #[test]
    fn mirror_and_sweep_follow_their_counts() {
        let log = new_log();
        let (mut l, _w) = make(&log, false);
        l.start(None).unwrap();
        let mut mirrors = vec![];
        let mut sweeps = vec![];
        for n in 1..=80u32 {
            let t = l.tick(Some(9));
            if t.mirrored {
                mirrors.push(n);
            }
            if t.sweep {
                sweeps.push(n);
            }
        }
        assert_eq!(mirrors, vec![16, 32, 48, 64, 80]);
        assert_eq!(sweeps, vec![20, 40, 60, 80]);
    }

    #[test]
    fn next_tick_mirrors_matches_tick_schedule_across_cycles_and_resets() {
        let log = new_log();
        let (mut l, _w) = make(&log, false);
        assert!(!l.next_tick_mirrors(), "stopped lifecycle never mirrors");
        assert!(!l.tick(Some(9)).mirrored);

        l.start(None).unwrap();
        log.lock().clear();
        for _ in 1..=80u32 {
            let expected = l.next_tick_mirrors();
            let t = l.tick(expected.then_some(9));
            assert_eq!(t.mirrored, expected);
            let mirrored_now = log.lock().iter().any(|e| e == "window mirrored Some(9)");
            assert_eq!(mirrored_now, expected);
            log.lock().clear();
        }

        // wraparound: u32::MAX + 1 == 0, which is a multiple of MIRROR_EVERY
        l.ticks = u32::MAX;
        assert!(l.next_tick_mirrors());
        assert!(l.tick(Some(9)).mirrored);

        // stop suppresses mirroring; restarting resumes on the exact same schedule
        l.stop();
        assert!(!l.next_tick_mirrors());
        assert!(!l.tick(Some(9)).mirrored);

        l.start(None).unwrap();
        log.lock().clear();
        for _ in 1..=(MIRROR_EVERY * 2) {
            let expected = l.next_tick_mirrors();
            let t = l.tick(expected.then_some(9));
            assert_eq!(t.mirrored, expected);
        }
    }

    #[test]
    fn a_stopped_lifecycle_ticks_into_nothing() {
        let log = new_log();
        let (mut l, _w) = make(&log, false);
        assert_eq!(l.tick(None), TickWork::default());
        l.on_taskbar_created(None);
        assert!(log.lock().is_empty());
    }

    #[test]
    fn taskbar_created_raises_if_needed_and_mirrors() {
        let log = new_log();
        let (mut l, w) = make(&log, false);
        l.start(None).unwrap();
        log.lock().clear();
        w.set_first(false);
        l.on_taskbar_created(Some(3));
        assert_eq!(*log.lock(), vec!["window raised", "window mirrored Some(3)"]);
    }

    #[test]
    fn beside_mode_waits_only_when_explorer_tray_is_absent() {
        assert!(should_wait_for_explorer(false, None));
        assert!(!should_wait_for_explorer(false, Some(0x100)));
        assert!(!should_wait_for_explorer(true, None), "shell mode never waits for Explorer");
        assert!(!should_wait_for_explorer(true, Some(0x100)));
    }

    #[test]
    fn wait_for_explorer_returns_found_once_explorer_appears() {
        let polls = std::cell::Cell::new(0u32);
        let sleeps = std::cell::Cell::new(0u32);
        let res = wait_for_explorer(
            10,
            || if polls.get() >= 3 { Some(0x55) } else { None },
            || polls.set(polls.get() + 1),
            || {
                sleeps.set(sleeps.get() + 1);
                false
            },
        );
        assert_eq!(res, ExplorerWait::Found(0x55));
        assert_eq!(polls.get(), 3);
        assert_eq!(sleeps.get(), 2);
    }

    #[test]
    fn wait_for_explorer_stops_when_cancelled() {
        let polls = std::cell::Cell::new(0u32);
        let res = wait_for_explorer(10, || None, || polls.set(polls.get() + 1), || polls.get() >= 2);
        assert_eq!(res, ExplorerWait::Cancelled);
        assert_eq!(polls.get(), 2);
    }

    #[test]
    fn wait_for_explorer_times_out_after_limit_while_beating() {
        let mut polls = 0u32;
        let mut sleeps = 0u32;
        let res = wait_for_explorer(4, || None, || polls += 1, || {
            sleeps += 1;
            false
        });
        assert_eq!(res, ExplorerWait::TimedOut);
        assert_eq!(sleeps, 4);
        assert_eq!(polls, 5, "one final check after the last wait");
    }

    #[test]
    fn only_logitechs_message_only_windows_miss_the_announcement() {
        assert!(announcement_crashes("LoupedeckDeviceManagementNotificationsMessageOnlyWindow_925066778"));
        assert!(announcement_crashes("LoupedeckNativeSystemEventsNotificationsMessageOnlyWindow_165453551"));
        for class in ["NotificationIconWindowClass", "Electron_NotifyIconHostWindow", "OleMainThreadWndClass", ""] {
            assert!(!announcement_crashes(class), "{class}");
        }
    }

    #[test]
    fn open_does_not_broadcast_and_take_initial_broadcast_fires_once_with_raise() {
        let log = new_log();
        let (mut l, w) = make(&log, true);
        assert_eq!(l.take_initial_broadcast(), InitialBroadcast::default(), "nothing before open");
        l.open(Some(5)).unwrap();
        assert_eq!(*log.lock(), vec!["window created", "window mirrored Some(5)"]);
        // if Explorer grabbed #1 before TIMER_START fires, take_initial_broadcast raises ours before sending
        w.set_first(false);
        assert_eq!(l.take_initial_broadcast(), InitialBroadcast { send: true, raised: true });
        assert_eq!(*log.lock(), vec!["window created", "window mirrored Some(5)", "window raised"]);
        assert_eq!(l.take_initial_broadcast(), InitialBroadcast::default(), "only once");
    }

    #[test]
    fn catchup_settles_drains_strided_and_stops_when_pass_1_adds_nothing() {
        let log = new_log();
        let (mut l, w) = make(&log, true);
        l.open(Some(5)).unwrap();
        assert!(l.take_initial_broadcast().send);
        // 3 settle ticks return None, 4th returns Collect { pass: 1 }
        for _ in 0..(CATCHUP_SETTLE_TICKS - 1) {
            assert_eq!(l.tick_with_adds(None, 29).catchup, CatchUpWork::None);
        }
        assert_eq!(l.tick_with_adds(None, 29).catchup, CatchUpWork::Collect { pass: 1 });

        let candidates: Vec<CatchUpTarget> = (0..10).map(|i| CatchUpTarget { hwnd: 0x1000 + i, pid: 100 + i as u32 }).collect();
        l.load_catchup(1, candidates.clone(), 29);

        let mut seen = Vec::new();
        for b in 0..CATCHUP_BATCHES {
            // verify keep_first() runs on every catch-up tick before notifying the batch
            w.set_first(false);
            let work = l.tick_with_adds(None, 29);
            assert!(work.raised, "batch {b} must raise window before notify");
            match work.catchup {
                CatchUpWork::Notify { pass: 1, batch } => {
                    if b == 0 {
                        // strided: index 0 and index 8 (not consecutive 0 and 1)
                        assert_eq!(batch, vec![candidates[0], candidates[8]]);
                    }
                    seen.extend(batch);
                }
                other => panic!("expected Notify pass 1 for batch {b}, got {other:?}"),
            }
        }
        assert_eq!(seen.len(), candidates.len(), "every candidate visited exactly once");
        for c in &candidates {
            assert!(seen.contains(c));
        }

        // after 4 verify ticks with no new icons (still 29), discovery stops at Done
        for _ in 0..(CATCHUP_SETTLE_TICKS + 4) {
            assert_eq!(l.tick_with_adds(None, 29).catchup, CatchUpWork::None);
        }
    }

    #[test]
    fn catchup_runs_pass_2_when_pass_1_gains_icons_and_caps_at_max_passes() {
        let log = new_log();
        let (mut l, _w) = make(&log, true);
        l.open(None).unwrap();
        assert!(l.take_initial_broadcast().send);
        for _ in 0..(CATCHUP_SETTLE_TICKS - 1) {
            assert_eq!(l.tick_with_adds(None, 10).catchup, CatchUpWork::None);
        }
        assert_eq!(l.tick_with_adds(None, 10).catchup, CatchUpWork::Collect { pass: 1 });

        // small candidate list (< CATCHUP_BATCHES) drains in 1-per-tick batches
        let pass1 = vec![CatchUpTarget { hwnd: 1, pid: 10 }, CatchUpTarget { hwnd: 2, pid: 20 }];
        l.load_catchup(1, pass1.clone(), 10);
        assert_eq!(l.tick_with_adds(None, 10).catchup, CatchUpWork::Notify { pass: 1, batch: vec![pass1[0]] });
        assert_eq!(l.tick_with_adds(None, 11).catchup, CatchUpWork::Notify { pass: 1, batch: vec![pass1[1]] });

        // settle verify ticks: adds_now grew from 10 to 12 -> triggers Collect { pass: 2 }
        for _ in 0..(CATCHUP_SETTLE_TICKS - 1) {
            assert_eq!(l.tick_with_adds(None, 12).catchup, CatchUpWork::None);
        }
        assert_eq!(l.tick_with_adds(None, 12).catchup, CatchUpWork::Collect { pass: 2 });

        let pass2 = vec![CatchUpTarget { hwnd: 3, pid: 30 }];
        l.load_catchup(2, pass2.clone(), 12);
        assert_eq!(l.tick_with_adds(None, 12).catchup, CatchUpWork::Notify { pass: 2, batch: pass2 });
        // even if pass 2 gained icons, hard cap MAX_CATCHUP_PASSES = 2 stops immediately
        for _ in 0..(CATCHUP_SETTLE_TICKS + 4) {
            assert_eq!(l.tick_with_adds(None, 99).catchup, CatchUpWork::None);
        }
    }

    #[test]
    fn stop_mid_catchup_cancels_remaining_batches_and_preserves_order() {
        let log = new_log();
        let (mut l, _w) = make(&log, true);
        l.open(None).unwrap();
        assert!(l.take_initial_broadcast().send);
        for _ in 0..CATCHUP_SETTLE_TICKS {
            let _ = l.tick_with_adds(None, 0);
        }
        l.load_catchup(1, vec![CatchUpTarget { hwnd: 1, pid: 10 }, CatchUpTarget { hwnd: 2, pid: 20 }], 0);
        log.lock().clear();
        l.stop();
        assert_eq!(*log.lock(), vec!["window destroyed", "broadcast TaskbarCreated"]);
        assert_eq!(l.tick_with_adds(None, 0), TickWork::default());
    }

    #[test]
    fn empty_candidates_and_disabled_start_broadcast_never_run_catchup() {
        let log = new_log();
        let (mut l, _w) = make(&log, false);
        l.open(None).unwrap();
        assert_eq!(l.take_initial_broadcast(), InitialBroadcast::default());
        for _ in 0..10 {
            assert_eq!(l.tick_with_adds(None, 5).catchup, CatchUpWork::None);
        }

        let log2 = new_log();
        let (mut l2, _w2) = make(&log2, true);
        l2.open(None).unwrap();
        assert!(l2.take_initial_broadcast().send);
        for _ in 0..(CATCHUP_SETTLE_TICKS - 1) {
            assert_eq!(l2.tick_with_adds(None, 5).catchup, CatchUpWork::None);
        }
        assert_eq!(l2.tick_with_adds(None, 5).catchup, CatchUpWork::Collect { pass: 1 });
        l2.load_catchup(1, vec![], 5);
        for _ in 0..10 {
            assert_eq!(l2.tick_with_adds(None, 99).catchup, CatchUpWork::None);
        }
    }
}
