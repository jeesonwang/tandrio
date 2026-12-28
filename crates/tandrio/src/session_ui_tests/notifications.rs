use super::*;
use crate::ui::Submission;

fn assert_notice<V: SessionView>(
    view: &RecordingView<V>,
    hosted: bool,
    prefix: &str,
    kind: ToastKind,
) {
    let systems = view.systems.lock().unwrap();
    let toasts = view.toasts.lock().unwrap();
    let messages = if hosted {
        assert!(
            systems.is_empty(),
            "temporary notice entered TUI history: {systems:?}"
        );
        assert_eq!(*view.toast_kinds.lock().unwrap(), [kind]);
        &*toasts
    } else {
        assert!(
            toasts.is_empty(),
            "plain output lost its text notice: {toasts:?}"
        );
        &*systems
    };
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(
        messages[0].starts_with(prefix),
        "expected {prefix:?}, got {messages:?}"
    );
}

#[tokio::test]
async fn transient_command_validation_and_empty_results_use_the_view_channel() {
    for hosted in [false, true] {
        for (command, prefix, kind) in [
            (
                "/reload extra",
                "invalid usage for /reload",
                ToastKind::Danger,
            ),
            (
                "/notification-missing",
                "unknown command: /notification-missing",
                ToastKind::Info,
            ),
            ("/skill", crate::input::SKILL_GONE, ToastKind::Info),
            (
                "/rewind",
                "rewind history is unavailable: session actor closed",
                ToastKind::Danger,
            ),
            ("/rename New title", "rename failed:", ToastKind::Danger),
        ] {
            let mut rt = test_runtime();
            let mut view = RecordingView::new();
            view.hosted = hosted;
            rt.handle_line(command.into(), &mut view).await;
            assert_notice(&view, hosted, prefix, kind);
        }
    }
}

#[tokio::test]
async fn empty_rewind_history_is_distinct_from_a_failed_read() {
    for hosted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime();
        rt.handle = spawn_idle_handle_at(dir.path().join("session.jsonl"));
        let mut view = RecordingView::new();
        view.hosted = hosted;
        rt.handle_line("/rewind".into(), &mut view).await;
        assert_notice(
            &view,
            hosted,
            "no rewind points recorded yet",
            ToastKind::Info,
        );
        assert!(rt.pending_rewind.is_none());
        rt.handle.send(SessionCommand::Shutdown);
    }
}

#[tokio::test]
async fn transient_busy_commands_preserve_the_inflight_operation() {
    for hosted in [false, true] {
        for (command, prefix) in [
            ("/compact", "cannot compact while reload is running"),
            ("/rewind", "cannot rewind while reload is running"),
            ("/skills example", "reload is already running"),
        ] {
            let mut rt = test_runtime();
            let (_tx, rx) = oneshot::channel();
            rt.reload_rx = Some(rx);
            let mut view = RecordingView::new();
            view.hosted = hosted;
            rt.handle_line(command.into(), &mut view).await;
            assert_notice(&view, hosted, prefix, ToastKind::Danger);
            assert!(matches!(
                rt.reload_rx.as_mut().unwrap().try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
        }
    }
}

#[tokio::test]
async fn transient_steer_save_failure_preserves_the_active_setting() {
    for hosted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        // A directory still rejects the save, and its sibling lock is now
        // owned by the same temporary workspace.
        let invalid_config = dir.path().join("config.toml");
        std::fs::create_dir(&invalid_config).unwrap();
        let mut rt = test_runtime();
        rt.config_path = Some(invalid_config);
        let before = rt.follow_up;
        let mut view = RecordingView::new();
        view.hosted = hosted;
        rt.handle_line("/steer".into(), &mut view).await;
        assert_notice(&view, hosted, "", ToastKind::Danger);
        assert_eq!(rt.follow_up, before);
    }
}

#[tokio::test]
async fn transient_task_failures_use_the_view_channel() {
    for hosted in [false, true] {
        for (input, prefix) in [
            (InputEvent::OpenTasks, "failed to list background tasks:"),
            (
                InputEvent::Line("/tasks".into()),
                "failed to list background tasks:",
            ),
            (
                InputEvent::TasksSelectPage {
                    owner_session_id: None,
                    task_id: "missing".into(),
                    offset: 0,
                },
                "task log page error:",
            ),
            (
                InputEvent::TasksKill {
                    owner_session_id: None,
                    task_id: "missing".into(),
                },
                "kill task error:",
            ),
        ] {
            let mut rt = test_runtime();
            let mut view = RecordingView::new();
            view.hosted = hosted;
            rt.dispatch_input(input, &mut view).await;
            assert_notice(&view, hosted, prefix, ToastKind::Danger);
        }
    }
}

#[test]
fn transient_skills_completion_uses_notifications_with_or_without_a_picker() {
    for hosted in [false, true] {
        for open in [false, true] {
            for result in [Ok(()), Err("skills reload failed".to_string())] {
                let mut view = RecordingView::with_inner(TuiView::headless_for_test(42, 12));
                view.hosted = hosted;
                if open && hosted {
                    view.overlay(OverlayCommand::Open(OverlayOpen::Skills {
                        items: Vec::new(),
                    }));
                }
                let (text, kind) = if result.is_ok() {
                    ("skills reloaded", ToastKind::Info)
                } else {
                    ("skills reload failed", ToastKind::Danger)
                };
                crate::session_ui::finish_skills_reload(
                    &mut view,
                    crate::session_ui::SkillReloadContext {
                        skills: &[],
                        diagnostics: &[],
                        cwd: std::path::Path::new("/repo"),
                        home: None,
                        user_dir: None,
                        skill_home: None,
                    },
                    result,
                );
                // Plain mode also prints the skills inventory after a success.
                if !hosted && kind == ToastKind::Info {
                    assert_eq!(view.systems.lock().unwrap()[0], text);
                    assert!(view.toasts.lock().unwrap().is_empty());
                } else {
                    assert_notice(&view, hosted, text, kind);
                }
                assert_eq!(view.overlay_open(OverlayKind::Skills), open && hosted);
                if hosted {
                    view.inner.draw().unwrap();
                    let buffer = view.inner.test_backend().buffer();
                    assert!(
                        (0..buffer.area.height).any(|y| {
                            (0..buffer.area.width)
                                .map(|x| buffer[(x, y)].symbol())
                                .collect::<String>()
                                .contains(text)
                        }),
                        "notice must be visible with or without the picker"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn transient_unconfirmed_task_stop_keeps_the_task_overlay_open() {
    for hosted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = test_runtime();
        rt.handle = spawn_idle_handle_with_command_results(
            dir.path().join("session.jsonl"),
            None,
            None,
            None,
            Ok(tools::KillOutcome::Unconfirmed),
        );
        let mut view = RecordingView::new();
        view.hosted = hosted;
        if hosted {
            view.overlay(OverlayCommand::Open(OverlayOpen::Tasks {
                tasks: Vec::new(),
            }));
        }
        rt.dispatch_input(
            InputEvent::TasksKill {
                owner_session_id: None,
                task_id: "running".into(),
            },
            &mut view,
        )
        .await;
        assert_notice(
            &view,
            hosted,
            "task stop requested, but cleanup is not yet confirmed",
            ToastKind::Danger,
        );
        assert_eq!(view.overlay_open(OverlayKind::Tasks), hosted);
        rt.handle.send(SessionCommand::Shutdown);
    }
}

async fn assert_loop_notices(
    input: InputEvent,
    hosted: bool,
    compact: Option<Result<bool, String>>,
    rewind: Option<RewindReport>,
    expected: &[&str],
    kinds: &[ToastKind],
) {
    let dir = tempfile::tempdir().unwrap();
    let handle = spawn_idle_handle_with_command_results(
        dir.path().join("session.jsonl"),
        None,
        compact,
        rewind,
        Err("session shut down".into()),
    );
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = input_event_channel();
    let mut view = RecordingView::new();
    view.hosted = hosted;
    let systems = view.systems.clone();
    let toasts = view.toasts.clone();
    let toast_kinds = view.toast_kinds.clone();
    let ui = tokio::spawn(async move {
        run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            hanging_factory(Arc::new(AtomicUsize::new(0))),
            &mut view,
        )
        .await
    });
    input_tx.send(input).unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            if systems.lock().unwrap().len() + toasts.lock().unwrap().len() >= expected.len() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("command completion is displayed");
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), ui).await.unwrap().unwrap(),
        0
    );
    if hosted {
        assert!(
            systems.lock().unwrap().is_empty(),
            "temporary feedback entered TUI history"
        );
        assert_eq!(*toasts.lock().unwrap(), expected);
        assert_eq!(*toast_kinds.lock().unwrap(), kinds);
    } else {
        assert_eq!(*systems.lock().unwrap(), expected);
        assert!(toasts.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn transient_compact_completions_use_the_view_channel() {
    for hosted in [false, true] {
        for (result, text, kind) in [
            (Some(Ok(false)), "nothing to compact", ToastKind::Info),
            (
                Some(Err("compact rejected".into())),
                "compact rejected",
                ToastKind::Danger,
            ),
            (
                None,
                "compact failed. Shorten your prompt or start a new session.",
                ToastKind::Danger,
            ),
        ] {
            assert_loop_notices(
                InputEvent::Line("/compact".into()),
                hosted,
                result,
                None,
                &[text],
                &[kind],
            )
            .await;
        }
    }
}

#[tokio::test]
async fn transient_rewind_completions_use_the_view_channel() {
    for hosted in [false, true] {
        for (report, text, kind) in [
            (
                Some(RewindReport::error("rewind rejected")),
                "rewind rejected",
                ToastKind::Danger,
            ),
            (
                Some(RewindReport {
                    message: "rewound".into(),
                    ..Default::default()
                }),
                "rewound",
                ToastKind::Info,
            ),
            (
                Some(RewindReport {
                    message: "rewound".into(),
                    had_images: true,
                    ..Default::default()
                }),
                "rewound · reattach images",
                ToastKind::Info,
            ),
            (
                None,
                "rewind failed. Reopen the session and check its history before retrying.",
                ToastKind::Danger,
            ),
        ] {
            assert_loop_notices(
                InputEvent::RewindConfirm { target: 1 },
                hosted,
                None,
                report,
                &[text],
                &[kind],
            )
            .await;
        }
    }
}

#[tokio::test]
async fn audit_fixes_rename_failure_keeps_the_exact_editable_draft() {
    let mut rt = test_runtime();
    let mut view = TuiView::headless_for_test(42, 12);
    view.set_input("unfinished composer draft");
    view.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: String::new(),
    }));
    view.handle_terminal(crossterm::event::Event::Paste("Retry-title-👩‍💻".into()));
    let event = view
        .handle_terminal(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        ))
        .expect("rename submission");
    assert_eq!(event, InputEvent::Line("/rename Retry-title-👩‍💻".into()));
    assert!(
        view.overlay_open(OverlayKind::Rename),
        "submission waits for its save acknowledgement"
    );
    rt.dispatch_input(event, &mut view).await;
    assert!(
        view.overlay_open(OverlayKind::Rename),
        "write failure preserves the editor"
    );
    assert_eq!(view.input_text(), "unfinished composer draft");
    view.draw().unwrap();
    let buffer = view.test_backend().buffer();
    let screen = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        screen.contains("Retry-title-") && screen.contains("rename failed:"),
        "{screen}"
    );
    view.handle_terminal(crossterm::event::Event::Key(
        crossterm::event::KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
    ));
    assert_eq!(
        view.handle_terminal(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        )),
        Some(InputEvent::Line("/rename Retry-title-👩‍💻!".into()))
    );
    view.handle_terminal(crossterm::event::Event::Key(
        crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
    ));
    assert!(!view.overlay_open(OverlayKind::Rename));
}

#[tokio::test]
async fn audit_fixes_rename_success_closes_after_the_save_acknowledgement() {
    let (handle, workspace) =
        spawn_scripted(Vec::new(), Arc::new(AtomicPermission::deny_by_default())).await;
    let mut rt = test_runtime();
    rt.handle = handle;
    let mut view = TuiView::headless_for_test(52, 18);
    view.overlay(OverlayCommand::Open(OverlayOpen::Rename {
        initial: "Saved title".into(),
    }));
    let event = view
        .handle_terminal(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        ))
        .unwrap();
    assert!(view.overlay_open(OverlayKind::Rename));
    rt.dispatch_input(event, &mut view).await;
    assert!(!view.overlay_open(OverlayKind::Rename));
    assert_eq!(
        last_session_meta(&workspace.path().join("session.jsonl"))
            .unwrap()
            .title
            .as_deref(),
        Some("Saved title")
    );
    rt.handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn audit_fixes_pending_session_rejections_preserve_text_and_state() {
    for hosted in [false, true] {
        for input in [
            InputEvent::Line("/new".into()),
            InputEvent::ComposerSubmit(Submission {
                text: "queued text".into(),
                command_text: "queued text".into(),
                image_spans: Vec::new(),
            }),
            InputEvent::ResumeSession(PathBuf::from("/tmp/other.jsonl")),
            InputEvent::DeleteListedSession(PathBuf::from("/tmp/other.jsonl")),
            InputEvent::ForkConfirm {
                kind: crate::ui::WorktreeChoiceKind::Fork,
                worktree: false,
                remember: None,
                title: None,
            },
            InputEvent::SteerSubmit,
            InputEvent::DeleteConfirm,
        ] {
            let deletion = matches!(input, InputEvent::DeleteConfirm);
            let mut rt = test_runtime();
            let (_tx, rx) = oneshot::channel();
            rt.delete_rx = Some(rx);
            let mut view = RecordingView::new();
            view.hosted = hosted;
            rt.dispatch_input(input, &mut view).await;
            assert_notice(
                &view,
                hosted,
                if deletion {
                    "delete already in progress"
                } else {
                    "session operation in progress"
                },
                ToastKind::Danger,
            );
            assert!(matches!(
                rt.delete_rx.as_mut().unwrap().try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            assert!(rt.replace_phase.is_none());
        }
    }
}

#[tokio::test]
async fn audit_fixes_redundant_session_selections_and_rewind_cancel_keep_text() {
    for hosted in [false, true] {
        for input in [
            InputEvent::ResumeSession(PathBuf::from("/tmp/dummy.jsonl")),
            InputEvent::DeleteListedSession(PathBuf::from("/tmp/dummy.jsonl")),
        ] {
            let mut rt = test_runtime();
            let mut view = RecordingView::new();
            view.hosted = hosted;
            rt.dispatch_input(input, &mut view).await;
            assert_notice(&view, hosted, "already on this session", ToastKind::Info);
            assert!(rt.replace_phase.is_none());
        }
        let mut rt = test_runtime();
        let (_tx, rx) = oneshot::channel();
        rt.rewind_rx = Some(crate::session_ui::RewindOperation::Applying(rx));
        let mut view = RecordingView::new();
        view.hosted = hosted;
        rt.dispatch_input(
            InputEvent::CtrlC {
                queue_edit_aborted: false,
                editing_prompt_id: None,
                edit_stash: None,
            },
            &mut view,
        )
        .await;
        assert_notice(&view, hosted, "rewind cannot be stopped", ToastKind::Danger);
        assert!(rt.rewind_rx.is_some());
    }
}

#[tokio::test]
async fn transient_extension_commands_use_notifications_when_pickers_are_closed() {
    for hosted in [false, true] {
        for (input, start) in [
            (InputEvent::SkillsReload, "reloading skills"),
            (
                InputEvent::McpsReconnect {
                    server: "demo".into(),
                },
                "reconnecting demo",
            ),
        ] {
            assert_loop_notices(
                input,
                hosted,
                None,
                None,
                &[start, "busy"],
                &[ToastKind::Info, ToastKind::Danger],
            )
            .await;
        }
    }
}
