//! Headless tests exercise the real checkbox handlers and the single frozen command.

use super::operation_view_tests::connected;
use super::{Operation, UiCommand, UiOptions, UiPhase};
use crate::UiComponent;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AppContext, InputEvent, KeyUpEvent, Keystroke, ScrollDelta, TestAppContext, point, px, size,
};
use std::sync::mpsc::TryRecvError;

#[gpui_kit::test]
fn mac_install_and_upgrade_are_fixed_and_do_not_offer_shell_actions(cx: &mut TestAppContext) {
    for operation in [Operation::Install, Operation::Upgrade] {
        let (fixture, commands, snapshots, _responses) = super::operation_view_tests::connected_on(
            cx,
            UiOptions {
                install_dir: "/test-home/Applications".into(),
                previous_version: Some("1.0.0".into()),
                ..options(operation)
            },
            super::Platform::MacOS,
        );
        cx.update_window(fixture.window.into(), |_, window, cx| {
            window.render_frame(cx);
            for id in ["browse", "desktop", "start-menu", "maintenance-uninstall"] {
                assert!(window.try_find(id).is_none());
            }
            window.click("consent", cx);
            window.click("start", cx);
            window.render_frame(cx);
            assert!(window.try_find("cancel").is_none());
        })
        .unwrap();
        assert!(matches!(commands.try_recv().unwrap(), UiCommand::Start {
            operation: Some(op), selected_components: Some(ids), install_dir,
            desktop_shortcut: false, start_menu_shortcut: false, ..
        } if op == operation && ids == ["core"] && install_dir == std::path::Path::new("/test-home/Applications")));
        snapshots
            .send(crate::UiSnapshot {
                phase: UiPhase::Succeeded,
                ..Default::default()
            })
            .unwrap();
        fixture.update(cx, |view, _, cx| {
            view.poll(cx);
            assert!(!view.shows_launch());
            assert!(view.may_close(cx));
        });
    }
}

#[gpui_kit::test]
fn mac_uninstall_requires_fresh_consent_even_without_optional_components(cx: &mut TestAppContext) {
    let (fixture, commands, _snapshots, _responses) = super::operation_view_tests::connected_on(
        cx,
        UiOptions {
            operation: Operation::Repair,
            install_dir: "/test-home/Applications".into(),
            ..UiOptions::default()
        },
        super::Platform::MacOS,
    );
    cx.update_window(fixture.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("maintenance-modify").is_none());
        window.click("consent", cx);
        window.click("maintenance-uninstall", cx);
        window.render_frame(cx);
        assert_eq!(window.find("consent").checked(), Some(false));
        assert_eq!(window.find("start").label(), Some("卸载"));
        assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
        window.click("consent", cx);
        window.click("start", cx);
    })
    .unwrap();
    assert!(matches!(
        commands.try_recv().unwrap(),
        UiCommand::Start {
            operation: Some(Operation::Uninstall),
            selected_components: None,
            desktop_shortcut: false,
            start_menu_shortcut: false,
            ..
        }
    ));
}

#[gpui_kit::test]
fn mac_component_changes_require_new_consent_after_edits_and_mode_switches(
    cx: &mut TestAppContext,
) {
    for installed in [false, true] {
        let mut config = options(Operation::Repair);
        config.install_dir = "/test-home/Applications".into();
        config.components[1].installed = installed;
        config.components[1].selected = installed;
        let (fixture, commands, _snapshots, _responses) =
            super::operation_view_tests::connected_on(cx, config, super::Platform::MacOS);
        cx.simulate_window_resize(fixture.window.into(), size(px(800.), px(960.)));
        cx.update_window(fixture.window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.click("consent", cx);
            window.click("maintenance-modify", cx);
            window.render_frame(cx);
            assert_eq!(window.find("consent").checked(), Some(false));
            assert_eq!(window.find("component-tools").checked(), Some(installed));
            window.click("component-core", cx);
            window.render_frame(cx);
            assert_eq!(window.find("component-core").checked(), Some(true));
            window.click("consent", cx);
            window.render_frame(cx);
            window.click("start", cx);
            assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
            window.click("component-tools", cx);
            window.render_frame(cx);
            assert_eq!(window.find("consent").checked(), Some(false));
            window.click("start", cx);
            assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
            for mode in [
                "maintenance-uninstall",
                "maintenance-repair",
                "maintenance-modify",
            ] {
                window.click("consent", cx);
                window.render_frame(cx);
                assert_eq!(window.find("consent").checked(), Some(true));
                window.click(mode, cx);
                window.render_frame(cx);
                assert_eq!(window.find("consent").checked(), Some(false));
                window.click("start", cx);
                assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
            }
            assert_eq!(window.find("component-tools").checked(), Some(!installed));
            assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
            window.click("consent", cx);
            window.click("start", cx);
        })
        .unwrap();
        let expected = if installed {
            vec!["core"]
        } else {
            vec!["core", "tools"]
        };
        assert!(matches!(commands.try_recv().unwrap(), UiCommand::Start {
            operation: Some(Operation::Modify), selected_components: Some(ids),
            desktop_shortcut: false, start_menu_shortcut: false, ..
        } if ids == expected));
        assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
    }
}

#[gpui_kit::test]
fn mac_repair_and_recovery_confirm_the_operation_without_claiming_prior_findings(
    cx: &mut TestAppContext,
) {
    for (operation, chinese, english, action) in [
        (
            Operation::Repair,
            "我确认修复此应用",
            "I confirm this repair",
            "Repair",
        ),
        (
            Operation::Recover,
            "我确认恢复上次中断的操作",
            "I confirm recovery of the interrupted operation",
            "Recover",
        ),
    ] {
        let (fixture, commands, _snapshots, _responses) = super::operation_view_tests::connected_on(
            cx,
            UiOptions {
                install_dir: "/test-home/Applications".into(),
                allow_updates: true,
                ..options(operation)
            },
            super::Platform::MacOS,
        );
        cx.update_window(fixture.window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("consent").label(), Some(chinese));
            window.click("start", cx);
            assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
            if operation == Operation::Recover {
                for id in [
                    "maintenance-uninstall",
                    "maintenance-modify",
                    "check-updates",
                ] {
                    assert!(window.try_find(id).is_none());
                }
            }
            window.click("language", cx);
            window.render_frame(cx);
            assert_eq!(window.find("consent").label(), Some(english));
            assert_eq!(window.find("start").label(), Some(action));
            assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
            window.click("consent", cx);
            window.render_frame(cx);
            window.click("start", cx);
            window.render_frame(cx);
            assert!(window.try_find("start").is_none());
            assert!(window.try_find("cancel").is_none());
        })
        .unwrap();
        assert_eq!(
            commands.try_recv().unwrap(),
            UiCommand::Start {
                operation: Some(operation),
                selected_components: None,
                migration_confirmed: false,
                desktop_shortcut: false,
                start_menu_shortcut: false,
                install_dir: "/test-home/Applications".into(),
            }
        );
        assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
    }
}

fn options(operation: Operation) -> UiOptions {
    UiOptions {
        operation,
        allow_modify: true,
        components: vec![
            UiComponent {
                id: "core".into(),
                name: ("主程序".into(), "Application".into()),
                description: ("运行必需".into(), "Required to run".into()),
                size: 1024,
                required: true,
                selected: true,
                installed: true,
            },
            UiComponent {
                id: "tools".into(),
                name: ("工具".into(), "Tools".into()),
                description: ("可选工具".into(), "Optional tools".into()),
                size: 2048,
                required: false,
                selected: false,
                installed: false,
            },
        ],
        maintenance_bytes: 4096,
        ..UiOptions::default()
    }
}

#[gpui_kit::test]
fn component_labels_are_shared_until_selection_language_or_mode_changes(cx: &mut TestAppContext) {
    let (fixture, _commands, _snapshots, _responses) = connected(cx, options(Operation::Modify));
    let summary = fixture.update(cx, |view, _, _| view.component_size_summary());
    assert!(summary.contains("1.0 KiB"));
    cx.update_window(fixture.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .find("component-tools")
                .label()
                .unwrap()
                .contains("可选")
        );
    })
    .unwrap();
    fixture.update(cx, |view, _, cx| {
        assert_eq!(view.component_size_summary().as_ptr(), summary.as_ptr());
        view.set_component("tools", true, cx);
        assert!(view.component_size_summary().contains("3.0 KiB"));
    });
    cx.update_window(fixture.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .find("component-tools")
                .label()
                .unwrap()
                .contains("将添加")
        );
        window.click("language", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("component-tools").label(),
            Some("Tools，Optional tools，2.0 KiB，Will add")
        );
    })
    .unwrap();
    fixture.update(cx, |view, window, cx| {
        assert_eq!(
            view.component_size_summary().as_ref(),
            "Selected component files 3.0 KiB"
        );
        view.switch_maintenance(Operation::Repair, window, cx);
        assert!(view.component_labels.get().is_none());
    });
}

#[gpui_kit::test]
fn checkbox_selection_clears_confirmation_and_is_frozen_with_start(cx: &mut TestAppContext) {
    let (fixture, commands, _snapshots, _responses) = connected(cx, options(Operation::Install));
    fixture.update(cx, |view, _, _| view.accepted = true);
    cx.update_window(fixture.window.into(), |_, window, cx| {
        window.click("component-tools", cx);
        window.render_frame(cx);
        // The kit deliberately retains the previous focus on pointer clicks.
        // Enter the checkbox through the real tab map before testing Space.
        for _ in 0..12 {
            if window.find("component-tools").focused() == Some(true) {
                break;
            }
            window.focus_next(cx);
            window.render_frame(cx);
        }
        assert_eq!(window.find("component-tools").focused(), Some(true));
        window.press("space", cx);
        window.dispatch_event(
            KeyUpEvent {
                keystroke: Keystroke::parse("space").unwrap(),
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
        assert_eq!(window.find("component-tools").checked(), Some(false));
        window.press("space", cx);
        window.dispatch_event(
            KeyUpEvent {
                keystroke: Keystroke::parse("space").unwrap(),
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
        assert_eq!(window.find("component-tools").checked(), Some(true));
        assert_eq!(window.find("component-tools").focused(), Some(true));
    })
    .unwrap();
    fixture.update(cx, |view, _, cx| {
        assert!(!view.accepted);
        assert_eq!(
            view.selected_components(),
            Some(vec!["core".into(), "tools".into()])
        );
        assert!(view.component_size_summary().contains("3.0 KiB"));
        view.set_component("core", false, cx);
        assert!(view.options.components[0].selected);
        view.start(cx);
        assert_eq!(view.phase(), UiPhase::Ready);
    });
    assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
    cx.update_window(fixture.window.into(), |_, window, cx| {
        window.click("consent", cx);
        window.click("start", cx);
    })
    .unwrap();
    assert!(matches!(commands.try_recv().unwrap(), UiCommand::Start {
        selected_components: Some(ids), operation: Some(Operation::Install), ..
    } if ids == ["core", "tools"]));
    fixture.update(cx, |view, window, cx| {
        view.set_component("tools", false, cx);
        view.switch_maintenance(Operation::Modify, window, cx);
        assert!(view.options.components[1].selected);
        assert_eq!(view.options.operation, Operation::Install);
    });
}

#[gpui_kit::test]
fn maintenance_switch_preserves_choices_and_modify_rejects_noop(cx: &mut TestAppContext) {
    let (fixture, commands, _snapshots, _responses) = connected(cx, options(Operation::Repair));
    cx.update_window(fixture.window.into(), |_, window, cx| {
        assert!(window.try_find("component-tools").is_none());
        window.click("maintenance-modify", cx);
        window.render_frame(cx);
        assert_eq!(window.find("start").label(), Some("无需更改"));
        assert!(window.try_find("desktop").is_none());
    })
    .unwrap();
    fixture.update(cx, |view, _, cx| {
        view.accepted = true;
        view.start(cx);
        assert_eq!(view.phase(), UiPhase::Ready);
    });
    assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
    cx.update_window(fixture.window.into(), |_, window, cx| {
        window.click("component-tools", cx);
        window.click("maintenance-repair", cx);
        window.click("maintenance-modify", cx);
        window.click("language", cx);
    })
    .unwrap();
    fixture.update(cx, |view, _, cx| {
        assert!(!view.accepted);
        assert!(view.options.components[1].selected);
        assert_eq!(view.title(), "Change installed components");
        view.accepted = true;
        view.start(cx);
    });
    assert!(matches!(commands.try_recv().unwrap(), UiCommand::Start {
        operation: Some(Operation::Modify), selected_components: Some(ids),
        desktop_shortcut: false, start_menu_shortcut: false, ..
    } if ids == ["core", "tools"]));
}

#[gpui_kit::test]
fn all_users_maintenance_preserves_scope_and_scrolls_to_components_in_small_window(
    cx: &mut TestAppContext,
) {
    let (fixture, commands, _snapshots, _responses) = connected(
        cx,
        UiOptions {
            install_scope: avelin_core::InstallScope::AllUsers,
            install_dir: r"C:\Program Files\AvelinMachineGuiAcceptance".into(),
            ..options(Operation::Repair)
        },
    );
    cx.simulate_window_resize(fixture.window.into(), size(px(680.), px(540.)));
    cx.update_window(fixture.window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("maintenance-modify", cx);
        window.click("language", cx);
        window.render_frame(cx);
        assert!(window.find("close").visible());
        window.scroll("content", ScrollDelta::Pixels(point(px(0.), px(-260.))), cx);
        let component = window.find("component-tools");
        let viewport = window.find("content").bounds();
        assert!(component.visible());
        assert!(component.bounds().center().y >= viewport.origin.y);
        assert!(component.bounds().center().y < viewport.origin.y + viewport.size.height);
        window.click("component-tools", cx);
        assert_eq!(window.find("component-tools").checked(), Some(true));
        assert!(window.find("close").visible());
    })
    .unwrap();
    fixture.update(cx, |view, _, cx| {
        assert_eq!(
            view.options.install_scope,
            avelin_core::InstallScope::AllUsers
        );
        assert_eq!(view.options.components.len(), 2);
        assert_eq!(view.options.operation, Operation::Modify);
        assert_eq!(view.footer_status(), "All users · Installation maintenance");
        assert!(view.content_scroll.offset().y < px(0.));
        assert!(view.may_close(cx));
        assert!(!view.shows_launch());
    });
    cx.update_window(fixture.window.into(), |_, window, cx| {
        window.scroll("content", ScrollDelta::Pixels(point(px(0.), px(1000.))), cx);
        window.click("maintenance-repair", cx);
        window.click("maintenance-modify", cx);
    })
    .unwrap();
    fixture.update(cx, |view, _, cx| {
        assert!(view.options.components[1].selected);
        assert_eq!(view.content_scroll.offset(), point(px(0.), px(0.)));
        assert_eq!(view.footer_status(), "All users · Installation maintenance");
        assert!(view.may_close(cx));
    });
    assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
}

#[gpui_kit::test]
fn migration_needs_separate_consent_and_a_new_choice_invalidates_it(cx: &mut TestAppContext) {
    let (fixture, commands, _snapshots, _responses) = connected(
        cx,
        UiOptions {
            migration_confirmation_required: true,
            migration_details: vec![(
                "旧文件已映射到工具组件".into(),
                "Existing files map to Tools".into(),
            )],
            ..options(Operation::Modify)
        },
    );
    fixture.update(cx, |view, _, cx| {
        view.set_component("tools", true, cx);
        view.accepted = true;
        view.start(cx);
        assert_eq!(view.phase(), UiPhase::Ready);
    });
    assert_eq!(commands.try_recv(), Err(TryRecvError::Empty));
    cx.update_window(fixture.window.into(), |_, window, cx| {
        window.click("migration-consent", cx);
        window.click("consent", cx);
    })
    .unwrap();
    fixture.update(cx, |view, _, cx| {
        assert!(view.start_enabled());
        view.set_component("tools", false, cx);
        assert!(!view.migration_confirmed);
        assert!(!view.accepted);
        view.set_component("tools", true, cx);
    });
    cx.update_window(fixture.window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("migration-consent", cx);
        window.click("consent", cx);
        window.click("start", cx);
    })
    .unwrap();
    assert!(matches!(
        commands.try_recv().unwrap(),
        UiCommand::Start {
            migration_confirmed: true,
            ..
        }
    ));
}

#[gpui_kit::test]
fn core_only_and_recovery_hide_component_controls(cx: &mut TestAppContext) {
    for operation in [Operation::Install, Operation::Repair, Operation::Recover] {
        let mut opts = options(operation);
        if operation != Operation::Recover {
            opts.components.truncate(1);
        }
        let (fixture, _commands, _snapshots, _responses) = connected(cx, opts);
        cx.update_window(fixture.window.into(), |_, window, _| {
            assert!(window.try_find("components").is_none());
            assert!(window.try_find("maintenance-modify").is_none());
        })
        .unwrap();
        fixture.update(cx, |view, _, cx| {
            view.set_component("tools", true, cx);
            assert!(!view.has_component_choices());
        });
    }
}

#[gpui_kit::test]
fn upgrade_explains_removed_components_without_extra_migration_consent(cx: &mut TestAppContext) {
    let (fixture, _commands, _snapshots, _responses) = connected(
        cx,
        UiOptions {
            previous_version: Some("1.0.0".into()),
            app_version: "2.0.0".into(),
            migration_details: vec![(
                "原组件已从新包移除".into(),
                "An installed component was removed from this package".into(),
            )],
            ..options(Operation::Upgrade)
        },
    );
    cx.update_window(fixture.window.into(), |_, window, _| {
        assert!(window.try_find("component-migration").is_some());
        assert!(window.try_find("migration-consent").is_none());
    })
    .unwrap();
    fixture.update(cx, |view, _, _| {
        view.accepted = true;
        assert!(view.start_enabled());
    });
}
