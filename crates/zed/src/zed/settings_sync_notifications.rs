use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use fs::Fs;
use gpui::{
    Action as _, App, AppContext as _, Context, DismissEvent, Entity, Global, Task, Window,
};
use settings_sync::{Conflict, PauseReason, SettingsSyncEngine, SettingsSyncEvent, SyncActivity};
use ui::{Label, prelude::*};
use workspace::notifications::{
    NotificationId, dismiss_app_notification, show_app_notification,
    simple_message_notification::MessageNotification,
};

use super::migrate::enqueue_settings_migration;
use super::settings_sync_ui::{
    self, SettingsSyncDecisionNotification, format_conflict, show_operation_failure,
};

static NEXT_CONFLICT_BATCH_ID: AtomicUsize = AtomicUsize::new(1);

#[derive(Default)]
struct ActiveConflictsNotificationTracker {
    shown_id: Option<NotificationId>,
    active: Option<ActiveConflictsNotification>,
}

impl Global for ActiveConflictsNotificationTracker {}

fn try_tracker_mut(cx: &mut App) -> Option<&mut ActiveConflictsNotificationTracker> {
    cx.has_global::<ActiveConflictsNotificationTracker>()
        .then(|| cx.global_mut::<ActiveConflictsNotificationTracker>())
}

pub fn init(cx: &mut App) {
    let Some(engine) = settings_sync::engine(cx) else {
        return;
    };
    settings_sync_ui::init(cx);
    if let Some(previous_id) = try_tracker_mut(cx).and_then(|tracker| {
        tracker.active = None;
        tracker.shown_id.take()
    }) {
        dismiss_app_notification(&previous_id, cx);
    }
    cx.set_global(ActiveConflictsNotificationTracker::default());
    cx.observe(&engine, |engine, cx| {
        let (notifications, current_conflicts) = {
            let engine = engine.read(cx);
            (
                [
                    (
                        engine.pending_decision().is_none(),
                        NotificationId::unique::<SettingsSyncDecisionNotification>(),
                    ),
                    (
                        engine.activity(cx) != SyncActivity::Off,
                        NotificationId::unique::<SettingsSyncErasedNotification>(),
                    ),
                    (
                        engine.status().last_error.is_none() || engine.paused(),
                        NotificationId::unique::<SettingsSyncFailedNotification>(),
                    ),
                    (
                        !engine.update_required_notified(),
                        NotificationId::unique::<SettingsSyncUpdateRequiredNotification>(),
                    ),
                    (
                        !engine.migration_required_notified(),
                        NotificationId::unique::<SettingsSyncMigrationRequiredNotification>(),
                    ),
                    (
                        !engine.paused(),
                        NotificationId::unique::<SettingsSyncPausedNotification>(),
                    ),
                ],
                engine.recent_conflicts().map(|batch| {
                    (
                        batch.account_id,
                        batch.group_id.clone(),
                        batch
                            .conflicts
                            .iter()
                            .map(|conflict| conflict.path.to_string())
                            .collect::<Vec<_>>(),
                    )
                }),
            )
        };
        for (cause_is_gone, notification_id) in notifications {
            if cause_is_gone {
                dismiss_app_notification(&notification_id, cx);
            }
        }
        match current_conflicts {
            None => {
                if let Some(notification_id) = try_tracker_mut(cx).and_then(|tracker| {
                    tracker.active = None;
                    tracker.shown_id.take()
                }) {
                    dismiss_app_notification(&notification_id, cx);
                }
            }
            Some((account_id, group_id, paths)) => {
                let needs_refresh = cx
                    .try_global::<ActiveConflictsNotificationTracker>()
                    .and_then(|tracker| tracker.active.as_ref())
                    .is_some_and(|active| {
                        active.account_id != account_id
                            || active.group_id != group_id
                            || active.paths != paths
                    });
                if needs_refresh {
                    show_conflicts_notification(&engine, cx);
                }
            }
        }
    })
    .detach();
    cx.subscribe(&engine, move |engine, event, cx| match event {
        SettingsSyncEvent::ConflictsResolved => {
            show_conflicts_notification(&engine, cx);
        }
        SettingsSyncEvent::SyncFailed => {
            show_app_notification(
                NotificationId::unique::<SettingsSyncFailedNotification>(),
                cx,
                |cx| {
                    cx.new(|cx| {
                        MessageNotification::new_from_builder(cx, |_, cx| {
                            let error = settings_sync::engine(cx)
                                .and_then(|engine| engine.read(cx).status().last_error.clone())
                                .unwrap_or_default();
                            let text = format!("Settings sync failed: {error}");
                            div()
                                .debug_selector(|| text.clone())
                                .child(Label::new(text))
                                .into_any_element()
                        })
                        .show_suppress_button(false)
                        .primary_message("Retry")
                        .primary_on_click(|_, cx| {
                            if let Some(engine) = settings_sync::engine(cx) {
                                engine.update(cx, |engine, cx| engine.retry(cx));
                            }
                        })
                        .secondary_message("Open Status")
                        .secondary_on_click(|window, cx| {
                            window.dispatch_action(settings_sync_ui::OpenStatus.boxed_clone(), cx);
                        })
                    })
                },
            );
        }
        SettingsSyncEvent::Paused(reason) => {
            let reason = *reason;
            show_app_notification(
                NotificationId::unique::<SettingsSyncPausedNotification>(),
                cx,
                move |cx| {
                    cx.new(|cx| match reason {
                        PauseReason::UnverifiableApply => {
                            let text = "Settings sync is paused: synced changes could not be applied safely \
                                        to settings.json, for example because it has duplicate \
                                        keys. Fix the file to resume.";
                            MessageNotification::new_from_builder(cx, move |_, _| {
                                div()
                                    .debug_selector(move || String::from(text))
                                    .child(Label::new(text))
                                    .into_any_element()
                            })
                            .show_suppress_button(false)
                            .primary_message("Open Settings")
                            .primary_on_click(|window, cx| {
                                window.dispatch_action(
                                    zed_actions::OpenSettingsFile.boxed_clone(),
                                    cx,
                                );
                            })
                        }
                        PauseReason::RepeatedConflicts => {
                            let text = "Settings sync is paused after repeated remote changes. \
                                        Retry when ready.";
                            MessageNotification::new_from_builder(cx, move |_, _| {
                                div()
                                    .debug_selector(move || String::from(text))
                                    .child(Label::new(text))
                                    .into_any_element()
                            })
                            .show_suppress_button(false)
                            .primary_message("Retry")
                            .primary_on_click(|_, cx| {
                                if let Some(engine) = settings_sync::engine(cx) {
                                    engine.update(cx, |engine, cx| engine.retry(cx));
                                }
                            })
                            .secondary_message("Open Status")
                            .secondary_on_click(|window, cx| {
                                window.dispatch_action(
                                    settings_sync_ui::OpenStatus.boxed_clone(),
                                    cx,
                                );
                            })
                        }
                    })
                },
            );
        }
        SettingsSyncEvent::UpdateRequired => {
            show_app_notification(
                NotificationId::unique::<SettingsSyncUpdateRequiredNotification>(),
                cx,
                move |cx| {
                    cx.new(|cx| {
                        MessageNotification::new(
                            "Settings sync stopped: a newer version of Zed saved the synced \
                             settings. Update Zed to keep syncing.",
                            cx,
                        )
                        .show_suppress_button(false)
                        .primary_message("Check for Updates")
                        .primary_on_click(|window, cx| {
                            window.dispatch_action(auto_update::Check.boxed_clone(), cx);
                        })
                    })
                },
            );
        }
        SettingsSyncEvent::MigrationRequired => {
            show_app_notification(
                NotificationId::unique::<SettingsSyncMigrationRequiredNotification>(),
                cx,
                move |cx| {
                    cx.new(|cx| {
                        MessageNotification::new(
                            "Settings sync stopped: settings.json uses deprecated settings. \
                             Update it to keep syncing; a backup is saved first.",
                            cx,
                        )
                        .show_suppress_button(false)
                        .primary_message("Backup and Update")
                        .primary_on_click(|_, cx| migrate_settings_file(cx))
                        .secondary_message("Open Settings")
                        .secondary_on_click(|window, cx| {
                            window.dispatch_action(zed_actions::OpenSettingsFile.boxed_clone(), cx);
                        })
                    })
                },
            );
        }
        SettingsSyncEvent::DecisionRequired => {
            settings_sync_ui::open_decision_modal(engine, cx.active_window(), cx);
        }
        SettingsSyncEvent::Erased => {
            show_app_notification(
                NotificationId::unique::<SettingsSyncErasedNotification>(),
                cx,
                move |cx| {
                    cx.new(|cx| {
                        MessageNotification::new(
                            "Cloud copy erased; settings sync is now off on this device",
                            cx,
                        )
                        .show_suppress_button(false)
                    })
                },
            );
        }
    })
    .detach();
}

pub(super) struct SettingsSyncPausedNotification;
pub(super) struct SettingsSyncErasedNotification;
pub(super) struct SettingsSyncConflictsNotification;
pub(super) struct SettingsSyncFailedNotification;
pub(super) struct SettingsSyncMigrationRequiredNotification;
pub(super) struct SettingsSyncUpdateRequiredNotification;

#[cfg(test)]
pub(super) fn dismiss_all_conflicts_notifications(cx: &mut App) {
    let next_id = NEXT_CONFLICT_BATCH_ID.load(Ordering::Relaxed);
    for batch_id in 1..next_id {
        dismiss_app_notification(
            &NotificationId::composite::<SettingsSyncConflictsNotification>(batch_id),
            cx,
        );
    }
}

pub(super) fn migrate_settings_file(cx: &mut App) {
    let migration = enqueue_settings_migration(<dyn Fs>::global(cx), cx);
    let task = cx.spawn(async move |cx| {
        let result = migration.await;
        if result.is_err() {
            cx.update(|cx| {
                if let Some(engine) = settings_sync::engine(cx) {
                    engine.update(cx, |engine, cx| engine.retry(cx));
                }
            });
        }
        result
    });
    detach_and_show_failure(task, cx);
}

struct ActiveConflictsNotification {
    id: NotificationId,
    account_id: u32,
    group_id: String,
    paths: Vec<String>,
    live_instances: usize,
}

fn show_conflicts_notification(engine: &Entity<SettingsSyncEngine>, cx: &mut App) {
    let Some(batch) = engine.read(cx).recent_conflicts() else {
        return;
    };
    let message = conflicts_message(&batch.conflicts);
    let single_conflict = batch.conflicts.len() == 1;
    let paths = batch
        .conflicts
        .iter()
        .map(|conflict| conflict.path.clone())
        .collect::<Vec<_>>();
    let active_paths = paths.iter().map(ToString::to_string).collect::<Vec<_>>();
    let account_id = batch.account_id;
    let group_id = batch.group_id.clone();
    let engine = engine.downgrade();
    let batch_id = NEXT_CONFLICT_BATCH_ID.fetch_add(1, Ordering::Relaxed);
    let notification_id = NotificationId::composite::<SettingsSyncConflictsNotification>(batch_id);
    if let Some(previous_id) = try_tracker_mut(cx).and_then(|tracker| {
        tracker.active = Some(ActiveConflictsNotification {
            id: notification_id.clone(),
            account_id,
            group_id,
            paths: active_paths,
            live_instances: 0,
        });
        tracker.shown_id.replace(notification_id.clone())
    }) {
        dismiss_app_notification(&previous_id, cx);
    }
    show_app_notification(notification_id.clone(), cx, move |cx| {
        let paths = paths.clone();
        let engine = engine.clone();
        let message = message.clone();
        let notification_id = notification_id.clone();
        if let Some(tracker) = try_tracker_mut(cx)
            && let Some(active) = tracker.active.as_mut()
            && active.id == notification_id
        {
            active.live_instances += 1;
        }
        let notification = cx.new(|cx| {
            cx.on_release({
                let notification_id = notification_id.clone();
                move |_, cx| {
                    if let Some(tracker) = try_tracker_mut(cx)
                        && let Some(active) = tracker.active.as_mut()
                        && active.id == notification_id
                    {
                        active.live_instances = active.live_instances.saturating_sub(1);
                        if active.live_instances == 0 {
                            tracker.active = None;
                        }
                    }
                }
            })
            .detach();
            let notification = MessageNotification::new_from_builder(cx, {
                let message = message.clone();
                move |_, _| {
                    let message = message.clone();
                    div()
                        .debug_selector({
                            let message = message.clone();
                            move || message
                        })
                        .child(Label::new(message))
                        .into_any_element()
                }
            })
            .show_suppress_button(false);
            let use_mine = move |_: &mut Window, cx: &mut Context<MessageNotification>| {
                if let Some(engine) = engine.upgrade() {
                    let task = engine.update(cx, |engine, cx| engine.revert_conflicts(&paths, cx));
                    detach_and_show_failure(task, cx);
                }
            };
            if single_conflict {
                notification
                    .primary_message("Use Mine")
                    .primary_on_click(use_mine)
            } else {
                notification
                    .primary_message("Review")
                    .primary_on_click(|window, cx| {
                        window.dispatch_action(settings_sync_ui::OpenStatus.boxed_clone(), cx);
                    })
                    .secondary_message("Use Mine for All")
                    .secondary_on_click(use_mine)
            }
        });
        cx.subscribe(&notification, move |_, _, _: &DismissEvent, cx| {
            if let Some(tracker) = try_tracker_mut(cx) {
                if tracker
                    .active
                    .as_ref()
                    .is_some_and(|active| active.id == notification_id)
                {
                    tracker.active = None;
                }
                if tracker.shown_id.as_ref() == Some(&notification_id) {
                    tracker.shown_id = None;
                }
            }
        })
        .detach();
        notification
    });
}

fn conflicts_message(conflicts: &[Conflict]) -> String {
    let [conflict] = conflicts else {
        let count = conflicts.len();
        return format!("Settings sync kept the cloud values for {count} conflicting settings");
    };
    let path = &conflict.path;
    let summary = format_conflict(conflict);
    format!("Settings sync conflict at {path}: {summary}")
}

fn detach_and_show_failure(task: Task<Result<()>>, cx: &mut App) {
    cx.spawn(async move |cx| {
        if let Err(error) = task.await {
            cx.update(|cx| show_operation_failure(&error, cx));
        }
    })
    .detach();
}
