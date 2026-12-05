use super::{
    ActivePreview, CLASS_NAME, CompletedDwell, DWELL_TIMER_ID, EVENT_OBJECT_LOCATIONCHANGE,
    EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND, IsWindow, LPARAM, MessageWindow,
    PREVIEW_CONTEXT_INVALIDATED_MESSAGE, PREVIEW_CONTEXT_REVALIDATE_MESSAGE,
    PREVIEW_WINDOW_DIAGNOSTIC_DURATION, PREVIEW_WINDOW_PRACTICE_DURATION,
    PREVIEW_ZORDER_REPAIR_MESSAGE, PreparedWorkerResult, PreviewPointOwner, PreviewPointerMotion,
    PreviewReadiness, PreviewWindow, SYSTEM_LIFECYCLE_CHANGED_MESSAGE, SystemLifecycleChange,
    TASKBAR_CREATED_MESSAGE, TEST_PANIC_MESSAGE, TRAY_CALLBACK_MESSAGE, TRAY_EVENT_MESSAGE, WPARAM,
    WorkerRequestPhase, accept_worker_completion, classify_preview_pointer_motion,
    classify_preview_window_owner, pointer_motion_stays_on_active_target, post_worker_result,
    preview_context_generation_matches, preview_context_is_current, preview_event_message,
    preview_input_requires_dismissal, preview_point_owner_shares_context, registered_raw_devices,
    should_overlap_worker_resolution, timer_interval_ms, tray_status,
};
use crate::hover::{Generation, PhysicalScreenPoint};
use crate::platform::windows::TrayStatus;
use crate::platform::windows::explorer::is_explorer_window;
use crate::platform::windows::input::{RawInputActivity, RawMouseActivity};
use crate::settings::Theme;
use crate::worker::{PreviewResult, ResolverStatus, WorkerManager};
use cursorpeek_core::{ExplorerWindowId, PhysicalScreenRect, PhysicalScreenSpan};
use std::{
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::UI::{
        Input::RIDEV_INPUTSINK,
        WindowsAndMessaging::{
            FindWindowExW, HWND_MESSAGE, IsWindowVisible, MSG, PBT_APMRESUMEAUTOMATIC,
            PBT_APMSUSPEND, PM_REMOVE, PeekMessageW, PostMessageW, SPI_SETWORKAREA, SendMessageW,
            WM_DISPLAYCHANGE, WM_POWERBROADCAST, WM_SETTINGCHANGE, WM_TIMER,
        },
    },
    core::{Error, PCWSTR},
};

#[test]
fn worker_delivery_accepts_only_the_current_generation() {
    let current = Generation::from_raw(8);

    assert_eq!(
        accept_worker_completion(current, Some(Generation::from_raw(7))),
        None,
        "a delayed response must not cross a newer input generation"
    );
    assert_eq!(
        accept_worker_completion(current, Some(Generation::from_raw(9))),
        None,
        "an out-of-order future response must fail closed"
    );
    assert_eq!(
        accept_worker_completion(current, None),
        None,
        "worker errors cannot become an accepted completion"
    );
    assert_eq!(
        accept_worker_completion(current, Some(current)),
        Some(current)
    );
}

#[test]
fn overlapped_worker_result_waits_for_the_matching_dwell() {
    let generation = Generation::from_raw(12);
    let explorer_window = ExplorerWindowId::try_from_raw(0x1234).unwrap();
    let dwell = CompletedDwell {
        generation,
        anchor: PhysicalScreenPoint::new(320, 240),
        explorer_window,
        pointer_span: PhysicalScreenSpan::from_point(PhysicalScreenPoint::new(320, 240)),
    };
    let worker = PreparedWorkerResult {
        generation,
        explorer_window,
        point: PhysicalScreenPoint::new(320, 240),
        phase: WorkerRequestPhase::Overlap,
        target_bounds: PhysicalScreenRect::try_new(300, 220, 420, 300),
        result: PreviewResult::Status(ResolverStatus::Unsupported),
    };
    let mut readiness = PreviewReadiness::default();

    readiness.complete_worker(worker.clone());
    assert!(
        readiness.take_ready(generation).is_none(),
        "worker completion must not bypass the dwell deadline"
    );
    readiness.complete_dwell(dwell);
    assert_eq!(
        readiness.take_ready(generation),
        Some((dwell, worker.clone()))
    );

    readiness.complete_dwell(dwell);
    assert!(
        readiness.take_ready(generation).is_none(),
        "the dwell deadline must also wait for worker completion"
    );
    readiness.complete_worker(worker.clone());
    assert_eq!(readiness.take_ready(generation), Some((dwell, worker)));
}

#[test]
fn overlapped_unbounded_result_retries_when_the_pointer_settles_elsewhere() {
    let generation = Generation::from_raw(13);
    let explorer_window = ExplorerWindowId::try_from_raw(0x1234).unwrap();
    let request_point = PhysicalScreenPoint::new(300, 220);
    let dwell = CompletedDwell {
        generation,
        anchor: PhysicalScreenPoint::new(360, 260),
        explorer_window,
        pointer_span: PhysicalScreenSpan::try_new(300, 220, 360, 260).unwrap(),
    };
    let mut worker = PreparedWorkerResult {
        generation,
        explorer_window,
        point: request_point,
        phase: WorkerRequestPhase::Overlap,
        target_bounds: None,
        result: PreviewResult::Status(ResolverStatus::Unavailable),
    };

    assert!(
        worker.requires_settled_point_retry(dwell),
        "an early background result must not suppress a file reached before dwell completes"
    );
    worker.phase = WorkerRequestPhase::Dwell;
    assert!(
        !worker.requires_settled_point_retry(dwell),
        "a fallback request already used the settled dwell point and complete pointer span"
    );
}

#[test]
fn preview_readiness_rejects_stale_generations_and_explorer_roots() {
    let current = Generation::from_raw(20);
    let stale = Generation::from_raw(19);
    let first_explorer = ExplorerWindowId::try_from_raw(0x1234).unwrap();
    let second_explorer = ExplorerWindowId::try_from_raw(0x5678).unwrap();
    let mut readiness = PreviewReadiness::default();

    readiness.complete_dwell(CompletedDwell {
        generation: stale,
        anchor: PhysicalScreenPoint::new(10, 10),
        explorer_window: first_explorer,
        pointer_span: PhysicalScreenSpan::from_point(PhysicalScreenPoint::new(10, 10)),
    });
    readiness.complete_worker(PreparedWorkerResult {
        generation: stale,
        explorer_window: first_explorer,
        point: PhysicalScreenPoint::new(10, 10),
        phase: WorkerRequestPhase::Overlap,
        target_bounds: None,
        result: PreviewResult::Status(ResolverStatus::Unavailable),
    });
    assert!(readiness.take_ready(current).is_none());
    assert!(readiness.dwell.is_none());
    assert!(readiness.worker.is_none());

    readiness.complete_dwell(CompletedDwell {
        generation: current,
        anchor: PhysicalScreenPoint::new(10, 10),
        explorer_window: first_explorer,
        pointer_span: PhysicalScreenSpan::from_point(PhysicalScreenPoint::new(10, 10)),
    });
    readiness.complete_worker(PreparedWorkerResult {
        generation: current,
        explorer_window: second_explorer,
        point: PhysicalScreenPoint::new(10, 10),
        phase: WorkerRequestPhase::Overlap,
        target_bounds: None,
        result: PreviewResult::Status(ResolverStatus::Unavailable),
    });
    assert!(readiness.take_ready(current).is_none());
    assert!(readiness.dwell.is_none());
    assert!(readiness.worker.is_none());
}

#[test]
fn tray_status_prioritizes_pause_and_exposes_worker_recovery() {
    assert_eq!(tray_status(false, false), TrayStatus::Active);
    assert_eq!(tray_status(false, true), TrayStatus::WorkerRecovering);
    assert_eq!(tray_status(true, false), TrayStatus::Paused);
    assert_eq!(tray_status(true, true), TrayStatus::Paused);
}

#[test]
fn worker_overlap_is_bounded_to_short_interactive_dwells() {
    assert!(should_overlap_worker_resolution(Duration::from_millis(25)));
    assert!(should_overlap_worker_resolution(Duration::from_millis(50)));
    assert!(should_overlap_worker_resolution(Duration::from_millis(100)));
    assert!(!should_overlap_worker_resolution(Duration::from_millis(
        101
    )));
    assert!(!should_overlap_worker_resolution(Duration::from_secs(2)));
}

#[test]
fn shell_and_power_lifecycle_changes_recycle_the_worker() {
    assert!(SystemLifecycleChange::TaskbarCreated.recycles_worker());
    assert!(SystemLifecycleChange::Suspend.recycles_worker());
    assert!(SystemLifecycleChange::Resume.recycles_worker());
    assert!(!SystemLifecycleChange::DisplayConfiguration.recycles_worker());
    assert!(!SystemLifecycleChange::WorkArea.recycles_worker());
    assert!(SystemLifecycleChange::TaskbarCreated.prewarms_worker());
    assert!(!SystemLifecycleChange::Suspend.prewarms_worker());
    assert!(SystemLifecycleChange::Resume.prewarms_worker());
}

#[test]
fn message_window_lifecycle_and_callback_boundary_are_sound() {
    thread::spawn(|| {
        let mut first = MessageWindow::create().expect("the hidden coordinator should be created");
        let first_handle = first.handle();

        // SAFETY: `first_handle` belongs to the live window on this test thread.
        assert!(unsafe { IsWindow(Some(first_handle)).as_bool() });
        // SAFETY: The exact class is process-private. The null-parent search finds the hidden
        // top-level coordinator.
        let top_level = unsafe { FindWindowExW(None, None, CLASS_NAME, PCWSTR::null()) }
            .expect("the top-level coordinator should be discoverable");
        assert_eq!(top_level, first_handle);
        // SAFETY: The same exact class lookup is read-only; searching HWND_MESSAGE verifies the
        // coordinator was not created in the message-only hierarchy.
        let message_only =
            unsafe { FindWindowExW(Some(HWND_MESSAGE), None, CLASS_NAME, PCWSTR::null()) };
        assert!(
            message_only.is_err(),
            "the coordinator must not remain message-only because broadcasts would be lost"
        );
        assert!(
            !is_explorer_window(first_handle),
            "the private coordinator must fail the Explorer candidate gate"
        );
        assert_raw_input_registrations(first_handle);

        let tray_wparam = WPARAM(0x0123_4567);
        let tray_lparam = LPARAM(0x7654_0321);
        // SAFETY: The synthetic notification carries only the same scalar values used by the
        // Shell's version-4 callback contract and targets the live coordinator directly.
        let result = unsafe {
            SendMessageW(
                first_handle,
                TRAY_CALLBACK_MESSAGE,
                Some(tray_wparam),
                Some(tray_lparam),
            )
        };
        assert_eq!(result.0, 0);
        let mut tray_event = MSG::default();
        // SAFETY: `tray_event` is writable storage and the exact private filter removes only
        // the callback copy posted by CursorPeek's own WNDPROC.
        let found = unsafe {
            PeekMessageW(
                &mut tray_event,
                Some(first_handle),
                TRAY_EVENT_MESSAGE,
                TRAY_EVENT_MESSAGE,
                PM_REMOVE,
            )
        };
        assert!(found.as_bool());
        assert_eq!(tray_event.wParam, tray_wparam);
        assert_eq!(tray_event.lParam, tray_lparam);

        let taskbar_created = TASKBAR_CREATED_MESSAGE.load(Ordering::Acquire);
        assert_ne!(taskbar_created, 0);
        for (message, parameter, expected, expected_result) in [
            (
                WM_DISPLAYCHANGE,
                WPARAM(32),
                SystemLifecycleChange::DisplayConfiguration,
                0,
            ),
            (
                WM_SETTINGCHANGE,
                WPARAM(SPI_SETWORKAREA.0 as usize),
                SystemLifecycleChange::WorkArea,
                0,
            ),
            (
                taskbar_created,
                WPARAM(0),
                SystemLifecycleChange::TaskbarCreated,
                0,
            ),
            (
                WM_POWERBROADCAST,
                WPARAM(PBT_APMSUSPEND as usize),
                SystemLifecycleChange::Suspend,
                1,
            ),
            (
                WM_POWERBROADCAST,
                WPARAM(PBT_APMRESUMEAUTOMATIC as usize),
                SystemLifecycleChange::Resume,
                1,
            ),
        ] {
            // SAFETY: These synchronous, pointer-free messages target the live coordinator
            // directly rather than broadcasting into other applications.
            let result = unsafe { SendMessageW(first_handle, message, Some(parameter), None) };
            assert_eq!(result.0, expected_result);
            let mut queued = MSG::default();
            // SAFETY: queued is writable storage; the exact private-message filter removes
            // only CursorPeek's reduced lifecycle event from this owning thread's queue.
            let found = unsafe {
                PeekMessageW(
                    &mut queued,
                    Some(first_handle),
                    SYSTEM_LIFECYCLE_CHANGED_MESSAGE,
                    SYSTEM_LIFECYCLE_CHANGED_MESSAGE,
                    PM_REMOVE,
                )
            };
            assert!(found.as_bool());
            assert_eq!(
                SystemLifecycleChange::from_message_parameter(queued.wParam.0),
                Some(expected)
            );
        }

        // Unrelated settings broadcasts still receive default processing and do not cancel
        // product state through the private lifecycle path.
        // SAFETY: This synchronous pointer-free message targets the live coordinator owned by
        // the current test thread.
        unsafe { SendMessageW(first_handle, WM_SETTINGCHANGE, Some(WPARAM(0)), None) };
        let mut unrelated = MSG::default();
        // SAFETY: `unrelated` is writable and the exact private filter only inspects this
        // thread's live coordinator queue.
        let found = unsafe {
            PeekMessageW(
                &mut unrelated,
                Some(first_handle),
                SYSTEM_LIFECYCLE_CHANGED_MESSAGE,
                SYSTEM_LIFECYCLE_CHANGED_MESSAGE,
                PM_REMOVE,
            )
        };
        assert!(!found.as_bool());

        // Unknown or pointer-bearing power events stay with DefWindowProc and are never
        // copied into CursorPeek's scalar lifecycle queue.
        // SAFETY: The deliberately unknown scalar parameter carries no pointer and is sent
        // synchronously to the live coordinator on this test thread.
        unsafe {
            SendMessageW(
                first_handle,
                WM_POWERBROADCAST,
                Some(WPARAM(u32::MAX as usize)),
                None,
            )
        };
        // SAFETY: `unrelated` remains writable and the private-message filter only reads this
        // thread's live coordinator queue.
        let found = unsafe {
            PeekMessageW(
                &mut unrelated,
                Some(first_handle),
                SYSTEM_LIFECYCLE_CHANGED_MESSAGE,
                SYSTEM_LIFECYCLE_CHANGED_MESSAGE,
                PM_REMOVE,
            )
        };
        assert!(!found.as_bool());

        first.restart_dwell_in_explorer(
            PhysicalScreenPoint::new(-10, 20),
            ExplorerWindowId::try_from_raw(1).unwrap(),
            Instant::now(),
        );
        assert!(first.dwell_timer_is_armed());
        first
            .handle_system_lifecycle_change(SystemLifecycleChange::DisplayConfiguration)
            .expect("display invalidation without a tray should be infallible");
        assert!(
            !first.dwell_timer_is_armed(),
            "display changes must cancel stale physical hover work"
        );
        first
            .handle_system_lifecycle_change(SystemLifecycleChange::Suspend)
            .expect("suspend invalidation without a worker should be infallible");
        assert!(first.power_suspended);
        first
            .handle_system_lifecycle_change(SystemLifecycleChange::Resume)
            .expect("resume invalidation without a worker should be infallible");
        assert!(!first.power_suspended);
        first.restart_dwell_in_explorer(
            PhysicalScreenPoint::new(-10, 20),
            ExplorerWindowId::try_from_raw(1).unwrap(),
            Instant::now(),
        );
        first.handle_dwell_timer(Instant::now());
        assert!(
            first.dwell_timer_is_armed(),
            "an early timer must re-arm the remaining dwell"
        );

        // SAFETY: This posts an early message using the live window's owned timer ID and no
        // callback pointer. The monotonic state must re-arm the remaining dwell instead of
        // treating message arrival alone as expiry.
        unsafe {
            PostMessageW(
                Some(first_handle),
                WM_TIMER,
                WPARAM(DWELL_TIMER_ID),
                LPARAM(0),
            )
        }
        .expect("the early timer message should be queued");

        // SAFETY: The live window owns the receiving queue and this private message carries
        // only zero-valued parameters. Dispatch deliberately panics inside the WNDPROC's
        // catch_unwind boundary.
        unsafe { PostMessageW(Some(first_handle), TEST_PANIC_MESSAGE, WPARAM(0), LPARAM(0)) }
            .expect("the callback test message should be queued");
        post_worker_result(first_handle.0 as usize);
        first
            .request_shutdown()
            .expect("the shutdown message should be queued");
        first
            .run_message_loop()
            .expect("the queued messages should be pumped");

        // SAFETY: Checking a stale HWND with IsWindow is the documented validity probe.
        assert!(!unsafe { IsWindow(Some(first_handle)).as_bool() });
        assert!(
            registered_raw_devices()
                .expect("the process registration should be queryable")
                .is_empty(),
            "raw input should be unregistered before window teardown"
        );

        let mut application = MessageWindow::create_with_dwell_delay(Duration::from_millis(650))
            .expect("the application message window should be created");
        assert_eq!(application.dwell_delay(), Duration::from_millis(650));
        assert!(
            application.prepare_preview_window(Theme::System, "test", 0),
            "the application should prepare its preview window before the first hover"
        );
        let prepared_preview = application
            .preview_window
            .as_ref()
            .expect("successful preparation retains the preview window")
            .handle();
        // SAFETY: The prepared preview handle is live and queried synchronously on its owner
        // thread. Startup preparation must not make the window visible.
        assert!(!unsafe { IsWindowVisible(prepared_preview).as_bool() });
        let application_handle = application.handle();
        let worker_manager = WorkerManager::start(
            crate::settings::LegacyEncoding::Auto,
            cursorpeek_core::protocol::DEFAULT_PREVIEW_CACHE_ENTRIES,
        )
        .expect("the lazy worker manager should start");
        application
            .request_shutdown()
            .expect("the application shutdown message should be queued");
        application
            .run_application_without_tray(worker_manager)
            .expect("normal application shutdown should join the worker manager");
        // SAFETY: The normal application loop consumed and dropped its owned HWND.
        assert!(!unsafe { IsWindow(Some(application_handle)).as_bool() });

        let diagnostic =
            MessageWindow::create().expect("the diagnostic message window should be created");
        let diagnostic_handle = diagnostic.handle();
        let report = diagnostic
            .run_input_diagnostics(Duration::from_nanos(1))
            .expect("the minimum bounded diagnostic should finish");
        assert!(report.unmatched_changes() <= report.changed_samples());
        assert!(report.changed_samples() <= report.active_samples());

        // SAFETY: The consuming diagnostic loop has dropped its owned HWND.
        assert!(!unsafe { IsWindow(Some(diagnostic_handle)).as_bool() });
        assert!(
            registered_raw_devices()
                .expect("the process registration should be queryable")
                .is_empty(),
            "diagnostic timers and Raw Input should stop before window teardown"
        );

        for _ in 0..100 {
            let window = MessageWindow::create()
                .expect("class cleanup should allow repeated message-window creation");
            let handle = window.handle();

            // SAFETY: `handle` belongs to the live window on this test thread.
            assert!(unsafe { IsWindow(Some(handle)).as_bool() });
            assert_raw_input_registrations(handle);
            drop(window);

            // SAFETY: Checking a stale HWND with IsWindow is the documented validity probe.
            assert!(!unsafe { IsWindow(Some(handle)).as_bool() });
            assert!(
                registered_raw_devices()
                    .expect("the process registration should be queryable")
                    .is_empty(),
                "raw input should be removed on every lifecycle"
            );
        }
    })
    .join()
    .expect("the message-window test thread should not panic");
}

#[test]
fn timer_intervals_round_up_and_respect_windows_limits() {
    assert_eq!(timer_interval_ms(Duration::from_nanos(1)), 10);
    assert_eq!(timer_interval_ms(Duration::from_micros(10_001)), 11);
    assert_eq!(timer_interval_ms(Duration::from_millis(400)), 400);
    assert_eq!(timer_interval_ms(Duration::MAX), 2_147_483_647);
}

#[test]
fn preview_practice_allows_more_operator_time_without_changing_evidence_timing() {
    assert_eq!(
        PREVIEW_WINDOW_DIAGNOSTIC_DURATION,
        Duration::from_millis(1_500)
    );
    assert_eq!(PREVIEW_WINDOW_PRACTICE_DURATION, Duration::from_secs(5));
}

#[test]
fn preview_dismisses_on_relevant_or_unreadable_raw_input() {
    assert!(!preview_input_requires_dismissal(&Ok(Some(
        RawInputActivity::Mouse(RawMouseActivity::for_test(false, false))
    ))));
    assert!(preview_input_requires_dismissal(&Ok(Some(
        RawInputActivity::Mouse(RawMouseActivity::for_test(true, false))
    ))));
    assert!(preview_input_requires_dismissal(&Ok(Some(
        RawInputActivity::Mouse(RawMouseActivity::for_test(false, true))
    ))));
    assert!(preview_input_requires_dismissal(&Ok(Some(
        RawInputActivity::Keyboard
    ))));
    assert!(preview_input_requires_dismissal(&Ok(None)));
    assert!(preview_input_requires_dismissal(&Err(Error::empty())));
}

#[test]
fn preview_guard_accepts_the_complete_target_rectangle_only_in_the_target_explorer() {
    let anchor = PhysicalScreenPoint::new(-400, 250);
    let bounds = PhysicalScreenRect::try_new(-400, 250, -350, 300).unwrap();
    assert!(preview_context_is_current(bounds, Some(anchor), true));
    assert!(preview_context_is_current(
        bounds,
        Some(PhysicalScreenPoint::new(-351, 299)),
        true
    ));
    assert!(!preview_context_is_current(
        bounds,
        Some(PhysicalScreenPoint::new(-350, 299)),
        true
    ));
    assert!(!preview_context_is_current(bounds, Some(anchor), false));
    assert!(!preview_context_is_current(bounds, None, true));
}

#[test]
fn preview_ownership_is_bounded_by_the_verified_source_rectangle() {
    let active = ActivePreview {
        generation: Generation::from_raw(24),
        explorer_window: ExplorerWindowId::try_from_raw(1).unwrap(),
        target_bounds: PhysicalScreenRect::try_new(100, 200, 300, 400).unwrap(),
    };
    let inside = PhysicalScreenPoint::new(299, 399);
    let outside = PhysicalScreenPoint::new(300, 399);

    assert!(preview_point_owner_shares_context(
        inside,
        active,
        PreviewPointOwner::TargetExplorer
    ));
    assert!(preview_point_owner_shares_context(
        outside,
        active,
        PreviewPointOwner::TargetExplorer
    ));
    for owner in [
        PreviewPointOwner::ActivePreview,
        PreviewPointOwner::TargetExplorerInfotip,
    ] {
        assert!(preview_point_owner_shares_context(inside, active, owner));
        assert!(!preview_point_owner_shares_context(outside, active, owner));
    }
    assert!(!preview_point_owner_shares_context(
        inside,
        active,
        PreviewPointOwner::Unrelated
    ));
}

#[test]
fn preview_root_is_recognized_as_the_active_preview_owner() {
    thread::spawn(|| {
        let preview = PreviewWindow::create().expect("the preview window should be created");
        let unrelated = PreviewWindow::create().expect("the unrelated window should be created");
        let active = ActivePreview {
            generation: Generation::from_raw(24),
            explorer_window: ExplorerWindowId::try_from_raw(1).unwrap(),
            target_bounds: PhysicalScreenRect::try_new(100, 200, 300, 400).unwrap(),
        };

        assert_eq!(
            classify_preview_window_owner(preview.handle(), active, Some(preview.handle())),
            PreviewPointOwner::ActivePreview
        );
        assert_eq!(
            classify_preview_window_owner(unrelated.handle(), active, Some(preview.handle())),
            PreviewPointOwner::Unrelated
        );
        assert!(preview_point_owner_shares_context(
            PhysicalScreenPoint::new(299, 399),
            active,
            PreviewPointOwner::ActivePreview
        ));
    })
    .join()
    .expect("the preview ownership test thread should not panic");
}

#[test]
fn pointer_motion_preserves_only_the_active_target() {
    let bounds = PhysicalScreenRect::try_new(100, 200, 300, 400).unwrap();
    let active = Some(ActivePreview {
        generation: Generation::from_raw(24),
        explorer_window: ExplorerWindowId::try_from_raw(1).unwrap(),
        target_bounds: bounds,
    });

    assert!(pointer_motion_stays_on_active_target(
        active,
        PhysicalScreenPoint::new(299, 399)
    ));
    assert!(!pointer_motion_stays_on_active_target(
        active,
        PhysicalScreenPoint::new(300, 399)
    ));
    assert!(!pointer_motion_stays_on_active_target(
        None,
        PhysicalScreenPoint::new(150, 250)
    ));
}

#[test]
fn pointer_motion_restarts_quickly_only_between_items_in_the_same_target_explorer() {
    let bounds = PhysicalScreenRect::try_new(100, 200, 300, 400).unwrap();
    let active = Some(ActivePreview {
        generation: Generation::from_raw(24),
        explorer_window: ExplorerWindowId::try_from_raw(1).unwrap(),
        target_bounds: bounds,
    });

    assert_eq!(
        classify_preview_pointer_motion(active, PhysicalScreenPoint::new(299, 399), true),
        PreviewPointerMotion::Preserve
    );
    assert_eq!(
        classify_preview_pointer_motion(active, PhysicalScreenPoint::new(301, 399), true),
        PreviewPointerMotion::Reshow
    );
    assert_eq!(
        classify_preview_pointer_motion(active, PhysicalScreenPoint::new(301, 399), false),
        PreviewPointerMotion::Cancel
    );
    assert_eq!(
        classify_preview_pointer_motion(None, PhysicalScreenPoint::new(301, 399), false),
        PreviewPointerMotion::Restart
    );
}

#[test]
fn stale_context_events_cannot_dismiss_a_newer_preview() {
    let generation = Generation::from_raw(25);
    let active = Some(ActivePreview {
        generation,
        explorer_window: ExplorerWindowId::try_from_raw(1).unwrap(),
        target_bounds: PhysicalScreenRect::try_new(250, 150, 350, 250).unwrap(),
    });

    assert!(!preview_context_generation_matches(active, 24));
    assert!(preview_context_generation_matches(active, 25));
    assert!(!preview_context_generation_matches(None, 25));
}

#[test]
fn foreground_changes_revalidate_while_target_object_changes_invalidate() {
    assert_eq!(
        preview_event_message(EVENT_SYSTEM_FOREGROUND, false, false),
        Some(PREVIEW_CONTEXT_REVALIDATE_MESSAGE)
    );
    assert_eq!(
        preview_event_message(EVENT_OBJECT_SHOW, false, true),
        Some(PREVIEW_ZORDER_REPAIR_MESSAGE)
    );
    assert_eq!(
        preview_event_message(EVENT_OBJECT_LOCATIONCHANGE, true, false),
        Some(PREVIEW_CONTEXT_INVALIDATED_MESSAGE)
    );
    assert_eq!(
        preview_event_message(EVENT_OBJECT_LOCATIONCHANGE, false, false),
        None
    );
    assert_eq!(preview_event_message(EVENT_OBJECT_SHOW, false, false), None);
}

fn assert_raw_input_registrations(target: windows::Win32::Foundation::HWND) {
    let registrations =
        registered_raw_devices().expect("the process registrations should be queryable");
    assert_eq!(registrations.len(), 2);
    assert_eq!(
        registrations
            .iter()
            .map(|registration| registration.usUsage)
            .collect::<Vec<_>>(),
        vec![0x02, 0x06],
        "mouse and keyboard generic-desktop devices should be observed"
    );
    assert!(
        registrations.iter().all(|registration| {
            registration.hwndTarget == target && registration.dwFlags == RIDEV_INPUTSINK
        }),
        "both Raw Input classes should target the message window without capture flags"
    );
}
