use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use buffer_diff::BufferDiff;
use cloud_api_client::{
    SyncedSettingsErasureScope, SyncedSettingsGroupTarget, SyncedSettingsHost, Timestamp,
    UpdateSyncedSettingsHostBody,
};
use editor::{Editor, MultiBuffer};
use feature_flags::{FeatureFlagAppExt as _, FeatureFlagViewExt as _, SettingsSyncFeatureFlag};
use fs::Fs;
use gpui::{
    Anchor, AnyWindowHandle, AsyncApp, Bounds, DismissEvent, Element, ElementId, Entity,
    EventEmitter, FocusHandle, Focusable, GlobalElementId, InspectorElementId, LayoutId,
    PromptLevel, ScrollHandle, Stateful, Subscription, Task, WeakEntity, actions, point,
};
use settings::SettingsStore;
use settings_sync::{
    Conflict, FirstSyncChoice, FirstSyncFullDiff, PathMap, PauseReason, PendingDecision,
    SettingsSyncEngine, SyncActivity, SyncOp, SyncedSettingsHistory, SyncedSettingsHosts,
    set_sync_enabled,
};
use time::{OffsetDateTime, UtcOffset};
use time_format::TimestampFormat;
use ui::{
    ContextMenu, ModalFooter, ModalHeader, PopoverMenu, PopoverMenuHandle, Section, SectionHeader,
    Tooltip, prelude::*, utils::capitalize,
};
use workspace::notifications::{
    NotificationId, dismiss_app_notification, show_app_notification,
    simple_message_notification::MessageNotification,
};
use workspace::{
    AppState, DismissDecision, ModalView, MultiWorkspace, MultiWorkspaceEvent, Workspace,
    with_active_or_new_workspace,
};

const MAX_VALUE_CHARS: usize = 80;
const MAX_MOVE_TARGET_LABEL_CHARS: usize = 64;
const MAX_CHANGE_LINES: usize = 200;
const PRIVACY_POLICY_URL: &str = "https://zed.dev/privacy-policy";
const CONSENT_SYSTEM_ID_DISCLOSURE: &str = "Zed identifies this device by its existing per-machine system ID, the same ID used for telemetry and client-ban enforcement.";

actions!(settings_sync, [OpenStatus]);

pub(super) struct SettingsSyncDecisionNotification;

pub(super) fn init(cx: &mut App) {
    cx.on_action(|_: &OpenStatus, cx| {
        with_active_or_new_workspace(cx, |_, window, cx| {
            cx.defer_in(window, SettingsSyncStatusModal::toggle);
        });
    });
}

pub(super) fn open_decision_modal(
    engine: Entity<SettingsSyncEngine>,
    window: Option<AnyWindowHandle>,
    cx: &mut App,
) {
    let Some(window) = window.and_then(|window| window.downcast::<MultiWorkspace>()) else {
        show_decision_notification(engine.downgrade(), cx);
        return;
    };
    cx.defer(move |cx| {
        let shown = window.update(cx, {
            let engine = engine.clone();
            |multi_workspace, window, cx| {
                multi_workspace
                    .workspace()
                    .clone()
                    .update(cx, |workspace, cx| {
                        show_decision_modal(workspace, engine, window, cx);
                    });
            }
        });
        if shown.is_err() {
            show_decision_notification(engine.downgrade(), cx);
        }
    });
}

pub(super) fn format_conflict(conflict: &Conflict) -> String {
    let kept = match &conflict.remote {
        Some(value) => format!("kept {}", format_sync_value(value)),
        None => String::from("removed"),
    };
    let changed_by = conflict
        .changed_by
        .as_ref()
        .map(|host| format!(" (changed on {host})"))
        .unwrap_or_default();
    let yours = match &conflict.local {
        Some(value) => format!("yours was {}", format_sync_value(value)),
        None => String::from("you had it unset"),
    };
    format!("{kept}{changed_by}; {yours}")
}

pub(super) fn show_operation_failure(error: &anyhow::Error, cx: &mut App) {
    log::error!("settings sync: {error:#}");
    let message = format!("Settings sync: {error:#}");
    show_app_notification(
        NotificationId::unique::<SettingsSyncOperationFailedNotification>(),
        cx,
        move |cx| {
            let message = message.clone();
            cx.new(|cx| {
                MessageNotification::new(message.clone(), cx)
                    .show_suppress_button(false)
                    .copy_text(message)
            })
        },
    );
}

struct SettingsSyncOperationFailedNotification;

fn format_sync_value(value: &serde_json::Value) -> String {
    util::truncate_and_trailoff(&value.to_string(), MAX_VALUE_CHARS)
}

fn format_conflict_detail_value(value: Option<&serde_json::Value>) -> String {
    match value {
        Some(value) => serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()),
        None => String::from("Removed"),
    }
}

fn show_decision_notification(engine: WeakEntity<SettingsSyncEngine>, cx: &mut App) {
    show_app_notification(
        NotificationId::unique::<SettingsSyncDecisionNotification>(),
        cx,
        move |cx| {
            let engine = engine.clone();
            cx.new(|cx| {
                MessageNotification::new("Settings sync is waiting for your choice", cx)
                    .show_suppress_button(false)
                    .primary_message("Review")
                    .primary_on_click(move |window, cx| {
                        if let Some(engine) = engine.upgrade() {
                            open_decision_modal(engine, Some(window.window_handle()), cx);
                        }
                    })
            })
        },
    );
}

fn show_decision_modal(
    workspace: &mut Workspace,
    engine: Entity<SettingsSyncEngine>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if engine.read(cx).pending_decision().is_none()
        || workspace
            .active_modal::<SettingsSyncDecisionModal>(cx)
            .is_some()
    {
        return;
    }
    let status_modal = workspace.active_modal::<SettingsSyncStatusModal>(cx);
    if workspace.has_active_modal(window, cx) && status_modal.is_none() {
        show_decision_notification(engine.downgrade(), cx);
        return;
    }
    if let Some(error) = status_modal.and_then(|modal| modal.read(cx).operation_error.clone()) {
        show_operation_failure(&anyhow::Error::msg(error), cx);
    }
    dismiss_app_notification(
        &NotificationId::unique::<SettingsSyncDecisionNotification>(),
        cx,
    );
    workspace.toggle_modal(window, cx, |window, cx| {
        SettingsSyncDecisionModal::new(engine, window, cx)
    });
}

fn watch_exclusions<M: 'static>(
    cx: &mut Context<M>,
    exclusions: impl Fn(&mut M) -> &mut Vec<String> + 'static,
) -> (Vec<String>, Subscription) {
    let subscription = cx.observe_global::<SettingsStore>(move |modal, cx| {
        *exclusions(modal) = settings_sync::effective_exclusions(cx);
        cx.notify();
    });
    (settings_sync::effective_exclusions(cx), subscription)
}

fn dismiss_when_workspace_is_hidden<M: EventEmitter<DismissEvent>>(
    window: &Window,
    cx: &mut Context<M>,
) -> Option<Subscription> {
    let multi_workspace = window.root::<MultiWorkspace>().flatten()?;
    Some(cx.subscribe(&multi_workspace, |_, _, event, cx| {
        if let MultiWorkspaceEvent::ActiveWorkspaceChanged { .. } = event {
            cx.emit(DismissEvent);
        }
    }))
}

fn finish_operation<M: 'static>(
    modal: &WeakEntity<M>,
    error: Option<anyhow::Error>,
    cx: &mut AsyncApp,
    show_in_modal: impl FnOnce(&mut M, Option<SharedString>, &mut Context<M>),
) {
    let message = error
        .as_ref()
        .map(|error| SharedString::from(capitalize(&format!("{error:#}"))));
    let shown_in_modal = modal
        .update(cx, |modal, cx| show_in_modal(modal, message, cx))
        .is_ok();
    if let Some(error) = error {
        if shown_in_modal {
            log::error!("settings sync: {error:#}");
        } else {
            cx.update(|cx| show_operation_failure(&error, cx));
        }
    }
}

fn hosts_by_group(hosts: &[SyncedSettingsHost]) -> BTreeMap<&str, Vec<&SyncedSettingsHost>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for host in hosts {
        groups.entry(host.group_id.as_str()).or_default().push(host);
    }
    groups
}

fn group_label(hosts: &[&SyncedSettingsHost]) -> String {
    hosts
        .iter()
        .map(|host| host.label.as_str())
        .collect::<Vec<_>>()
        .join(" + ")
}

fn format_change(op: &SyncOp, previous: &PathMap) -> SharedString {
    SharedString::from(match op {
        SyncOp::Set { path, value } => {
            let value = format_sync_value(value);
            match previous.get(path).map(format_sync_value) {
                Some(previous_value) => format!("change {path}: {previous_value} → {value}"),
                None => format!("add {path} = {value}"),
            }
        }
        SyncOp::Delete { path } => {
            let previous_value = previous.get(path).map(format_sync_value);
            format!("remove {path} (was {})", previous_value.unwrap_or_default())
        }
    })
}

fn format_changes(ops: &[SyncOp], previous: &PathMap) -> Vec<SharedString> {
    ops.iter()
        .take(MAX_CHANGE_LINES)
        .map(|op| format_change(op, previous))
        .chain(hidden_lines(ops.len()))
        .collect()
}

fn hidden_lines(lines: usize) -> Option<SharedString> {
    let hidden = lines
        .checked_sub(MAX_CHANGE_LINES)
        .filter(|hidden| *hidden > 0)?;
    Some(SharedString::from(format!("and {hidden} more")))
}

fn format_timestamp(timestamp: OffsetDateTime) -> String {
    time_format::format_localized_timestamp(
        timestamp,
        OffsetDateTime::now_utc(),
        UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC),
        TimestampFormat::EnhancedAbsolute,
    )
}

fn format_cloud_timestamp(timestamp: &Timestamp) -> String {
    OffsetDateTime::from_unix_timestamp(timestamp.0.timestamp())
        .map(format_timestamp)
        .unwrap_or_else(|_| timestamp.0.to_rfc3339())
}

fn format_last_synced(last_synced_at: Option<&Timestamp>) -> String {
    match last_synced_at {
        Some(time) => format!("last synced {}", format_cloud_timestamp(time)),
        None => String::from("never synced"),
    }
}

fn muted_label(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small).color(Color::Muted)
}

fn modal_shell(id: &'static str, width: Rems, window: &Window, cx: &App) -> Stateful<Div> {
    let margin = window.client_inset().unwrap_or_default() * 2. + px(20.);
    let viewport = window.viewport_size();
    let rem_size = window.rem_size();
    let max_width = (viewport.width - margin).max(px(0.));
    let max_height = (viewport.height - margin - rems(5.).to_pixels(rem_size)).max(px(0.));
    v_flex()
        .id(id)
        .tab_group()
        .elevation_3(cx)
        .w(width.to_pixels(rem_size).min(max_width))
        .max_h(max_height)
        .overflow_y_scroll()
        .debug_selector(|| String::from(id))
}

fn modal_body(id: &'static str, scroll_handle: &ScrollHandle, cx: &App) -> Stateful<Div> {
    v_flex()
        .id(id)
        .w_full()
        .min_h(rems(4.))
        .gap(DynamicSpacing::Base08.rems(cx))
        .overflow_y_scroll()
        .track_scroll(scroll_handle)
}

#[derive(Clone)]
struct ModalFocusScroll {
    scroll_handle: ScrollHandle,
    pending_focus: Rc<RefCell<Option<FocusHandle>>>,
}

impl ModalFocusScroll {
    fn new(scroll_handle: ScrollHandle) -> Self {
        Self {
            scroll_handle,
            pending_focus: Rc::new(RefCell::new(None)),
        }
    }

    fn request_reveal(&self, focused: Option<FocusHandle>) {
        *self.pending_focus.borrow_mut() = focused;
    }

    fn track(&self, child: impl IntoElement) -> RevealOnFocus {
        RevealOnFocus {
            child: child.into_any_element(),
            scroll: self.clone(),
        }
    }

    fn reveal_if_pending(
        &self,
        focused: &FocusHandle,
        bounds: Bounds<Pixels>,
        window: &mut Window,
    ) {
        if self.pending_focus.borrow().as_ref() != Some(focused) {
            return;
        }
        self.pending_focus.borrow_mut().take();
        let viewport = self.scroll_handle.bounds();
        if viewport.size.height <= px(0.) {
            return;
        }
        let current_offset = self.scroll_handle.offset();
        let max_offset = self.scroll_handle.max_offset();
        let target_y = if bounds.size.height > viewport.size.height || bounds.top() < viewport.top()
        {
            current_offset.y + (viewport.top() - bounds.top())
        } else if bounds.bottom() > viewport.bottom() {
            current_offset.y + (viewport.bottom() - bounds.bottom())
        } else {
            current_offset.y
        };
        let min_y = (-max_offset.y).min(px(0.));
        let clamped_y = target_y.clamp(min_y, px(0.));
        if clamped_y != current_offset.y {
            self.scroll_handle
                .set_offset(point(current_offset.x, clamped_y));
            window.refresh();
        }
    }
}

struct RevealOnFocus {
    child: AnyElement,
    scroll: ModalFocusScroll,
}

impl Element for RevealOnFocus {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        if let Some(focused) = self.child.prepaint(window, cx) {
            self.scroll.reveal_if_pending(&focused, bounds, window);
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

fn focus_next_in_modal(
    root: &FocusHandle,
    focus_scroll: &ModalFocusScroll,
    window: &mut Window,
    cx: &mut App,
) {
    window.focus_next(cx);
    if !root.contains_focused(window, cx) {
        window.focus(root, cx);
        window.focus_next(cx);
        if !root.contains_focused(window, cx) {
            window.focus(root, cx);
        }
    }
    focus_scroll.request_reveal(window.focused(cx));
}

fn focus_prev_in_modal(
    root: &FocusHandle,
    end_sentinel: &FocusHandle,
    focus_scroll: &ModalFocusScroll,
    window: &mut Window,
    cx: &mut App,
) {
    if !root.is_focused(window) {
        window.focus_prev(cx);
        if root.contains_focused(window, cx)
            && !root.is_focused(window)
            && !end_sentinel.is_focused(window)
        {
            focus_scroll.request_reveal(window.focused(cx));
            return;
        }
    }
    window.focus(end_sentinel, cx);
    window.focus_prev(cx);
    if !root.contains_focused(window, cx)
        || root.is_focused(window)
        || end_sentinel.is_focused(window)
    {
        window.focus(root, cx);
    }
    focus_scroll.request_reveal(window.focused(cx));
}

fn render_errors(errors: impl IntoIterator<Item = SharedString>, cx: &App) -> Option<Div> {
    let errors = errors
        .into_iter()
        .map(|error| Label::new(error).size(LabelSize::Small).color(Color::Error))
        .collect::<Vec<_>>();
    (!errors.is_empty()).then(|| {
        v_flex()
            .px(DynamicSpacing::Base12.rems(cx))
            .pb(DynamicSpacing::Base08.rems(cx))
            .debug_selector(|| String::from("settings-sync-errors"))
            .children(errors)
    })
}

fn unavailable_text(loading: bool) -> &'static str {
    if loading {
        "Loading…"
    } else {
        "Not available"
    }
}

fn render_changes(title: &'static str, changes: &[SharedString], cx: &App) -> impl IntoElement {
    v_flex()
        .gap_0p5()
        .child(muted_label(title))
        .when(changes.is_empty(), |container| {
            container.child(Label::new("No changes").size(LabelSize::Small))
        })
        .children(changes.iter().map(|change| {
            Label::new(change.clone())
                .size(LabelSize::Small)
                .buffer_font(cx)
        }))
}

fn render_property(name: &'static str, value: impl Into<SharedString>) -> Div {
    h_flex()
        .gap_2()
        .items_start()
        .child(div().w(rems(9.)).flex_none().child(muted_label(name)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Label::new(value).size(LabelSize::Small)),
        )
}

fn render_exclusions(exclusions: &[String]) -> impl IntoElement {
    v_flex()
        .gap_1()
        .debug_selector(|| String::from("settings-sync-exclusions"))
        .child(render_property("Excluded settings", exclusions.join("\n")))
        .child(muted_label(
            "Built-in exclusions also apply inside platform, release channel, and profile override scopes.",
        ))
}

struct FirstSyncOption {
    choice: FirstSyncChoice,
    local_changes: Vec<SharedString>,
    remote_changes: Vec<SharedString>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffSide {
    Local,
    Remote,
}

struct InspectedFirstSyncDiff {
    choice: FirstSyncChoice,
    side: DiffSide,
    full_diff: FirstSyncFullDiff,
    editor: Entity<Editor>,
    _diff_task: Task<()>,
}

fn first_sync_choice_tab_label(choice: FirstSyncChoice) -> &'static str {
    match choice {
        FirstSyncChoice::Merge => "Merge",
        FirstSyncChoice::ReplaceLocal => "Keep Cloud",
        FirstSyncChoice::ReplaceRemote => "Keep Local",
    }
}

fn first_sync_choice_copy(
    choice: FirstSyncChoice,
    empty_group: bool,
) -> (&'static str, &'static str) {
    match choice {
        FirstSyncChoice::ReplaceRemote if empty_group => (
            "Upload This Device's Settings",
            "Start this sync group with this device's settings.",
        ),
        FirstSyncChoice::Merge => (
            "Merge",
            "Keep settings from both; where both set a different value, \
             the cloud value wins.",
        ),
        FirstSyncChoice::ReplaceLocal => (
            "Replace This Device's Settings",
            "Use the cloud copy on this device. Excluded settings stay as they are.",
        ),
        FirstSyncChoice::ReplaceRemote => (
            "Replace Cloud Copy",
            "Upload this device's settings, replacing what your other devices sync.",
        ),
    }
}

fn diff_texts(full_diff: &FirstSyncFullDiff, side: DiffSide) -> (&str, &str) {
    match side {
        DiffSide::Local => (&full_diff.local_before, &full_diff.local_after),
        DiffSide::Remote => (&full_diff.remote_before, &full_diff.remote_after),
    }
}

fn build_diff_editor(
    before: &str,
    after: &str,
    window: &mut Window,
    cx: &mut Context<SettingsSyncDecisionModal>,
) -> (Entity<Editor>, Task<()>) {
    let languages = AppState::try_global(cx).map(|app_state| app_state.languages.clone());
    let before_buffer = cx.new(|cx| {
        let mut buffer = language::Buffer::local(before.to_owned(), cx);
        buffer.set_capability(language::Capability::ReadOnly, cx);
        if let Some(languages) = &languages {
            buffer.set_language_registry(languages.clone());
        }
        buffer
    });
    let after_buffer = cx.new(|cx| {
        let mut buffer = language::Buffer::local(after.to_owned(), cx);
        buffer.set_capability(language::Capability::ReadOnly, cx);
        if let Some(languages) = &languages {
            buffer.set_language_registry(languages.clone());
        }
        buffer
    });
    let json_language = languages
        .as_ref()
        .map(|languages| languages.language_for_name("JSON"));
    let after_text_snapshot = after_buffer.read(cx).text_snapshot();
    let diff = cx.new(|cx| {
        BufferDiff::new_with_base_text_buffer(&after_text_snapshot, before_buffer.clone(), cx)
    });
    let multibuffer = cx.new(|cx| {
        let mut multibuffer = MultiBuffer::without_headers(language::Capability::ReadOnly);
        let end = after_buffer.read(cx).max_point();
        multibuffer.set_excerpts_for_buffer(
            after_buffer.clone(),
            [language::Point::zero()..end],
            0,
            cx,
        );
        multibuffer.add_diff(diff.clone(), cx);
        multibuffer.set_all_diff_hunks_expanded(cx);
        multibuffer
    });
    let editor = cx.new(|cx| {
        let mut editor = Editor::for_multibuffer(multibuffer, None, window, cx);
        editor.set_read_only(true);
        editor.set_input_enabled(false);
        editor.set_use_modal_editing(false);
        editor.hide_minimap_by_default(window, cx);
        editor.set_show_edit_predictions(Some(false), window, cx);
        editor
    });
    let base_snapshot = before_buffer.read(cx).snapshot();
    let base_text = Arc::<str>::from(base_snapshot.text());
    let diff_update = diff.read(cx).update_diff(
        after_text_snapshot,
        &base_snapshot,
        Some(base_text.clone()),
        cx,
    );
    let diff_task = cx.spawn(async move |modal, cx| {
        let update = diff_update.await;
        diff.update(cx, |diff, cx| {
            diff.set_snapshot(update, cx);
        });
        modal.update(cx, |_, cx| cx.notify()).ok();
        if let Some(json_language) = json_language
            && let Ok(language) = json_language.await
        {
            before_buffer.update(cx, |buffer, cx| {
                buffer.set_language(Some(language.clone()), cx);
            });
            after_buffer.update(cx, |buffer, cx| {
                buffer.set_language(Some(language), cx);
            });
            let base_snapshot = before_buffer.read_with(cx, |buffer, _| buffer.snapshot());
            let after_text_snapshot =
                after_buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
            let diff_update = diff.read_with(cx, |diff, cx| {
                diff.update_diff(after_text_snapshot, &base_snapshot, Some(base_text), cx)
            });
            let update = diff_update.await;
            diff.update(cx, |diff, cx| {
                diff.set_snapshot(update, cx);
            });
            modal.update(cx, |_, cx| cx.notify()).ok();
        }
    });
    (editor, diff_task)
}

struct SettingsSyncDecisionModal {
    engine: Entity<SettingsSyncEngine>,
    decision: Option<PendingDecision>,
    first_sync_options: Vec<FirstSyncOption>,
    selected_first_sync_choice: Option<FirstSyncChoice>,
    inspected_diff: Option<InspectedFirstSyncDiff>,
    exclusions: Vec<String>,
    host_label: String,
    focus_handle: FocusHandle,
    end_focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    focus_scroll: ModalFocusScroll,
    error: Option<SharedString>,
    turn_off_failed: bool,
    operation_in_flight: bool,
    accepting_consent: bool,
    dismissing_for_hidden_workspace: bool,
    _engine_subscription: Subscription,
    _settings_subscription: Subscription,
    _workspace_subscription: Option<Subscription>,
}

impl SettingsSyncDecisionModal {
    fn new(
        engine: Entity<SettingsSyncEngine>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let engine_subscription = cx.observe_in(&engine, window, |modal, engine, window, cx| {
            if engine.read(cx).pending_decision().is_none() {
                cx.emit(DismissEvent);
            } else {
                modal.refresh(window, cx);
                cx.notify();
            }
        });
        let (exclusions, settings_subscription) =
            watch_exclusions(cx, |modal: &mut Self| &mut modal.exclusions);
        cx.on_release(|modal, cx| {
            if modal.engine.read(cx).pending_decision().is_some() {
                show_decision_notification(modal.engine.downgrade(), cx);
            }
        })
        .detach();
        let scroll_handle = ScrollHandle::new();
        let focus_scroll = ModalFocusScroll::new(scroll_handle.clone());
        let workspace_subscription =
            window
                .root::<MultiWorkspace>()
                .flatten()
                .map(|multi_workspace| {
                    cx.subscribe(&multi_workspace, |modal, _, event, cx| {
                        if let MultiWorkspaceEvent::ActiveWorkspaceChanged { .. } = event {
                            modal.dismissing_for_hidden_workspace = true;
                            cx.emit(DismissEvent);
                        }
                    })
                });
        let mut modal = Self {
            engine,
            decision: None,
            first_sync_options: Vec::new(),
            selected_first_sync_choice: None,
            inspected_diff: None,
            exclusions,
            host_label: settings_sync::default_host_label(),
            focus_handle: cx.focus_handle(),
            end_focus_handle: cx.focus_handle().tab_index(0).tab_stop(false),
            scroll_handle,
            focus_scroll,
            error: None,
            turn_off_failed: false,
            operation_in_flight: false,
            accepting_consent: false,
            dismissing_for_hidden_workspace: false,
            _engine_subscription: engine_subscription,
            _settings_subscription: settings_subscription,
            _workspace_subscription: workspace_subscription,
        };
        modal.refresh(window, cx);
        modal
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let decision = self.engine.read(cx).pending_decision();
        if decision == self.decision.as_ref() {
            return;
        }
        let had_decision = self.decision.is_some();
        let decision_variant_changed = match (&self.decision, decision) {
            (Some(previous), Some(current)) => {
                mem::discriminant(previous) != mem::discriminant(current)
            }
            (previous, current) => previous.is_some() != current.is_some(),
        };
        if decision_variant_changed {
            self.error = None;
            self.turn_off_failed = false;
        }
        let had_inspected_diff = self.inspected_diff.take().is_some();
        let decision = decision.cloned();
        self.first_sync_options = match &decision {
            Some(PendingDecision::FirstSync(preview)) => preview
                .choices()
                .into_iter()
                .map(|choice| {
                    let (local_changes, remote_changes) = preview.changes(choice);
                    FirstSyncOption {
                        choice,
                        local_changes: format_changes(&local_changes, &preview.local),
                        remote_changes: format_changes(&remote_changes, &preview.remote),
                    }
                })
                .collect(),
            _ => Vec::new(),
        };
        self.selected_first_sync_choice = self
            .selected_first_sync_choice
            .filter(|selected| {
                self.first_sync_options
                    .iter()
                    .any(|option| option.choice == *selected)
            })
            .or_else(|| self.first_sync_options.first().map(|option| option.choice));
        self.decision = decision;
        if had_decision || had_inspected_diff {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    fn cancel(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.inspected_diff.is_some() {
            self.close_full_diff(window, cx);
        } else if matches!(self.decision, Some(PendingDecision::Consent { .. }))
            && !self.turn_off_failed
        {
            if !self.operation_in_flight {
                self.turn_off(cx);
            }
        } else {
            cx.emit(DismissEvent);
        }
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        focus_next_in_modal(&self.focus_handle, &self.focus_scroll, window, cx);
        cx.notify();
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        focus_prev_in_modal(
            &self.focus_handle,
            &self.end_focus_handle,
            &self.focus_scroll,
            window,
            cx,
        );
        cx.notify();
    }

    fn inspect_full_diff(
        &mut self,
        choice: FirstSyncChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(PendingDecision::FirstSync(preview)) = &self.decision else {
            return;
        };
        let full_diff = preview.full_diff(choice);
        let side = if full_diff.local_before == full_diff.local_after
            && full_diff.remote_before != full_diff.remote_after
        {
            DiffSide::Remote
        } else {
            DiffSide::Local
        };
        let (before, after) = diff_texts(&full_diff, side);
        let (editor, diff_task) = build_diff_editor(before, after, window, cx);
        self.inspected_diff = Some(InspectedFirstSyncDiff {
            choice,
            side,
            full_diff,
            editor,
            _diff_task: diff_task,
        });
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn set_diff_side(&mut self, side: DiffSide, window: &mut Window, cx: &mut Context<Self>) {
        let Some((before, after)) = self.inspected_diff.as_ref().and_then(|inspected| {
            if inspected.side == side {
                return None;
            }
            let (before, after) = diff_texts(&inspected.full_diff, side);
            Some((before.to_owned(), after.to_owned()))
        }) else {
            return;
        };
        let (editor, diff_task) = build_diff_editor(&before, &after, window, cx);
        if let Some(inspected) = &mut self.inspected_diff {
            inspected.side = side;
            inspected.editor = editor;
            inspected._diff_task = diff_task;
        }
        cx.notify();
    }

    fn close_full_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inspected_diff.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    fn turn_off(&mut self, cx: &mut Context<Self>) {
        if self.operation_in_flight {
            return;
        }
        let task = set_sync_enabled(false, <dyn Fs>::global(cx), cx);
        self.track_operation(task, true, cx);
    }

    fn accept_consent(&mut self, cx: &mut Context<Self>) {
        if self.operation_in_flight {
            return;
        }
        let Some(PendingDecision::Consent { account_id }) = self.decision else {
            return;
        };
        let task = self
            .engine
            .update(cx, |engine, cx| engine.accept_consent(account_id, cx));
        self.accepting_consent = true;
        self.track_operation(task, false, cx);
    }

    fn join_group(&mut self, target: SyncedSettingsGroupTarget, cx: &mut Context<Self>) {
        if self.operation_in_flight || self.engine.read(cx).membership_change_in_flight() {
            return;
        }
        let Some(PendingDecision::JoinGroup { account_id, .. }) = self.decision else {
            return;
        };
        let label = self.host_label.clone();
        let task = self.engine.update(cx, |engine, cx| {
            engine.join_group(account_id, target, label, None, cx)
        });
        self.track_operation(task, false, cx);
    }

    fn select_first_sync_choice(&mut self, choice: FirstSyncChoice, cx: &mut Context<Self>) {
        if self.selected_first_sync_choice != Some(choice)
            && self
                .first_sync_options
                .iter()
                .any(|option| option.choice == choice)
        {
            self.selected_first_sync_choice = Some(choice);
            cx.notify();
        }
    }

    fn choose_first_sync(&mut self, choice: FirstSyncChoice, cx: &mut Context<Self>) {
        if self.operation_in_flight {
            return;
        }
        let Some(PendingDecision::FirstSync(preview)) = self.decision.clone() else {
            return;
        };
        self.engine.update(cx, |engine, cx| {
            engine.choose_first_sync(preview, choice, cx)
        });
    }

    fn track_operation<T: 'static>(
        &mut self,
        task: Task<Result<T>>,
        is_turn_off: bool,
        cx: &mut Context<Self>,
    ) {
        self.operation_in_flight = true;
        self.error = None;
        self.turn_off_failed = false;
        cx.spawn(async move |modal, cx| {
            let error = task.await.err();
            finish_operation(&modal, error, cx, move |modal, error, cx| {
                modal.operation_in_flight = false;
                modal.accepting_consent = false;
                modal.turn_off_failed = is_turn_off && error.is_some();
                modal.error = error;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn render_consent(&self, cx: &mut Context<Self>) -> (ModalHeader, Section, AnyElement) {
        let header = ModalHeader::new()
            .headline("Enable Settings Sync")
            .show_dismiss_button(true);
        let asked_again = self
            .engine
            .read(cx)
            .state()
            .is_some_and(|state| !state.consented && state.group_id.is_some());
        let section = Section::new()
            .when(asked_again, |section| {
                section.child(Label::new(
                    "Settings sync asks again because the cloud copy was erased, \
                     or this device was moved to another sync group.",
                ))
            })
            .child(Label::new(
                "Settings sync uploads your settings.json, minus excluded settings, to Zed Cloud, \
                 where it is stored under your Zed account and synced to the other devices in \
                 this device's sync group.",
            ))
            .child(Label::new(
                "Your settings may contain values you consider sensitive, such as server \
                 addresses, file paths, or tokens. Add their JSON pointers, such as \
                 \"/lsp/rust-analyzer/initialization_options\", to settings_sync.exclude to \
                 keep them on this device.",
            ))
            .child(Label::new(
                "Secrets stored in your system keychain are never synced.",
            ))
            .child(
                div()
                    .debug_selector(|| String::from(CONSENT_SYSTEM_ID_DISCLOSURE))
                    .child(Label::new(CONSENT_SYSTEM_ID_DISCLOSURE)),
            )
            .child(
                h_flex().child(
                    self.focus_scroll.track(
                        Button::new("settings-sync-privacy-policy", "Privacy Policy")
                            .style(ButtonStyle::Subtle)
                            .tab_index(0isize)
                            .end_icon(
                                Icon::new(IconName::ArrowUpRight)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .on_click(|_, _, cx| cx.open_url(PRIVACY_POLICY_URL)),
                    ),
                ),
            )
            .child(render_exclusions(&self.exclusions));
        let buttons = h_flex()
            .gap_2()
            .child(
                Button::new("settings-sync-consent-cancel", "Cancel")
                    .style(ButtonStyle::Filled)
                    .tab_index(0isize)
                    .disabled(self.operation_in_flight)
                    .on_click(cx.listener(|modal, _, _, cx| modal.turn_off(cx))),
            )
            .child(
                Button::new("settings-sync-consent-enable", "Enable Settings Sync")
                    .style(ButtonStyle::Filled)
                    .tab_index(0isize)
                    .loading(self.accepting_consent)
                    .disabled(self.operation_in_flight)
                    .on_click(cx.listener(|modal, _, _, cx| modal.accept_consent(cx))),
            )
            .into_any_element();
        (header, section, buttons)
    }

    fn render_join_group(
        &self,
        hosts: &[SyncedSettingsHost],
        cx: &mut Context<Self>,
    ) -> (ModalHeader, Section, AnyElement) {
        let groups = hosts_by_group(hosts)
            .into_iter()
            .map(|(group_id, group_hosts)| {
                let last_synced_at = group_hosts
                    .iter()
                    .filter_map(|host| host.last_synced_at)
                    .max_by_key(|time| time.0);
                (group_id, group_label(&group_hosts), last_synced_at)
            })
            .collect::<Vec<_>>();
        let description = if groups.is_empty() {
            "No other device of your account syncs settings yet. \
             Start a sync group for this device."
        } else {
            "Settings sync already runs on other devices of your account. \
             Choose which devices this one syncs with."
        };
        let join_disabled =
            self.operation_in_flight || self.engine.read(cx).membership_change_in_flight();
        let header = ModalHeader::new()
            .headline("Choose a Sync Group")
            .show_dismiss_button(true);
        let this_label = &self.host_label;
        let mut section = Section::new()
            .child(Label::new(description).color(Color::Muted))
            .child(muted_label(format!(
                "Your other devices will list this device as \"{this_label}\". \
                 You can rename it later in the settings sync status."
            )));
        for (index, (group_id, labels, last_synced_at)) in groups.iter().enumerate() {
            let same_labels = groups
                .iter()
                .filter(|(_, other_labels, _)| other_labels == labels)
                .count();
            let text = if same_labels == 1 {
                format!("Sync with {labels}")
            } else {
                let position = groups
                    .iter()
                    .take(index)
                    .filter(|(_, other_labels, _)| other_labels == labels)
                    .count()
                    + 1;
                let last_synced = format_last_synced(last_synced_at.as_ref());
                format!("Sync with group {position} of {same_labels}, {last_synced}: {labels}")
            };
            let text = SharedString::from(text);
            let group_id = group_id.to_string();
            section = section.child(
                self.focus_scroll.track(
                    Button::new(("settings-sync-join-group", index), text.clone())
                        .style(ButtonStyle::Outlined)
                        .full_width()
                        .truncate(true)
                        .tab_index(0isize)
                        .tooltip(Tooltip::text(text))
                        .disabled(join_disabled)
                        .on_click(cx.listener(move |modal, _, _, cx| {
                            modal.join_group(
                                SyncedSettingsGroupTarget::Existing {
                                    group_id: group_id.clone(),
                                },
                                cx,
                            );
                        })),
                ),
            );
        }
        section = section.child(
            self.focus_scroll.track(
                Button::new("settings-sync-new-group", "Start a New Sync Group")
                    .style(ButtonStyle::Outlined)
                    .full_width()
                    .tab_index(0isize)
                    .disabled(join_disabled)
                    .on_click(cx.listener(|modal, _, _, cx| {
                        modal.join_group(SyncedSettingsGroupTarget::New, cx);
                    })),
            ),
        );
        (header, section, self.render_turn_off(cx))
    }

    fn render_first_sync(&self, cx: &mut Context<Self>) -> (ModalHeader, Section, AnyElement) {
        let empty_group = matches!(
            &self.decision,
            Some(PendingDecision::FirstSync(preview)) if preview.remote_version.is_none()
        );
        let (headline, description) = if empty_group {
            (
                "Upload Your Settings",
                "This sync group has no cloud copy yet. \
                 Nothing is uploaded until you review and confirm what this device uploads.",
            )
        } else {
            (
                "Combine Your Settings",
                "Both this device and Zed Cloud have settings. \
                 Nothing changes until you choose how to combine them.",
            )
        };
        let header = ModalHeader::new()
            .headline(headline)
            .show_dismiss_button(true);
        let selected_option = self
            .selected_first_sync_choice
            .and_then(|choice| {
                self.first_sync_options
                    .iter()
                    .find(|option| option.choice == choice)
            })
            .or_else(|| self.first_sync_options.first());
        let mut section = Section::new().child(Label::new(description).color(Color::Muted));
        if self.first_sync_options.len() > 1 {
            let selected_choice = selected_option.map(|option| option.choice);
            let choice_buttons = self
                .first_sync_options
                .iter()
                .enumerate()
                .map(|(index, option)| {
                    let choice = option.choice;
                    let is_selected = selected_choice == Some(choice);
                    self.focus_scroll.track(
                        Button::new(
                            ("settings-sync-first-sync-choice", index),
                            first_sync_choice_tab_label(choice),
                        )
                        .style(if is_selected {
                            ButtonStyle::Filled
                        } else {
                            ButtonStyle::Outlined
                        })
                        .tab_index(0isize)
                        .disabled(self.operation_in_flight)
                        .on_click(cx.listener(move |modal, _, _, cx| {
                            modal.select_first_sync_choice(choice, cx);
                        })),
                    )
                })
                .collect::<Vec<_>>();
            section = section.child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .debug_selector(|| String::from("settings-sync-first-sync-choices"))
                    .children(choice_buttons),
            );
        }
        if let Some(option) = selected_option {
            let (title, description) = first_sync_choice_copy(option.choice, empty_group);
            let choice = option.choice;
            section =
                section.child(
                    v_flex()
                        .gap_1()
                        .p_2()
                        .rounded_sm()
                        .border_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(
                            h_flex()
                                .justify_between()
                                .flex_wrap()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .debug_selector(|| {
                                            String::from("settings-sync-first-sync-title")
                                        })
                                        .child(Label::new(title)),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .flex_wrap()
                                        .debug_selector(|| {
                                            String::from("settings-sync-first-sync-actions")
                                        })
                                        .child(
                                            self.focus_scroll.track(
                                                Button::new(
                                                    "settings-sync-inspect-diff",
                                                    "Inspect Full Diff",
                                                )
                                                .style(ButtonStyle::Outlined)
                                                .tab_index(0isize)
                                                .disabled(self.operation_in_flight)
                                                .on_click(cx.listener(
                                                    move |modal, _, window, cx| {
                                                        modal.inspect_full_diff(choice, window, cx);
                                                    },
                                                )),
                                            ),
                                        )
                                        .child(
                                            self.focus_scroll.track(
                                                Button::new(
                                                    "settings-sync-first-sync-choose",
                                                    "Choose",
                                                )
                                                .style(ButtonStyle::Filled)
                                                .tab_index(0isize)
                                                .disabled(self.operation_in_flight)
                                                .on_click(cx.listener(move |modal, _, _, cx| {
                                                    modal.choose_first_sync(choice, cx);
                                                })),
                                            ),
                                        ),
                                ),
                        )
                        .child(muted_label(description))
                        .child(render_changes(
                            "Changes to this device's settings.json:",
                            &option.local_changes,
                            cx,
                        ))
                        .child(render_changes(
                            "Changes to the cloud copy:",
                            &option.remote_changes,
                            cx,
                        )),
                );
        }
        (header, section, self.render_turn_off(cx))
    }

    fn render_inspected_diff(
        &self,
        inspected: &InspectedFirstSyncDiff,
        empty_group: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> (ModalHeader, Section, AnyElement) {
        let (title, description) = first_sync_choice_copy(inspected.choice, empty_group);
        let choice = inspected.choice;
        let header = ModalHeader::new()
            .headline(title)
            .show_dismiss_button(false);
        let rem_size = window.rem_size();
        let max_editor_height = rems(28.).to_pixels(rem_size);
        let min_editor_height = px(120.).min(max_editor_height);
        let editor_height = (window.viewport_size().height - rems(16.).to_pixels(rem_size))
            .clamp(min_editor_height, max_editor_height);
        let (before, after) = diff_texts(&inspected.full_diff, inspected.side);
        let unchanged = before == after;
        let editor_focus_handle = inspected
            .editor
            .focus_handle(cx)
            .tab_index(0)
            .tab_stop(true);
        let section = Section::new()
            .child(muted_label(description))
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        self.focus_scroll.track(
                            Button::new("settings-sync-diff-back", "Back")
                                .style(ButtonStyle::Outlined)
                                .tab_index(0isize)
                                .on_click(cx.listener(|modal, _, window, cx| {
                                    modal.close_full_diff(window, cx)
                                })),
                        ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                self.focus_scroll.track(
                                    Button::new(
                                        "settings-sync-diff-side-local",
                                        "This Device (synced settings)",
                                    )
                                    .style(if inspected.side == DiffSide::Local {
                                        ButtonStyle::Filled
                                    } else {
                                        ButtonStyle::Outlined
                                    })
                                    .tab_index(0isize)
                                    .on_click(cx.listener(
                                        |modal, _, window, cx| {
                                            modal.set_diff_side(DiffSide::Local, window, cx)
                                        },
                                    )),
                                ),
                            )
                            .child(
                                self.focus_scroll.track(
                                    Button::new("settings-sync-diff-side-remote", "Cloud Copy")
                                        .style(if inspected.side == DiffSide::Remote {
                                            ButtonStyle::Filled
                                        } else {
                                            ButtonStyle::Outlined
                                        })
                                        .tab_index(0isize)
                                        .on_click(cx.listener(|modal, _, window, cx| {
                                            modal.set_diff_side(DiffSide::Remote, window, cx)
                                        })),
                                ),
                            ),
                    ),
            )
            .when(unchanged, |section| {
                section.child(
                    div()
                        .debug_selector(|| String::from("settings-sync-first-sync-diff-unchanged"))
                        .child(muted_label("No changes on this side.")),
                )
            })
            .child(
                self.focus_scroll.track(
                    div()
                        .w_full()
                        .h(editor_height)
                        .rounded_sm()
                        .border_1()
                        .border_color(cx.theme().colors().border_variant)
                        .overflow_hidden()
                        .track_focus(&editor_focus_handle)
                        .focus(|style| style.border_color(cx.theme().colors().border_focused))
                        .capture_action(cx.listener(
                            |modal, _: &editor::actions::Tab, window, cx| {
                                focus_next_in_modal(
                                    &modal.focus_handle,
                                    &modal.focus_scroll,
                                    window,
                                    cx,
                                );
                                cx.stop_propagation();
                                cx.notify();
                            },
                        ))
                        .capture_action(cx.listener(
                            |modal, _: &editor::actions::Backtab, window, cx| {
                                focus_prev_in_modal(
                                    &modal.focus_handle,
                                    &modal.end_focus_handle,
                                    &modal.focus_scroll,
                                    window,
                                    cx,
                                );
                                cx.stop_propagation();
                                cx.notify();
                            },
                        ))
                        .capture_action(cx.listener(
                            |modal, _: &editor::actions::Cancel, window, cx| {
                                modal.close_full_diff(window, cx);
                                cx.stop_propagation();
                            },
                        ))
                        .debug_selector(|| String::from("settings-sync-first-sync-diff-editor"))
                        .child(inspected.editor.clone()),
                ),
            );
        let end_slot = h_flex()
            .gap_2()
            .child(self.render_turn_off(cx))
            .child(
                Button::new("settings-sync-diff-choose", "Choose")
                    .style(ButtonStyle::Filled)
                    .tab_index(0isize)
                    .disabled(self.operation_in_flight)
                    .on_click(cx.listener(move |modal, _, _, cx| {
                        modal.choose_first_sync(choice, cx);
                    })),
            )
            .into_any_element();
        (header, section, end_slot)
    }

    fn render_turn_off(&self, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .gap_2()
            .when(self.operation_in_flight, |footer| {
                footer.child(muted_label("Working…"))
            })
            .child(
                Button::new("settings-sync-turn-off", "Turn Off Settings Sync")
                    .style(ButtonStyle::Outlined)
                    .tab_index(0isize)
                    .disabled(self.operation_in_flight)
                    .on_click(cx.listener(|modal, _, _, cx| modal.turn_off(cx))),
            )
            .into_any_element()
    }
}

impl EventEmitter<DismissEvent> for SettingsSyncDecisionModal {}

impl Focusable for SettingsSyncDecisionModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for SettingsSyncDecisionModal {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DismissDecision {
        if self.dismissing_for_hidden_workspace || self.turn_off_failed {
            return DismissDecision::Dismiss(true);
        }
        if matches!(self.decision, Some(PendingDecision::Consent { .. }))
            && matches!(
                self.engine.read(cx).pending_decision(),
                Some(PendingDecision::Consent { .. })
            )
        {
            if !self.operation_in_flight {
                self.turn_off(cx);
            }
            return DismissDecision::Pending;
        }
        DismissDecision::Dismiss(true)
    }
}

impl Render for SettingsSyncDecisionModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let empty_group = matches!(
            &self.decision,
            Some(PendingDecision::FirstSync(preview)) if preview.remote_version.is_none()
        );
        let (header, section, end_slot) = match (&self.decision, &self.inspected_diff) {
            (Some(PendingDecision::Consent { .. }) | None, _) => self.render_consent(cx),
            (Some(PendingDecision::JoinGroup { hosts, .. }), _) => {
                self.render_join_group(hosts, cx)
            }
            (Some(PendingDecision::FirstSync(_)), Some(inspected)) => {
                self.render_inspected_diff(inspected, empty_group, window, cx)
            }
            (Some(PendingDecision::FirstSync(_)), None) => self.render_first_sync(cx),
        };
        let width = if matches!(
            (&self.decision, &self.inspected_diff),
            (Some(PendingDecision::FirstSync(_)), Some(_))
        ) {
            rems(56.)
        } else {
            rems(36.)
        };
        modal_shell("settings-sync-decision-modal", width, window, cx)
            .key_context("SettingsSyncDecisionModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .child(header)
            .child(
                modal_body("settings-sync-decision-body", &self.scroll_handle, cx).child(section),
            )
            .children(render_errors(self.error.clone(), cx))
            .child(ModalFooter::new().end_slot(end_slot))
            .child(div().size_0().track_focus(&self.end_focus_handle))
    }
}

struct Confirmation {
    message: String,
    detail: String,
    confirm: &'static str,
}

type StartOperation<T> =
    Box<dyn FnOnce(&mut SettingsSyncEngine, &mut Context<SettingsSyncEngine>) -> Task<Result<T>>>;

enum OperationStarter<T> {
    Immediate(StartOperation<T>),
    AfterHostCheck(
        Box<
            dyn FnOnce(
                &SettingsSyncStatusModal,
                &SyncedSettingsHosts,
                &App,
            ) -> Result<StartOperation<T>>,
        >,
    ),
}

fn engine_can_restore_history(engine: &SettingsSyncEngine, cx: &App) -> bool {
    let activity = engine.activity(cx);
    (activity == SyncActivity::On || activity == SyncActivity::Failing)
        && !engine.update_required_notified()
}

#[derive(Clone)]
struct MoveTarget {
    group: SyncedSettingsGroupTarget,
    label: String,
    question: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HostsLoadedFor {
    account_id: Option<u32>,
    group_id: Option<String>,
    hosts_revision: u64,
}

impl HostsLoadedFor {
    fn current(engine: &Entity<SettingsSyncEngine>, cx: &App) -> Self {
        let engine = engine.read(cx);
        Self {
            account_id: engine.account_id(),
            group_id: engine.state().and_then(|state| state.group_id.clone()),
            hosts_revision: engine.hosts_revision(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HistoryLoadedFor {
    account_id: Option<u32>,
    group_id: Option<String>,
    server_version: Option<u64>,
    hosts_revision: u64,
    feature_enabled: bool,
}

impl HistoryLoadedFor {
    fn current(engine: &Entity<SettingsSyncEngine>, cx: &App) -> Self {
        let engine = engine.read(cx);
        Self {
            account_id: engine.account_id(),
            group_id: engine.state().and_then(|state| state.group_id.clone()),
            server_version: engine
                .state()
                .and_then(|state| state.base.as_ref())
                .map(|base| base.server_version),
            hosts_revision: engine.hosts_revision(),
            feature_enabled: cx.has_flag::<SettingsSyncFeatureFlag>(),
        }
    }
}

struct SettingsSyncStatusModal {
    engine: Entity<SettingsSyncEngine>,
    focus_handle: FocusHandle,
    end_focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    focus_scroll: ModalFocusScroll,
    label_editor: Entity<Editor>,
    move_device_menu_handle: PopoverMenuHandle<ContextMenu>,
    hosts: Option<SyncedSettingsHosts>,
    history: Option<SyncedSettingsHistory>,
    observed_account_id: Option<u32>,
    exclusions: Vec<String>,
    show_all_conflicts: bool,
    expanded_conflicts: BTreeSet<String>,
    hosts_loaded_for: Option<HostsLoadedFor>,
    history_loaded_for: Option<HistoryLoadedFor>,
    hosts_failed_for: Option<HostsLoadedFor>,
    history_failed_for: Option<HistoryLoadedFor>,
    hosts_load_error: Option<SharedString>,
    history_load_error: Option<SharedString>,
    operation_error: Option<SharedString>,
    last_websocket_connected: bool,
    hosts_loading: bool,
    history_loading: bool,
    operation_in_flight: bool,
    hosts_load_task: Task<()>,
    history_load_task: Task<()>,
    _engine_subscription: Subscription,
    _flag_subscription: Subscription,
    _settings_subscription: Subscription,
    _workspace_subscription: Option<Subscription>,
}

impl SettingsSyncStatusModal {
    fn toggle(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        let Some(engine) = settings_sync::engine(cx) else {
            return;
        };
        workspace.toggle_modal(window, cx, |window, cx| Self::new(engine, window, cx));
    }

    fn new(
        engine: Entity<SettingsSyncEngine>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let label_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Name for this device", window, cx);
            editor
        });
        let engine_subscription = cx.observe_in(&engine, window, |modal, _, window, cx| {
            modal.sync_conflict_ui_state(cx);
            modal.reload_if_needed(window, cx);
            cx.notify();
        });
        let flag_subscription =
            cx.observe_flag::<SettingsSyncFeatureFlag, _>(window, |_, modal, window, cx| {
                modal.reload_if_needed(window, cx);
                cx.notify();
            });
        let (exclusions, settings_subscription) =
            watch_exclusions(cx, |modal: &mut Self| &mut modal.exclusions);
        engine.update(cx, |engine, cx| engine.ensure_state_loaded(cx));
        let (observed_account_id, last_websocket_connected) = {
            let engine = engine.read(cx);
            (engine.account_id(), engine.is_websocket_connected())
        };
        let scroll_handle = ScrollHandle::new();
        let focus_scroll = ModalFocusScroll::new(scroll_handle.clone());
        let mut modal = Self {
            engine,
            focus_handle: cx.focus_handle(),
            end_focus_handle: cx.focus_handle().tab_index(0).tab_stop(false),
            scroll_handle,
            focus_scroll,
            label_editor,
            move_device_menu_handle: PopoverMenuHandle::default(),
            hosts: None,
            history: None,
            observed_account_id,
            exclusions,
            show_all_conflicts: false,
            expanded_conflicts: BTreeSet::new(),
            hosts_loaded_for: None,
            history_loaded_for: None,
            hosts_failed_for: None,
            history_failed_for: None,
            hosts_load_error: None,
            history_load_error: None,
            operation_error: None,
            last_websocket_connected,
            hosts_loading: false,
            history_loading: false,
            operation_in_flight: false,
            hosts_load_task: Task::ready(()),
            history_load_task: Task::ready(()),
            _engine_subscription: engine_subscription,
            _flag_subscription: flag_subscription,
            _settings_subscription: settings_subscription,
            _workspace_subscription: dismiss_when_workspace_is_hidden(window, cx),
        };
        modal.reload(window, cx);
        modal
    }

    fn sync_account(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let current_account_id = self.engine.read(cx).account_id();
        if current_account_id == self.observed_account_id {
            return false;
        }
        self.observed_account_id = current_account_id;
        self.hosts = None;
        self.history = None;
        self.hosts_loaded_for = None;
        self.history_loaded_for = None;
        self.hosts_failed_for = None;
        self.history_failed_for = None;
        self.hosts_load_error = None;
        self.history_load_error = None;
        self.hosts_loading = false;
        self.history_loading = false;
        self.hosts_load_task = Task::ready(());
        self.history_load_task = Task::ready(());
        self.move_device_menu_handle.hide(cx);
        self.label_editor.update(cx, |editor, cx| {
            if !editor.text(cx).is_empty() {
                editor.set_text(String::new(), window, cx);
            }
        });
        true
    }

    fn reload_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_account(window, cx);
        let websocket_connected = self.engine.read(cx).is_websocket_connected();
        let websocket_reconnected = !self.last_websocket_connected && websocket_connected;
        self.last_websocket_connected = websocket_connected;
        if websocket_reconnected {
            self.hosts_failed_for = None;
            self.history_failed_for = None;
        }
        if self.operation_in_flight {
            return;
        }
        let hosts_target = HostsLoadedFor::current(&self.engine, cx);
        if (hosts_target.account_id.is_none() || !self.hosts_loading)
            && self.hosts_loaded_for.as_ref() != Some(&hosts_target)
            && self.hosts_failed_for.as_ref() != Some(&hosts_target)
        {
            self.reload_hosts(window, cx);
        }
        let history_target = HistoryLoadedFor::current(&self.engine, cx);
        if ((!history_target.feature_enabled || history_target.account_id.is_none())
            || !self.history_loading)
            && self.history_loaded_for.as_ref() != Some(&history_target)
            && self.history_failed_for.as_ref() != Some(&history_target)
        {
            self.reload_history(window, cx);
        }
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_account(window, cx);
        self.reload_hosts(window, cx);
        self.reload_history(window, cx);
    }

    fn reload_hosts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sync_account(window, cx) {
            self.reload(window, cx);
            return;
        }
        self.move_device_menu_handle.hide(cx);
        let requested_for = HostsLoadedFor::current(&self.engine, cx);
        if requested_for.account_id.is_none() {
            self.hosts_loaded_for = Some(requested_for);
            self.hosts_failed_for = None;
            self.hosts_loading = false;
            self.hosts_load_task = Task::ready(());
            self.hosts_load_error = None;
            self.set_hosts(None, window, cx);
            cx.notify();
            return;
        }
        let hosts = self.engine.update(cx, |engine, cx| engine.list_hosts(cx));
        self.hosts_failed_for = None;
        self.hosts_loading = true;
        self.hosts_load_task = cx.spawn_in(window, async move |modal, cx| {
            let hosts = hosts.await;
            modal
                .update_in(cx, |modal, window, cx| {
                    modal.hosts_loading = false;
                    if modal.sync_account(window, cx) {
                        modal.reload(window, cx);
                        return;
                    }
                    if HostsLoadedFor::current(&modal.engine, cx) != requested_for {
                        modal.reload_hosts(window, cx);
                        return;
                    }
                    match hosts {
                        Ok(hosts) => {
                            modal.hosts_loaded_for = Some(requested_for);
                            modal.hosts_failed_for = None;
                            modal.set_hosts(Some(hosts), window, cx);
                            modal.hosts_load_error = None;
                        }
                        Err(error) => {
                            modal.hosts_loaded_for = None;
                            modal.hosts_failed_for = Some(requested_for);
                            modal.set_hosts(None, window, cx);
                            modal.hosts_load_error = Some(SharedString::from(format!(
                                "Could not load devices: {error:#}"
                            )));
                        }
                    }
                    cx.notify();
                })
                .ok();
        });
        cx.notify();
    }

    fn reload_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sync_account(window, cx) {
            self.reload(window, cx);
            return;
        }
        let requested_for = HistoryLoadedFor::current(&self.engine, cx);
        if !requested_for.feature_enabled || requested_for.account_id.is_none() {
            self.history_loaded_for = Some(requested_for);
            self.history_failed_for = None;
            self.history_loading = false;
            self.history_load_task = Task::ready(());
            self.history_load_error = None;
            self.history = None;
            cx.notify();
            return;
        }
        let history = self.engine.update(cx, |engine, cx| engine.list_history(cx));
        self.history_failed_for = None;
        self.history_loading = true;
        self.history_load_task = cx.spawn_in(window, async move |modal, cx| {
            let history = history.await;
            modal
                .update_in(cx, |modal, window, cx| {
                    modal.history_loading = false;
                    if modal.sync_account(window, cx) {
                        modal.reload(window, cx);
                        return;
                    }
                    if HistoryLoadedFor::current(&modal.engine, cx) != requested_for {
                        modal.reload_history(window, cx);
                        return;
                    }
                    match history {
                        Ok(history) => {
                            modal.history_loaded_for = Some(requested_for);
                            modal.history_failed_for = None;
                            modal.history = Some(history);
                            modal.history_load_error = None;
                        }
                        Err(error) => {
                            modal.history_loaded_for = None;
                            modal.history_failed_for = Some(requested_for);
                            modal.history = None;
                            modal.history_load_error = Some(SharedString::from(format!(
                                "Could not load history: {error:#}"
                            )));
                        }
                    }
                    cx.notify();
                })
                .ok();
        });
        cx.notify();
    }

    fn hosts_for_current_account(&self, cx: &App) -> Option<&SyncedSettingsHosts> {
        let account_id = self.engine.read(cx).account_id()?;
        self.hosts
            .as_ref()
            .filter(|hosts| hosts.account_id == account_id)
    }

    fn history_for_current_account(&self, cx: &App) -> Option<&SyncedSettingsHistory> {
        let account_id = self.engine.read(cx).account_id()?;
        self.history
            .as_ref()
            .filter(|history| history.account_id == account_id)
    }

    fn can_restore_history(&self, cx: &App) -> bool {
        let Some(history_state) = self.history_for_current_account(cx) else {
            return false;
        };
        engine_can_restore_history(self.engine.read(cx), cx)
            && !self.operation_in_flight
            && !self.history_loading
            && history_state.group_id.is_some()
    }

    fn hosts_account_id(&self, cx: &App) -> Option<u32> {
        Some(self.hosts_for_current_account(cx)?.account_id)
    }

    fn this_host(&self, cx: &App) -> Option<&SyncedSettingsHost> {
        let this_system_id = self.engine.read(cx).this_system_id()?;
        let hosts = &self.hosts_for_current_account(cx)?.hosts;
        hosts.iter().find(|host| host.system_id == this_system_id)
    }

    fn current_group_id(&self, cx: &App) -> Option<String> {
        let engine = self.engine.read(cx);
        let account_id = engine.account_id()?;
        if !self.hosts_loading
            && self.hosts_loaded_for.as_ref().is_some_and(|loaded| {
                loaded.account_id == Some(account_id)
                    && loaded.group_id.as_deref()
                        == engine.state().and_then(|state| state.group_id.as_deref())
                    && loaded.hosts_revision == engine.hosts_revision()
            })
            && let Some(hosts) = self
                .hosts
                .as_ref()
                .filter(|hosts| hosts.account_id == account_id)
        {
            let this_system_id = engine.this_system_id()?;
            return hosts
                .hosts
                .iter()
                .find(|host| host.system_id == this_system_id)
                .map(|host| host.group_id.clone());
        }
        engine
            .state()
            .filter(|state| state.user_id == Some(account_id))
            .and_then(|state| state.group_id.clone())
    }

    fn set_hosts(
        &mut self,
        hosts: Option<SyncedSettingsHosts>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_device_menu_handle.hide(cx);
        let previous_label = self.this_host(cx).map(|host| host.label.clone());
        self.hosts = hosts;
        let label = self
            .this_host(cx)
            .map(|host| host.label.clone())
            .unwrap_or_default();
        self.label_editor.update(cx, |editor, cx| {
            let text = editor.text(cx);
            if text != label
                && ((previous_label.is_none() && text.is_empty()) || Some(text) == previous_label)
            {
                editor.set_text(label, window, cx);
            }
        });
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.label_editor.focus_handle(cx).is_focused(window) {
            self.rename_this_device(window, cx);
        } else {
            cx.propagate();
        }
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        focus_next_in_modal(&self.focus_handle, &self.focus_scroll, window, cx);
        cx.notify();
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        focus_prev_in_modal(
            &self.focus_handle,
            &self.end_focus_handle,
            &self.focus_scroll,
            window,
            cx,
        );
        cx.notify();
    }

    fn sync_conflict_ui_state(&mut self, cx: &App) {
        match self.engine.read(cx).recent_conflicts() {
            None => {
                self.expanded_conflicts.clear();
                self.show_all_conflicts = false;
            }
            Some(batch) => {
                if !self.expanded_conflicts.is_empty() {
                    let active_paths = batch
                        .conflicts
                        .iter()
                        .map(|conflict| conflict.path.to_string())
                        .collect::<BTreeSet<_>>();
                    self.expanded_conflicts
                        .retain(|path| active_paths.contains(path));
                }
                if batch.conflicts.len() <= MAX_CHANGE_LINES {
                    self.show_all_conflicts = false;
                }
            }
        }
    }

    fn run_operation<T: 'static>(
        &mut self,
        confirmation: Option<Confirmation>,
        window: &mut Window,
        cx: &mut Context<Self>,
        start: impl FnOnce(&mut SettingsSyncEngine, &mut Context<SettingsSyncEngine>) -> Task<Result<T>>
        + 'static,
    ) {
        self.run_operation_with_starter(
            confirmation,
            window,
            cx,
            OperationStarter::Immediate(Box::new(start)),
        );
    }

    fn run_checked_operation<V: 'static, T: 'static>(
        &mut self,
        confirmation: Option<Confirmation>,
        window: &mut Window,
        cx: &mut Context<Self>,
        check: impl FnOnce(&Self, &SyncedSettingsHosts, &App) -> Result<V> + 'static,
        start: impl FnOnce(
            V,
            &mut SettingsSyncEngine,
            &mut Context<SettingsSyncEngine>,
        ) -> Task<Result<T>>
        + 'static,
    ) {
        self.run_operation_with_starter(
            confirmation,
            window,
            cx,
            OperationStarter::AfterHostCheck(Box::new(move |modal, live_hosts, cx| {
                let checked = check(modal, live_hosts, cx)?;
                Ok(Box::new(move |engine, cx| start(checked, engine, cx)))
            })),
        );
    }

    fn run_operation_with_starter<T: 'static>(
        &mut self,
        confirmation: Option<Confirmation>,
        window: &mut Window,
        cx: &mut Context<Self>,
        starter: OperationStarter<T>,
    ) {
        if self.operation_in_flight {
            return;
        }
        self.move_device_menu_handle.hide(cx);
        self.operation_in_flight = true;
        self.operation_error = None;
        let answer = confirmation.map(|confirmation| {
            window.prompt(
                PromptLevel::Warning,
                &confirmation.message,
                Some(&confirmation.detail),
                &[confirmation.confirm, "Cancel"],
                cx,
            )
        });
        let engine = self.engine.clone();
        cx.spawn_in(window, async move |modal, cx| {
            if let Some(answer) = answer {
                if answer.await.ok() != Some(0) {
                    modal
                        .update_in(cx, |modal, window, cx| {
                            modal.operation_in_flight = false;
                            modal.reload_if_needed(window, cx);
                            cx.notify();
                        })
                        .ok();
                    return;
                }
                if modal.upgrade().is_none() {
                    return;
                }
            }
            let start = match starter {
                OperationStarter::Immediate(start) => start,
                OperationStarter::AfterHostCheck(check) => {
                    let Ok(requested_for) =
                        modal.read_with(cx, |modal, cx| HostsLoadedFor::current(&modal.engine, cx))
                    else {
                        return;
                    };
                    let live_hosts =
                        match engine.update(cx, |engine, cx| engine.list_hosts(cx)).await {
                            Ok(hosts) => hosts,
                            Err(error) => {
                                let error = error.context(
                                    "could not verify current devices; operation cancelled",
                                );
                                finish_operation(&modal, Some(error), cx, |modal, error, cx| {
                                    modal.operation_in_flight = false;
                                    modal.operation_error = error;
                                    cx.notify();
                                });
                                modal
                                    .update_in(cx, |modal, window, cx| {
                                        modal.reload_if_needed(window, cx)
                                    })
                                    .ok();
                                return;
                            }
                        };
                    let Ok(check_result) = modal.update_in(cx, |modal, window, cx| {
                        let account_changed = modal.sync_account(window, cx);
                        let check_result = check(modal, &live_hosts, cx);
                        if !account_changed
                            && modal.engine.read(cx).account_id() == Some(live_hosts.account_id)
                        {
                            modal.set_hosts(Some(live_hosts), window, cx);
                            if HostsLoadedFor::current(&modal.engine, cx) == requested_for {
                                modal.hosts_loaded_for = Some(requested_for);
                                modal.hosts_failed_for = None;
                                modal.hosts_load_error = None;
                            }
                        }
                        check_result
                    }) else {
                        return;
                    };
                    match check_result {
                        Ok(start) => start,
                        Err(error) => {
                            finish_operation(&modal, Some(error), cx, |modal, error, cx| {
                                modal.operation_in_flight = false;
                                modal.operation_error = error;
                                cx.notify();
                            });
                            modal
                                .update_in(cx, |modal, window, cx| {
                                    modal.reload_if_needed(window, cx)
                                })
                                .ok();
                            return;
                        }
                    }
                }
            };
            let error = engine.update(cx, start).await.err();
            finish_operation(&modal, error, cx, |modal, error, cx| {
                modal.operation_in_flight = false;
                modal.operation_error = error;
                cx.notify();
            });
            modal
                .update_in(cx, |modal, window, cx| modal.reload(window, cx))
                .ok();
        })
        .detach();
        cx.notify();
    }

    fn rename_this_device(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.operation_in_flight || self.hosts_loading {
            return;
        }
        let Some(account_id) = self.hosts_account_id(cx) else {
            return;
        };
        let Some(this_host) = self.this_host(cx) else {
            return;
        };
        let system_id = this_host.system_id.clone();
        let expected_device_id = this_host.id.clone();
        let text = self.label_editor.read(cx).text(cx);
        let label = text.trim().to_string();
        if label.is_empty() {
            self.operation_error = Some(SharedString::from("Enter a name for this device"));
            cx.notify();
            return;
        }
        if label != text {
            self.label_editor.update(cx, |editor, cx| {
                editor.set_text(label.clone(), window, cx);
            });
        }
        self.run_operation(None, window, cx, move |engine, cx| {
            engine.update_host(
                account_id,
                system_id,
                UpdateSyncedSettingsHostBody {
                    label: Some(label),
                    group: None,
                    expected_device_id,
                    expected_current_group_id: None,
                },
                cx,
            )
        });
    }

    fn move_host(
        &mut self,
        host: SyncedSettingsHost,
        group_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.operation_in_flight || self.hosts_loading {
            return;
        }
        let Some(account_id) = self.hosts_account_id(cx) else {
            return;
        };
        let Some(this_host) = self.this_host(cx) else {
            return;
        };
        if this_host.group_id != group_id {
            return;
        }
        let expected_this_system_id = this_host.system_id.clone();
        let expected_this_device_id = this_host.id.clone();
        let label = &host.label;
        let confirmation = Confirmation {
            message: format!("Move {label} to this device's sync group?"),
            detail: format!(
                "That device stops syncing with its current group and asks for consent before it \
                 syncs with this group.{}",
                self.last_device_note(&host, cx)
            ),
            confirm: "Move",
        };
        let expected_destination_group_id = group_id.clone();
        let expected_host_system_id = host.system_id.clone();
        let expected_host_id = host.id.clone();
        let expected_host_group_id = host.group_id.clone();
        self.run_checked_operation(
            Some(confirmation),
            window,
            cx,
            move |modal, live_hosts, cx| {
                if modal.engine.read(cx).account_id() != Some(account_id)
                    || live_hosts.account_id != account_id
                {
                    anyhow::bail!("signed-in account changed; move cancelled");
                }
                let live_this_host = live_hosts
                    .hosts
                    .iter()
                    .find(|candidate| candidate.system_id == expected_this_system_id);
                if live_this_host.is_none_or(|candidate| {
                    candidate.id != expected_this_device_id
                        || candidate.group_id != expected_destination_group_id
                }) {
                    anyhow::bail!("this device's sync group changed; move cancelled");
                }
                let live_host = live_hosts
                    .hosts
                    .iter()
                    .find(|candidate| candidate.system_id == expected_host_system_id);
                if live_host.is_none_or(|candidate| {
                    candidate.id != expected_host_id || candidate.group_id != expected_host_group_id
                }) {
                    anyhow::bail!("that device's sync group changed; move cancelled");
                }
                Ok(())
            },
            move |(), engine, cx| {
                engine.update_host(
                    account_id,
                    host.system_id,
                    UpdateSyncedSettingsHostBody {
                        label: None,
                        group: Some(SyncedSettingsGroupTarget::Existing { group_id }),
                        expected_device_id: host.id,
                        expected_current_group_id: Some(host.group_id),
                    },
                    cx,
                )
            },
        );
    }

    fn move_this_device(
        &mut self,
        target: SyncedSettingsGroupTarget,
        question: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.operation_in_flight || self.hosts_loading {
            return;
        }
        let Some(account_id) = self.hosts_account_id(cx) else {
            return;
        };
        let Some(this_host) = self.this_host(cx) else {
            return;
        };
        let last_device_note = self.last_device_note(this_host, cx);
        let confirmation = Confirmation {
            message: question,
            detail: format!(
                "This device stops syncing with its current group. If its settings differ from \
                 the new group's, you choose how to combine them before anything changes.\
                 {last_device_note}"
            ),
            confirm: "Move",
        };
        let this_system_id = this_host.system_id.clone();
        let current_group_id = this_host.group_id.clone();
        let expected_device_id = this_host.id.clone();
        let expected_current_group_id = current_group_id.clone();
        let checked_target = target.clone();
        self.run_checked_operation(
            Some(confirmation),
            window,
            cx,
            move |modal, live_hosts, cx| {
                if modal.engine.read(cx).account_id() != Some(account_id)
                    || live_hosts.account_id != account_id
                {
                    anyhow::bail!("signed-in account changed; move cancelled");
                }
                let Some(live_this_host) = live_hosts
                    .hosts
                    .iter()
                    .find(|candidate| candidate.system_id == this_system_id)
                    .filter(|candidate| {
                        candidate.id == expected_device_id
                            && candidate.group_id == expected_current_group_id
                    })
                else {
                    anyhow::bail!("this device's sync group changed; move cancelled");
                };
                if let SyncedSettingsGroupTarget::Existing { group_id } = &checked_target {
                    let target_exists = live_hosts
                        .hosts
                        .iter()
                        .any(|host| host.group_id == *group_id);
                    if !target_exists {
                        anyhow::bail!("destination sync group no longer exists; move cancelled");
                    }
                }
                Ok(live_this_host.label.clone())
            },
            move |label, engine, cx| {
                engine.join_group(account_id, target, label, Some(current_group_id), cx)
            },
        );
    }

    fn remove_host(
        &mut self,
        host: SyncedSettingsHost,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.operation_in_flight || self.hosts_loading {
            return;
        }
        let Some(account_id) = self.hosts_account_id(cx) else {
            return;
        };
        let label = &host.label;
        let confirmation = Confirmation {
            message: format!("Remove {label} from settings sync?"),
            detail: format!(
                "That device stops syncing until it joins a sync group again. \
                 Its settings file is not changed.{}",
                self.last_device_note(&host, cx)
            ),
            confirm: "Remove",
        };
        self.run_operation(Some(confirmation), window, cx, move |engine, cx| {
            engine.remove_host(account_id, host.system_id, host.id, host.group_id, cx)
        });
    }

    fn restore_revision(&mut self, version: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_restore_history(cx) {
            return;
        }
        let Some((account_id, group_id)) =
            self.history_for_current_account(cx).and_then(|history| {
                history
                    .revisions
                    .iter()
                    .any(|revision| revision.version == version)
                    .then_some(())?;
                Some((history.account_id, history.group_id.clone()?))
            })
        else {
            return;
        };
        let confirmation = Confirmation {
            message: format!("Restore settings from version {version}?"),
            detail: String::from(
                "Synced settings in your settings.json are replaced with that version; \
                 excluded settings stay as they are. The result then syncs to your other devices.",
            ),
            confirm: "Restore",
        };
        self.run_operation(Some(confirmation), window, cx, move |engine, cx| {
            if !engine_can_restore_history(engine, cx) {
                return Task::ready(Err(anyhow::anyhow!(
                    "settings sync is not ready to restore history; restore cancelled"
                )));
            }
            engine.restore_revision(version, account_id, group_id, cx)
        });
    }

    fn last_device_note(&self, host: &SyncedSettingsHost, cx: &App) -> &'static str {
        let group_size = self
            .hosts_for_current_account(cx)
            .into_iter()
            .flat_map(|hosts| &hosts.hosts)
            .filter(|other| other.group_id == host.group_id)
            .count();
        if group_size == 1 {
            " It is the last device in its sync group, so that group's cloud copy and history \
             are deleted."
        } else {
            " If no other device is left in its sync group by then, that group's cloud copy \
             and history are deleted."
        }
    }

    fn erase(
        &mut self,
        scope: SyncedSettingsErasureScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.operation_in_flight {
            return;
        }
        if scope == SyncedSettingsErasureScope::Group
            && (self.hosts_loading || self.hosts_load_error.is_some())
        {
            return;
        }
        let Some(account_id) = self.engine.read(cx).account_id() else {
            self.operation_error = Some(SharedString::from("Sign in to Zed to erase cloud copies"));
            cx.notify();
            return;
        };
        let expected_group_id = (scope == SyncedSettingsErasureScope::Group)
            .then(|| self.current_group_id(cx))
            .flatten();
        let confirmation = match scope {
            SyncedSettingsErasureScope::Group => Confirmation {
                message: String::from("Erase this sync group's cloud copy?"),
                detail: String::from(
                    "The cloud copy and history of this sync group are deleted. \
                     Settings sync turns off on this device; your local settings stay in place. \
                     The other devices of this group ask before they sync again, \
                     and upload their settings again if you accept there.",
                ),
                confirm: "Erase",
            },
            SyncedSettingsErasureScope::Account => Confirmation {
                message: String::from("Erase all your cloud copies?"),
                detail: String::from(
                    "The cloud copies and history of every sync group on your account are deleted. \
                     Settings sync turns off on this device; your local settings stay in place. \
                     Your other devices ask before they sync again, \
                     and upload their settings again if you accept there.",
                ),
                confirm: "Erase All",
            },
        };
        self.run_operation(Some(confirmation), window, cx, move |engine, cx| {
            engine.erase_cloud_data(scope, account_id, expected_group_id, cx)
        });
    }

    fn set_enabled(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if enabled && !cx.has_flag::<SettingsSyncFeatureFlag>() {
            return;
        }
        self.run_operation(None, window, cx, move |_, cx| {
            set_sync_enabled(enabled, <dyn Fs>::global(cx), cx)
        });
    }

    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.operation_in_flight {
            return;
        }
        let feature_enabled = cx.has_flag::<SettingsSyncFeatureFlag>();
        let activity = self.engine.read(cx).activity(cx);
        let can_retry_sync = activity == SyncActivity::Failing
            || activity == SyncActivity::Paused(PauseReason::RepeatedConflicts);
        if feature_enabled && can_retry_sync {
            self.engine.update(cx, |engine, cx| engine.retry(cx));
        }
        if self.hosts_load_error.is_some() && !self.hosts_loading {
            self.reload_hosts(window, cx);
        }
        if self.history_load_error.is_some() && !self.history_loading {
            self.reload_history(window, cx);
        }
    }

    fn toggle_conflict_details(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.expanded_conflicts.remove(path) {
            self.expanded_conflicts.insert(path.to_owned());
        }
        cx.notify();
    }

    fn toggle_show_all_conflicts(&mut self, cx: &mut Context<Self>) {
        self.show_all_conflicts = !self.show_all_conflicts;
        cx.notify();
    }

    fn render_status(&self, feature_enabled: bool, cx: &mut Context<Self>) -> Section {
        let engine = self.engine.read(cx);
        let account_id = engine.account_id();
        let last_error = engine.status().last_error.clone();
        let activity = engine.activity(cx);
        let has_pending_decision = engine.pending_decision().is_some();
        let group_id = self.current_group_id(cx);
        let server_version = engine
            .state()
            .and_then(|state| state.base.as_ref())
            .map(|base| base.server_version);
        let enabled = activity != SyncActivity::Off;
        let can_retry = activity == SyncActivity::Failing
            || activity == SyncActivity::Paused(PauseReason::RepeatedConflicts);
        let has_load_error = self.hosts_load_error.is_some() || self.history_load_error.is_some();
        let live_updates_unavailable =
            activity == SyncActivity::On && !engine.is_websocket_connected();
        let state = match activity {
            SyncActivity::Off => "Off",
            SyncActivity::FeatureUnavailable => "Not available for this account yet",
            SyncActivity::SignedOut => "Waiting for sign-in",
            SyncActivity::Paused(PauseReason::UnverifiableApply) => {
                "Paused, fix settings.json to resume"
            }
            SyncActivity::Paused(PauseReason::RepeatedConflicts) => {
                "Paused after repeated remote changes"
            }
            SyncActivity::WaitingForDecision => "Waiting for your choice",
            SyncActivity::Failing => "Failing, see the last error",
            SyncActivity::On => "On",
        };
        let last_synced = engine
            .last_synced_at()
            .map(|time| format_timestamp(OffsetDateTime::from(time)))
            .unwrap_or_else(|| String::from("Not since Zed started"));
        let version = server_version
            .map(|version| version.to_string())
            .unwrap_or_else(|| String::from("Unknown"));
        let hosts = self
            .hosts
            .as_ref()
            .filter(|hosts| Some(hosts.account_id) == account_id);
        let sync_group = match (&group_id, hosts) {
            (None, _) => String::from("None"),
            (Some(group_id), Some(hosts)) => hosts_by_group(&hosts.hosts)
                .get(group_id.as_str())
                .map_or_else(
                    || String::from("Joined"),
                    |group_hosts| group_label(group_hosts),
                ),
            (Some(_), None) => String::from(unavailable_text(self.hosts_loading)),
        };
        let can_retry_hosts = self.hosts_load_error.is_some() && !self.hosts_loading;
        let can_retry_history = self.history_load_error.is_some() && !self.history_loading;
        let retry_disabled = self.operation_in_flight
            || !((feature_enabled && can_retry) || can_retry_hosts || can_retry_history);
        let show_toggle = feature_enabled || enabled;
        let show_retry = (feature_enabled && can_retry) || has_load_error;
        let show_pending_decision = feature_enabled && has_pending_decision;
        let show_buttons = show_toggle || show_retry || show_pending_decision;
        Section::new()
            .header(SectionHeader::new("Status"))
            .child(render_property("Settings sync", state))
            .when(!feature_enabled, |section| {
                section.child(
                    div()
                        .debug_selector(|| String::from("settings-sync-feature-disabled"))
                        .child(muted_label(
                            "Settings Sync is currently disabled for this account.",
                        )),
                )
            })
            .when(live_updates_unavailable, |section| {
                section.child(
                    div()
                        .debug_selector(|| String::from("settings-sync-live-updates-unavailable"))
                        .child(muted_label(
                            "Live updates unavailable; checking periodically.",
                        )),
                )
            })
            .when(feature_enabled, |section| {
                section
                    .child(render_property("Last synced", last_synced))
                    .child(render_property("Cloud version", version))
            })
            .when(feature_enabled || group_id.is_some(), |section| {
                section.child(render_property("Sync group", sync_group))
            })
            .when_some(last_error.filter(|_| feature_enabled), |section, error| {
                section.child(render_property("Last error", error))
            })
            .when(show_buttons, |section| {
                section.child(
                    h_flex()
                        .debug_selector(|| String::from("settings-sync-status-buttons"))
                        .flex_wrap()
                        .gap_2()
                        .when(show_toggle, |buttons| {
                            buttons.child(
                                self.focus_scroll.track(
                                    Button::new(
                                        "settings-sync-toggle",
                                        if enabled {
                                            "Turn Off Settings Sync"
                                        } else {
                                            "Turn On Settings Sync"
                                        },
                                    )
                                    .style(ButtonStyle::Outlined)
                                    .tab_index(0isize)
                                    .disabled(self.operation_in_flight)
                                    .on_click(cx.listener(
                                        move |modal, _, window, cx| {
                                            modal.set_enabled(!enabled, window, cx)
                                        },
                                    )),
                                ),
                            )
                        })
                        .when(show_retry, |buttons| {
                            buttons.child(
                                self.focus_scroll.track(
                                    Button::new("settings-sync-retry", "Retry")
                                        .style(ButtonStyle::Filled)
                                        .tab_index(0isize)
                                        .disabled(retry_disabled)
                                        .on_click(cx.listener(|modal, _, window, cx| {
                                            modal.retry(window, cx)
                                        })),
                                ),
                            )
                        })
                        .when(show_pending_decision, |buttons| {
                            buttons.child(
                                self.focus_scroll.track(
                                    Button::new(
                                        "settings-sync-review-decision",
                                        "Review Pending Choice",
                                    )
                                    .style(ButtonStyle::Filled)
                                    .tab_index(0isize)
                                    .disabled(self.operation_in_flight)
                                    .on_click(cx.listener(
                                        |modal, _, window, cx| {
                                            let window = window.window_handle();
                                            open_decision_modal(
                                                modal.engine.clone(),
                                                Some(window),
                                                cx,
                                            )
                                        },
                                    )),
                                ),
                            )
                        }),
                )
            })
    }

    fn render_conflicts(&self, cx: &mut Context<Self>) -> Option<Section> {
        let batch = self.engine.read(cx).recent_conflicts()?;
        let disabled = self.operation_in_flight;
        let total = batch.conflicts.len();
        let visible = if self.show_all_conflicts {
            total
        } else {
            total.min(MAX_CHANGE_LINES)
        };
        let mut section = Section::new().header(SectionHeader::new("Recent Conflicts"));
        for (index, conflict) in batch.conflicts.iter().take(visible).enumerate() {
            let path = conflict.path.clone();
            let path_string = conflict.path.to_string();
            let is_expanded = self.expanded_conflicts.contains(&path_string);
            section =
                section.child(
                    v_flex()
                        .min_w_0()
                        .w_full()
                        .gap_1()
                        .debug_selector(move || format!("settings-sync-conflict-{index}"))
                        .child(
                            h_flex()
                                .justify_between()
                                .gap_2()
                                .child(
                                    v_flex()
                                        .min_w_0()
                                        .child(
                                            Label::new(path_string.clone())
                                                .size(LabelSize::Small)
                                                .buffer_font(cx),
                                        )
                                        .child(
                                            Label::new(format_conflict(conflict))
                                                .size(LabelSize::XSmall)
                                                .color(Color::Muted),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .flex_none()
                                        .child(
                                            self.focus_scroll.track(
                                                Button::new(
                                                    ("settings-sync-conflict-details", index),
                                                    if is_expanded { "Hide" } else { "Details" },
                                                )
                                                .style(ButtonStyle::Outlined)
                                                .label_size(LabelSize::Small)
                                                .tab_index(0isize)
                                                .on_click(cx.listener(move |modal, _, _, cx| {
                                                    modal.toggle_conflict_details(&path_string, cx);
                                                })),
                                            ),
                                        )
                                        .child(
                                            self.focus_scroll.track(
                                                Button::new(
                                                    ("settings-sync-use-mine", index),
                                                    "Use Mine",
                                                )
                                                .style(ButtonStyle::Outlined)
                                                .label_size(LabelSize::Small)
                                                .tab_index(0isize)
                                                .disabled(disabled)
                                                .on_click(cx.listener(
                                                    move |modal, _, window, cx| {
                                                        let path = path.clone();
                                                        modal.run_operation(
                                                            None,
                                                            window,
                                                            cx,
                                                            move |engine, cx| {
                                                                engine.revert_conflicts(&[path], cx)
                                                            },
                                                        )
                                                    },
                                                )),
                                            ),
                                        ),
                                ),
                        )
                        .when(is_expanded, |container| {
                            container.child(
                                v_flex()
                                    .min_w_0()
                                    .w_full()
                                    .overflow_hidden()
                                    .gap_1()
                                    .p_2()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(cx.theme().colors().border_variant)
                                    .debug_selector(move || {
                                        format!("settings-sync-conflict-detail-{index}")
                                    })
                                    .child(muted_label("Cloud value (kept):"))
                                    .child(
                                        Label::new(format_conflict_detail_value(
                                            conflict.remote.as_ref(),
                                        ))
                                        .size(LabelSize::Small)
                                        .buffer_font(cx),
                                    )
                                    .child(muted_label("This device's value:"))
                                    .child(
                                        Label::new(format_conflict_detail_value(
                                            conflict.local.as_ref(),
                                        ))
                                        .size(LabelSize::Small)
                                        .buffer_font(cx),
                                    ),
                            )
                        }),
                );
        }
        if total > MAX_CHANGE_LINES {
            let toggle_label = if self.show_all_conflicts {
                SharedString::from("Show Fewer")
            } else {
                SharedString::from(format!("Show All ({total})"))
            };
            section = section.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .debug_selector(|| String::from("settings-sync-toggle-all-conflicts"))
                    .when(!self.show_all_conflicts, |row| {
                        row.children(hidden_lines(total).map(muted_label))
                    })
                    .child(
                        self.focus_scroll.track(
                            Button::new("settings-sync-toggle-all-conflicts", toggle_label)
                                .style(ButtonStyle::Outlined)
                                .label_size(LabelSize::Small)
                                .tab_index(0isize)
                                .on_click(cx.listener(|modal, _, _, cx| {
                                    modal.toggle_show_all_conflicts(cx);
                                })),
                        ),
                    ),
            );
        }
        Some(section)
    }

    fn render_devices(&self, this_system_id: Option<&str>, cx: &mut Context<Self>) -> Section {
        let section = Section::new().header(SectionHeader::new("Devices"));
        let Some(hosts) = self.hosts_for_current_account(cx).map(|hosts| &hosts.hosts) else {
            return section.child(muted_label(unavailable_text(self.hosts_loading)));
        };
        if hosts.is_empty() {
            return section.child(muted_label("No devices sync settings yet."));
        }
        let this_group = hosts
            .iter()
            .find(|host| Some(host.system_id.as_str()) == this_system_id)
            .map(|host| host.group_id.as_str());
        let mut other_groups = 0;
        let groups = hosts_by_group(hosts)
            .into_iter()
            .map(|(group_id, group_hosts)| {
                let number = (this_group != Some(group_id)).then(|| {
                    other_groups += 1;
                    other_groups
                });
                (group_id, number, group_hosts)
            })
            .collect::<Vec<_>>();
        let move_targets = groups
            .iter()
            .filter_map(|(group_id, number, group_hosts)| {
                let number = (*number)?;
                let devices = group_label(group_hosts);
                Some(MoveTarget {
                    group: SyncedSettingsGroupTarget::Existing {
                        group_id: group_id.to_string(),
                    },
                    label: util::truncate_and_trailoff(
                        &format!("Other sync group {number} ({devices})"),
                        MAX_MOVE_TARGET_LABEL_CHARS,
                    ),
                    question: format!("Move this device to other sync group {number}?"),
                })
            })
            .chain([MoveTarget {
                group: SyncedSettingsGroupTarget::New,
                label: String::from("New sync group"),
                question: String::from("Move this device to a new sync group?"),
            }])
            .collect::<Vec<_>>();
        let mut section = section;
        let mut host_index = 0;
        for (_, number, group_hosts) in groups {
            let heading = match number {
                Some(number) => format!("Other sync group {number}"),
                None => String::from("This device's sync group"),
            };
            section = section.child(muted_label(heading).mt_1());
            for host in group_hosts {
                section = section.child(self.render_host(
                    host_index,
                    host,
                    this_system_id,
                    this_group,
                    &move_targets,
                    cx,
                ));
                host_index += 1;
            }
        }
        section
    }

    fn render_host(
        &self,
        index: usize,
        host: &SyncedSettingsHost,
        this_system_id: Option<&str>,
        this_group: Option<&str>,
        move_targets: &[MoveTarget],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_this_device = this_system_id == Some(host.system_id.as_str());
        let label = &host.label;
        let name = if is_this_device {
            format!("{label} (this device)")
        } else {
            label.clone()
        };
        let last_synced = capitalize(&format_last_synced(host.last_synced_at.as_ref()));
        let details = match host.last_synced_version {
            Some(version) => format!("{last_synced}, version {version}"),
            None => last_synced,
        };
        let this_group_id = this_group
            .filter(|group_id| !is_this_device && *group_id != host.group_id)
            .map(String::from);
        let disabled = self.operation_in_flight || self.hosts_loading;

        let row = h_flex()
            .justify_between()
            .gap_2()
            .child(
                v_flex()
                    .min_w_0()
                    .child(Label::new(name).size(LabelSize::Small))
                    .child(
                        Label::new(details)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .flex_none()
                    .when_some(this_group_id, |buttons, group_id| {
                        let host = host.clone();
                        buttons.child(
                            self.focus_scroll.track(
                                Button::new(
                                    ("settings-sync-move-host", index),
                                    "Move to This Group",
                                )
                                .style(ButtonStyle::Outlined)
                                .label_size(LabelSize::Small)
                                .tab_index(0isize)
                                .disabled(disabled)
                                .on_click(cx.listener(
                                    move |modal, _, window, cx| {
                                        modal.move_host(host.clone(), group_id.clone(), window, cx)
                                    },
                                )),
                            ),
                        )
                    })
                    .when(!is_this_device, |buttons| {
                        let host = host.clone();
                        buttons.child(
                            self.focus_scroll.track(
                                Button::new(("settings-sync-remove-host", index), "Remove")
                                    .style(ButtonStyle::Outlined)
                                    .label_size(LabelSize::Small)
                                    .tab_index(0isize)
                                    .disabled(disabled)
                                    .on_click(cx.listener(move |modal, _, window, cx| {
                                        modal.remove_host(host.clone(), window, cx)
                                    })),
                            ),
                        )
                    }),
            );
        v_flex()
            .gap_1()
            .py_1()
            .child(row)
            .when(is_this_device, |container| {
                let modal_weak = cx.weak_entity();
                let move_targets = move_targets.to_vec();
                let label_focus_handle = self
                    .label_editor
                    .focus_handle(cx)
                    .tab_index(0)
                    .tab_stop(true);
                container
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                self.focus_scroll.track(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .px_2()
                                        .py_1()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(cx.theme().colors().border)
                                        .track_focus(&label_focus_handle)
                                        .focus(|style| {
                                            style.border_color(cx.theme().colors().border_focused)
                                        })
                                        .child(self.label_editor.clone()),
                                ),
                            )
                            .child(
                                self.focus_scroll.track(
                                    Button::new("settings-sync-rename-device", "Rename")
                                        .style(ButtonStyle::Outlined)
                                        .label_size(LabelSize::Small)
                                        .tab_index(0isize)
                                        .disabled(disabled)
                                        .on_click(cx.listener(|modal, _, window, cx| {
                                            modal.rename_this_device(window, cx)
                                        })),
                                ),
                            ),
                    )
                    .child(
                        h_flex().child(
                            self.focus_scroll.track(
                                PopoverMenu::new("settings-sync-move-this-device")
                                    .with_handle(self.move_device_menu_handle.clone())
                                    .anchor(Anchor::TopLeft)
                                    .attach(Anchor::BottomLeft)
                                    .trigger(
                                        Button::new(
                                            "settings-sync-move-this-device-trigger",
                                            "Move to Sync Group…",
                                        )
                                        .style(ButtonStyle::Outlined)
                                        .label_size(LabelSize::Small)
                                        .end_icon(
                                            Icon::new(IconName::ChevronDown)
                                                .size(IconSize::XSmall)
                                                .color(Color::Muted),
                                        )
                                        .tab_index(0isize)
                                        .disabled(disabled),
                                    )
                                    .menu(move |window, cx| {
                                        let modal_weak = modal_weak.clone();
                                        let move_targets = move_targets.clone();
                                        Some(ContextMenu::build(
                                            window,
                                            cx,
                                            move |mut menu, window, _| {
                                                let max_width = (window.viewport_size().width
                                                    - px(20.))
                                                .max(px(0.));
                                                let menu_width = rems(28.)
                                                    .to_pixels(window.rem_size())
                                                    .min(max_width);
                                                menu = menu
                                                    .fixed_width(DefiniteLength::from(menu_width));
                                                for target in move_targets {
                                                    let modal_weak = modal_weak.clone();
                                                    let group = target.group;
                                                    let question = target.question;
                                                    menu = menu.entry(
                                                        target.label,
                                                        None,
                                                        move |window, cx| {
                                                            modal_weak
                                                                .update(cx, |modal, cx| {
                                                                    modal.move_this_device(
                                                                        group.clone(),
                                                                        question.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                })
                                                                .ok();
                                                        },
                                                    );
                                                }
                                                menu
                                            },
                                        ))
                                    }),
                            ),
                        ),
                    )
            })
            .into_any_element()
    }

    fn render_history(&self, this_system_id: Option<&str>, cx: &mut Context<Self>) -> Section {
        let section = Section::new().header(SectionHeader::new("Recent History"));
        let Some(history_state) = self.history_for_current_account(cx) else {
            return section.child(muted_label(unavailable_text(self.history_loading)));
        };
        let history = &history_state.revisions;
        if history.is_empty() {
            return section.child(muted_label("No synced versions yet."));
        }
        let labels = self
            .hosts_for_current_account(cx)
            .into_iter()
            .flat_map(|hosts| &hosts.hosts)
            .map(|host| (host.system_id.as_str(), host.label.as_str()))
            .collect::<BTreeMap<_, _>>();
        let disabled = !self.can_restore_history(cx);
        let mut section = section;
        for (index, revision) in history.iter().enumerate() {
            let system_id = revision.system_id.as_str();
            let device = if Some(system_id) == this_system_id {
                "this device"
            } else {
                labels.get(system_id).copied().unwrap_or("unknown device")
            };
            let version = revision.version;
            let time = format_cloud_timestamp(&revision.created_at);
            section = section.child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .child(
                        Label::new(format!("Version {version}, {time}, from {device}"))
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .child(
                        self.focus_scroll.track(
                            Button::new(("settings-sync-restore", index), "Restore")
                                .style(ButtonStyle::Outlined)
                                .label_size(LabelSize::Small)
                                .tab_index(0isize)
                                .disabled(disabled)
                                .on_click(cx.listener(move |modal, _, window, cx| {
                                    modal.restore_revision(version, window, cx)
                                })),
                        ),
                    ),
            );
        }
        section
    }

    fn render_erase(&self, signed_in: bool, has_group: bool, cx: &mut Context<Self>) -> Section {
        let group_erase_disabled =
            self.operation_in_flight || self.hosts_loading || self.hosts_load_error.is_some();
        let account_erase_disabled = self.operation_in_flight;
        let section = Section::new().header(SectionHeader::new("Cloud Data"));
        if !signed_in {
            return section.child(muted_label("Sign in to Zed to erase cloud copies."));
        }
        section.child(
            h_flex()
                .flex_wrap()
                .gap_2()
                .when(has_group, |buttons| {
                    buttons.child(
                        self.focus_scroll.track(
                            div()
                                .debug_selector(|| String::from("settings-sync-erase-group"))
                                .child(
                                    Button::new(
                                        "settings-sync-erase-group",
                                        "Erase This Group's Cloud Copy",
                                    )
                                    .style(ButtonStyle::Outlined)
                                    .color(Color::Error)
                                    .tab_index(0isize)
                                    .disabled(group_erase_disabled)
                                    .on_click(cx.listener(
                                        |modal, _, window, cx| {
                                            modal.erase(
                                                SyncedSettingsErasureScope::Group,
                                                window,
                                                cx,
                                            )
                                        },
                                    )),
                                ),
                        ),
                    )
                })
                .child(
                    self.focus_scroll.track(
                        div()
                            .debug_selector(|| String::from("settings-sync-erase-account"))
                            .child(
                                Button::new(
                                    "settings-sync-erase-account",
                                    "Erase All My Cloud Copies",
                                )
                                .style(ButtonStyle::Outlined)
                                .color(Color::Error)
                                .tab_index(0isize)
                                .disabled(account_erase_disabled)
                                .on_click(cx.listener(
                                    |modal, _, window, cx| {
                                        modal.erase(SyncedSettingsErasureScope::Account, window, cx)
                                    },
                                )),
                            ),
                    ),
                ),
        )
    }
}

impl EventEmitter<DismissEvent> for SettingsSyncStatusModal {}

impl Focusable for SettingsSyncStatusModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for SettingsSyncStatusModal {}

impl Render for SettingsSyncStatusModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let feature_enabled = cx.has_flag::<SettingsSyncFeatureFlag>();
        let signed_in = self.engine.read(cx).account_id().is_some();
        let this_system_id = self.engine.read(cx).this_system_id();
        let has_group = self.current_group_id(cx).is_some();
        let errors = self
            .operation_error
            .iter()
            .chain(self.hosts_load_error.iter())
            .chain(self.history_load_error.iter())
            .cloned();
        let busy = self.hosts_loading || self.history_loading || self.operation_in_flight;

        modal_shell("settings-sync-status-modal", rems(40.), window, cx)
            .key_context("SettingsSyncStatusModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .child(
                ModalHeader::new()
                    .headline("Settings Sync")
                    .show_dismiss_button(true),
            )
            .child(
                modal_body("settings-sync-status-body", &self.scroll_handle, cx)
                    .child(self.render_status(feature_enabled, cx))
                    .when(feature_enabled, |body| {
                        body.children(self.render_conflicts(cx))
                            .child(self.render_devices(this_system_id.as_deref(), cx))
                            .child(self.render_history(this_system_id.as_deref(), cx))
                    })
                    .child(self.render_erase(signed_in, has_group, cx))
                    .child(Section::new().child(render_exclusions(&self.exclusions))),
            )
            .children(render_errors(errors, cx))
            .child(ModalFooter::new().end_slot::<Label>(busy.then(|| muted_label("Working…"))))
            .child(div().size_0().track_focus(&self.end_focus_handle))
    }
}

#[cfg(test)]
mod tests {
    use std::{any::TypeId, path::PathBuf, sync::Arc, time::Duration};

    use cloud_api_client::{SyncedSettings, SyncedSettingsRevision};
    use fs::FakeFs;
    use futures::channel::oneshot;
    use gpui::{
        Bounds, Decorations, Modifiers, Point, ScrollDelta, ScrollEvent, TestAppContext, Tiling,
        UpdateGlobal as _, VisualTestContext, size,
    };
    use http_client::StatusCode;
    use parking_lot::{Mutex, MutexGuard};
    use project::Project;
    use semver::Version;
    use serde_json::json;
    use settings_sync::{FakeSettingsSyncBackend, FakeSettingsSyncServer};
    use workspace::SuppressNotification;

    use super::*;
    use crate::zed::open_url_modal::OpenUrlModal;
    use crate::zed::settings_sync_notifications::{
        self, SettingsSyncConflictsNotification, SettingsSyncErasedNotification,
        SettingsSyncFailedNotification, SettingsSyncMigrationRequiredNotification,
        SettingsSyncPausedNotification, SettingsSyncUpdateRequiredNotification,
    };

    static PROCESS_WIDE_APP_NOTIFICATIONS: Mutex<()> = Mutex::new(());

    thread_local! {
        static ONE_TEST_AT_A_TIME: MutexGuard<'static, ()> = PROCESS_WIDE_APP_NOTIFICATIONS.lock();
    }

    #[gpui::test]
    async fn test_open_status_action_opens_a_new_window_or_toggles_the_status_view(
        cx: &mut TestAppContext,
    ) {
        let (fs, _engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let dispatch_and_list_status_views = |cx: &mut TestAppContext| {
            cx.update(|cx| cx.dispatch_action(&OpenStatus));
            settle(cx);
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .map(|window| {
                    window
                        .read_with(cx, |multi_workspace, cx| {
                            let workspace = multi_workspace.workspace().read(cx);
                            workspace
                                .active_modal::<SettingsSyncStatusModal>(cx)
                                .is_some()
                        })
                        .unwrap()
                })
                .collect::<Vec<_>>()
        };
        let opened_in_a_new_window = dispatch_and_list_status_views(cx);

        let other_project = Project::test(fs.clone(), [], cx).await;
        let window = cx
            .windows()
            .into_iter()
            .find_map(|window| window.downcast::<MultiWorkspace>())
            .unwrap();
        let first_workspace = window
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                multi_workspace.test_add_workspace(other_project, window, cx);
                workspace
            })
            .unwrap();
        settle(cx);
        let stays_in_the_hidden_workspace = first_workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<SettingsSyncStatusModal>(cx)
                .is_some()
        });

        assert_eq!(
            (
                opened_in_a_new_window,
                stays_in_the_hidden_workspace,
                dispatch_and_list_status_views(cx),
                dispatch_and_list_status_views(cx),
            ),
            (vec![true], false, vec![true], vec![false])
        );
    }

    #[gpui::test]
    async fn test_turning_sync_on_opens_consent_and_escape_cancels_consent(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::<FakeSettingsSyncBackend>::default();
        let _existing = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "home");
        let server = FakeSettingsSyncServer::unregistered(backend);
        let (fs, engine) = init_test(server, cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        let (workspace, cx) = add_workspace(&fs, cx).await;
        open_status_modal(&workspace, cx)
            .update_in(cx, |modal, window, cx| modal.set_enabled(true, window, cx));
        settle(cx);
        assert_eq!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::Consent { account_id })
        );

        decision_modal(&workspace, cx).update(cx, |modal, cx| modal.turn_off(cx));
        settle(cx);
        assert_eq!(
            (shown_decision(&workspace, cx), read_settings(&fs).await),
            (None, json!({ "settings_sync": { "enabled": false } }))
        );

        turn_sync_on(cx).await;
        cx.dispatch_action(menu::Cancel);
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                engine.read_with(cx, |engine, _| engine.pending_decision().cloned()),
                has_notification::<SettingsSyncDecisionNotification>(&workspace, cx),
                read_settings(&fs).await,
            ),
            (
                None,
                None,
                false,
                json!({ "settings_sync": { "enabled": false } }),
            )
        );

        enable_and_consent(&workspace, cx).await;
        assert!(matches!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::JoinGroup { .. })
        ));
        cx.dispatch_action(menu::Cancel);
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                matches!(
                    engine.read_with(cx, |engine, _| engine.pending_decision().cloned()),
                    Some(PendingDecision::JoinGroup { .. })
                ),
                has_notification::<SettingsSyncDecisionNotification>(&workspace, cx),
                read_settings(&fs).await,
            ),
            (
                None,
                true,
                true,
                json!({ "settings_sync": { "enabled": true } }),
            )
        );

        cx.deactivate_window();
        cx.update(|window, cx| {
            open_decision_modal(engine.clone(), Some(window.window_handle()), cx)
        });
        settle(cx);
        assert_eq!(
            (
                matches!(
                    shown_decision(&workspace, cx),
                    Some(PendingDecision::JoinGroup { .. })
                ),
                has_notification::<SettingsSyncDecisionNotification>(&workspace, cx),
            ),
            (true, false)
        );

        cx.dispatch_action(menu::Cancel);
        settle(cx);
        cx.update(|_, cx| set_sync_enabled(false, <dyn Fs>::global(cx), cx))
            .await
            .unwrap();
        settle(cx);
        assert_eq!(
            (
                engine.read_with(cx, |engine, _| engine.pending_decision().cloned()),
                has_notification::<SettingsSyncDecisionNotification>(&workspace, cx),
            ),
            (None, false)
        );
    }

    #[gpui::test]
    async fn test_decision_raised_while_no_window_is_active_is_offered_in_every_workspace(
        cx: &mut TestAppContext,
    ) {
        let (fs, _engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let mut first_cx = cx.clone();
        let mut later_cx = cx.clone();
        let (first_workspace, first_cx) = add_workspace(&fs, &mut first_cx).await;
        let (second_workspace, cx) = add_workspace(&fs, cx).await;
        cx.deactivate_window();
        turn_sync_on(cx).await;
        let (later_workspace, later_cx) = add_workspace(&fs, &mut later_cx).await;
        assert_eq!(
            [
                (&first_workspace, first_cx),
                (&second_workspace, cx),
                (&later_workspace, later_cx),
            ]
            .map(|(workspace, cx)| {
                (
                    shown_decision(workspace, cx),
                    has_notification::<SettingsSyncDecisionNotification>(workspace, cx),
                )
            }),
            [(None, true), (None, true), (None, true)]
        );
    }

    #[gpui::test]
    async fn test_decision_raised_behind_another_modal_is_offered_as_a_notification(
        cx: &mut TestAppContext,
    ) {
        let (fs, _engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.toggle_modal(window, cx, |window, cx| OpenUrlModal::new(window, cx))
        });
        turn_sync_on(cx).await;
        assert_eq!(
            (
                workspace.read_with(cx, |workspace, cx| {
                    workspace.active_modal::<OpenUrlModal>(cx).is_some()
                }),
                shown_decision(&workspace, cx),
                has_notification::<SettingsSyncDecisionNotification>(&workspace, cx),
            ),
            (true, None, true)
        );
    }

    #[gpui::test]
    async fn test_pending_decision_is_offered_after_its_window_closes(cx: &mut TestAppContext) {
        let (fs, engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        let mut other_cx = cx.clone();
        let (other_workspace, other_cx) = add_workspace(&fs, &mut other_cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        turn_sync_on(cx).await;
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                has_notification::<SettingsSyncDecisionNotification>(&other_workspace, other_cx),
            ),
            (Some(PendingDecision::Consent { account_id }), false)
        );

        drop(workspace);
        cx.update(|window, _| window.remove_window());
        settle(other_cx);
        assert_eq!(
            (
                engine.read_with(other_cx, |engine, _| engine.pending_decision().cloned()),
                shown_decision(&other_workspace, other_cx),
                has_notification::<SettingsSyncDecisionNotification>(&other_workspace, other_cx),
            ),
            (Some(PendingDecision::Consent { account_id }), None, true)
        );
    }

    #[gpui::test]
    async fn test_pending_decision_is_offered_after_its_workspace_is_hidden(
        cx: &mut TestAppContext,
    ) {
        let (fs, engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        let other_project = Project::test(fs.clone(), [], cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        turn_sync_on(cx).await;
        assert_eq!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::Consent { account_id })
        );

        let other_workspace = cx
            .update(|window, _| window.root::<MultiWorkspace>().flatten())
            .unwrap()
            .update_in(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(other_project, window, cx)
            });
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                shown_decision(&other_workspace, cx),
                has_notification::<SettingsSyncDecisionNotification>(&other_workspace, cx),
            ),
            (None, None, true)
        );
    }

    #[gpui::test]
    async fn test_paused_and_erased_notifications_are_dismissed(cx: &mut TestAppContext) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({ "tab_size": 8 }),
            ..synced
        });
        fs.atomic_write(
            paths::settings_file().clone(),
            r#"{ "settings_sync": { "enabled": true }, "tab_size": 2, "tab_size": 5 }"#.to_string(),
        )
        .await
        .unwrap();
        settle(cx);
        assert_eq!(paused_and_erased_shown(&workspace, cx), (true, false));

        set_flag_override("off", cx);
        cx.run_until_parked();
        let shown_without_the_flag = paused_and_erased_shown(&workspace, cx);
        set_flag_override("on", cx);
        settle(cx);
        assert_eq!(
            (
                shown_without_the_flag,
                paused_and_erased_shown(&workspace, cx)
            ),
            ((false, false), (true, false))
        );

        let account_id = engine
            .read_with(cx, |engine, _| engine.account_id())
            .unwrap();
        engine
            .update(cx, |engine, cx| {
                engine.erase_cloud_data(SyncedSettingsErasureScope::Account, account_id, None, cx)
            })
            .await
            .unwrap();
        settle(cx);
        assert_eq!(paused_and_erased_shown(&workspace, cx), (false, true));

        turn_sync_on(cx).await;
        assert_eq!(paused_and_erased_shown(&workspace, cx), (false, false));
    }

    #[gpui::test]
    async fn test_failure_and_conflict_notifications_are_shown_until_their_cause_is_gone(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({ "tab_size": 8 }),
            ..synced
        });
        server.set_fetch_failure(Some(StatusCode::BAD_GATEWAY));
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 2 }),
        )
        .await;
        settle(cx);
        assert_eq!(failed_and_conflicts_shown(&workspace, cx), (true, false));

        server.set_fetch_failure(Some(StatusCode::FORBIDDEN));
        settle(cx);
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            cx.debug_bounds(
                "Settings sync failed: fetching synced settings: fake returned 403 Forbidden"
            )
            .map(|bounds| bounds.size.height > px(0.)),
            Some(true)
        );

        server.set_fetch_failure(None);
        engine.update(cx, |engine, cx| engine.retry(cx));
        settle(cx);
        let conflicts = engine.read_with(cx, |engine, _| {
            engine
                .recent_conflicts()
                .map(|batch| batch.conflicts.clone())
                .unwrap_or_default()
        });
        assert_eq!(
            (
                conflicts.iter().map(format_conflict).collect::<Vec<_>>(),
                failed_and_conflicts_shown(&workspace, cx),
            ),
            (vec![String::from("kept 8; yours was 2")], (false, true))
        );

        let paths = conflicts
            .into_iter()
            .map(|conflict| conflict.path)
            .collect::<Vec<_>>();
        engine
            .update(cx, |engine, cx| engine.revert_conflicts(&paths, cx))
            .await
            .unwrap();
        settle(cx);
        assert_eq!(failed_and_conflicts_shown(&workspace, cx), (false, false));

        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            schema_epoch: synced.schema_epoch + 1,
            ..synced
        });
        engine.update(cx, |engine, cx| engine.retry(cx));
        settle(cx);
        let update_required_shown =
            has_notification::<SettingsSyncUpdateRequiredNotification>(&workspace, cx);
        server.set_fetch_failure(Some(StatusCode::BAD_REQUEST));
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 4 }),
        )
        .await;
        settle(cx);
        assert_eq!(
            (
                update_required_shown,
                has_notification::<SettingsSyncUpdateRequiredNotification>(&workspace, cx),
                has_notification::<SettingsSyncFailedNotification>(&workspace, cx),
            ),
            (true, false, true)
        );
    }

    #[gpui::test]
    async fn test_deprecated_settings_notification_returns_after_a_refused_update_and_goes_with_its_cause(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, _engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        let legacy_settings = json!({
            "settings_sync": {
                "enabled": true,
                "exclude": ["/context_servers/private/command/args"]
            },
            "context_servers": {
                "private": { "command": { "path": "server", "args": ["--token=SECRET"] } }
            }
        });
        write_settings(&fs, legacy_settings.clone()).await;
        settle(cx);
        let shown = has_notification::<SettingsSyncMigrationRequiredNotification>(&workspace, cx);

        cx.update(|_, cx| {
            dismiss_app_notification(
                &NotificationId::unique::<SettingsSyncMigrationRequiredNotification>(),
                cx,
            );
            settings_sync_notifications::migrate_settings_file(cx);
        });
        settle(cx);
        let legacy_text = fs.load(paths::settings_file()).await.unwrap();
        let refusal = settings_sync::ensure_migration_keeps_exclusions(
            &legacy_text,
            &migrator::migrate_settings(&legacy_text).unwrap().unwrap(),
        )
        .unwrap_err();
        let after_refused_update = (
            has_notification::<SettingsSyncMigrationRequiredNotification>(&workspace, cx),
            copyable_messages(&workspace, cx),
            read_settings(&fs).await == legacy_settings,
        );

        server.set_fetch_failure(Some(StatusCode::BAD_REQUEST));
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 2 }),
        )
        .await;
        settle(cx);
        assert_eq!(
            (
                shown,
                after_refused_update,
                has_notification::<SettingsSyncMigrationRequiredNotification>(&workspace, cx),
                has_notification::<SettingsSyncFailedNotification>(&workspace, cx),
            ),
            (
                true,
                (
                    true,
                    vec![SharedString::from(format!("Settings sync: {refusal}"))],
                    true
                ),
                false,
                true
            )
        );
    }

    #[gpui::test]
    async fn test_status_view_error_becomes_a_notification_when_a_decision_replaces_the_view(
        cx: &mut TestAppContext,
    ) {
        let (fs, engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        let (workspace, cx) = add_workspace(&fs, cx).await;
        start_failing_operation(&open_status_modal(&workspace, cx), cx)
            .send(())
            .unwrap();
        settle(cx);
        let notified_before_the_decision =
            has_notification::<SettingsSyncOperationFailedNotification>(&workspace, cx);

        turn_sync_on(cx).await;
        assert_eq!(
            (
                notified_before_the_decision,
                shown_decision(&workspace, cx),
                has_notification::<SettingsSyncOperationFailedNotification>(&workspace, cx),
            ),
            (false, Some(PendingDecision::Consent { account_id }), true)
        );
    }

    #[gpui::test]
    async fn test_erase_failure_stays_visible_when_a_decision_replaces_the_status_view(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        let synced = server.doc().is_some();
        fs.atomic_write(
            paths::settings_file().clone(),
            String::from("{ \"settings_sync\": { \"enabled\": true }, unfinished"),
        )
        .await
        .unwrap();
        settle(cx);

        open_status_modal(&workspace, cx).update_in(cx, |modal, window, cx| {
            modal.erase(SyncedSettingsErasureScope::Account, window, cx)
        });
        answer_prompt("Erase All", cx);
        assert_eq!(
            (
                synced,
                server.doc(),
                shown_decision(&workspace, cx),
                has_notification::<SettingsSyncOperationFailedNotification>(&workspace, cx),
            ),
            (
                true,
                None,
                Some(PendingDecision::Consent { account_id }),
                true
            )
        );
    }

    #[gpui::test]
    async fn test_operation_failure_is_shown_in_the_remaining_window_after_its_window_closes(
        cx: &mut TestAppContext,
    ) {
        let (fs, _engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let mut other_cx = cx.clone();
        let (other_workspace, other_cx) = add_workspace(&fs, &mut other_cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        let fail_tx = start_failing_operation(&open_status_modal(&workspace, cx), cx);

        drop(workspace);
        cx.update(|window, _| window.remove_window());
        settle(other_cx);
        let operation_outlived_its_window = fail_tx.send(()).is_ok();
        settle(other_cx);
        assert_eq!(
            (
                operation_outlived_its_window,
                has_notification::<SettingsSyncOperationFailedNotification>(
                    &other_workspace,
                    other_cx
                ),
            ),
            (true, true)
        );
    }

    #[gpui::test]
    async fn test_operation_failure_is_shown_once_and_as_a_notification_if_its_workspace_is_hidden(
        cx: &mut TestAppContext,
    ) {
        let (fs, _engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let other_project = Project::test(fs.clone(), [], cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        let modal = open_status_modal(&workspace, cx);
        start_failing_operation(&modal, cx).send(()).unwrap();
        settle(cx);
        assert_eq!(
            (
                modal.read_with(cx, |modal, _| modal.operation_error.clone()),
                has_notification::<SettingsSyncOperationFailedNotification>(&workspace, cx),
            ),
            (Some(SharedString::from("Operation failed")), false)
        );

        let fail_tx = start_failing_operation(&modal, cx);
        drop(modal);
        let other_workspace = cx
            .update(|window, _| window.root::<MultiWorkspace>().flatten())
            .unwrap()
            .update_in(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(other_project, window, cx)
            });
        settle(cx);
        let status_view_stayed_open = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<SettingsSyncStatusModal>(cx)
                .is_some()
        });
        fail_tx.send(()).unwrap();
        settle(cx);
        assert_eq!(
            (
                status_view_stayed_open,
                has_notification::<SettingsSyncOperationFailedNotification>(&other_workspace, cx),
            ),
            (false, true)
        );
    }

    #[gpui::test]
    async fn test_join_failure_stays_visible_when_the_device_list_changes(cx: &mut TestAppContext) {
        let backend = Arc::<FakeSettingsSyncBackend>::default();
        let server = FakeSettingsSyncServer::unregistered(Arc::clone(&backend));
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id());
        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.join_group(SyncedSettingsGroupTarget::New, cx)
        });
        server.set_account(None, None);
        settle(cx);

        let _other_device = FakeSettingsSyncServer::in_group(backend, "home");
        server.set_account(account_id, None);
        engine.update(cx, |engine, cx| engine.retry(cx));
        settle(cx);
        assert_eq!(
            decision_modal(&workspace, cx).read_with(cx, |modal, _| {
                let Some(PendingDecision::JoinGroup { hosts, .. }) = &modal.decision else {
                    return None;
                };
                Some((hosts.len(), modal.error.clone()))
            }),
            Some((1, Some(SharedString::from("Not signed in"))))
        );
    }

    #[gpui::test]
    async fn test_a_long_error_wraps_inside_the_status_view_and_the_decision_dialog(
        cx: &mut TestAppContext,
    ) {
        let (fs, _engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        let window = Bounds::new(Point::default(), gpui::size(px(1100.), px(560.)));
        cx.simulate_resize(window.size);
        let errors = [4, 8].map(|repetitions| {
            SharedString::from(
                "Another change of this account is in progress, try again: cloud.zed.dev returned 423 Locked. "
                    .repeat(repetitions),
            )
        });

        let smallest_window = size(px(360.), px(240.));

        let status_view = open_status_modal(&workspace, cx);
        let status_view_rows = errors.clone().map(|error| {
            status_view.update(cx, |modal, cx| {
                modal.operation_error = Some(error);
                cx.notify();
            });
            modal_and_error_bounds("settings-sync-status-modal", cx)
        });
        cx.simulate_resize(smallest_window);
        let (smallest_status_view, _) = modal_and_error_bounds("settings-sync-status-modal", cx);
        cx.simulate_resize(window.size);
        turn_sync_on(cx).await;
        let decision_dialog = decision_modal(&workspace, cx);
        let decision_dialog_rows = errors.map(|error| {
            decision_dialog.update(cx, |modal, cx| {
                modal.error = Some(error);
                cx.notify();
            });
            modal_and_error_bounds("settings-sync-decision-modal", cx)
        });
        cx.simulate_resize(smallest_window);
        let window_handle = cx.update(|window, _| window.window_handle());
        cx.simulate_window_decorations_change(
            window_handle,
            Decorations::Client {
                tiling: Tiling::default(),
            },
        );
        cx.run_until_parked();
        let (decorated_decision_dialog, _) =
            modal_and_error_bounds("settings-sync-decision-modal", cx);

        assert_eq!(
            [status_view_rows, decision_dialog_rows].map(
                |[(_, shorter_error), (modal, longer_error)]| {
                    (
                        window.intersect(&modal) == modal,
                        window.bottom() - modal.bottom(),
                        modal.intersect(&longer_error) == longer_error,
                        longer_error.size.height > shorter_error.size.height,
                    )
                }
            ),
            [(true, px(20.), true, true); 2]
        );
        assert_eq!(
            [smallest_status_view, decorated_decision_dialog]
                .map(|modal| (modal.origin, modal.size)),
            [
                (gpui::point(px(10.), px(70.)), size(px(340.), px(150.))),
                (gpui::point(px(20.), px(81.)), size(px(320.), px(130.))),
            ]
        );
    }

    #[gpui::test]
    async fn test_each_excluded_setting_has_its_lines_in_the_status_view_and_the_consent_dialog(
        cx: &mut TestAppContext,
    ) {
        let (fs, _engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(gpui::size(px(1100.), px(560.)));
        let user_exclusions = [
            Vec::new(),
            Vec::from(["/zzz/a".to_string()]),
            Vec::from(["/zzz/a".to_string(), "/zzz/b".to_string()]),
            Vec::from([format!("/zzz/{}", "a".repeat(240))]),
            (0..=MAX_CHANGE_LINES)
                .map(|index| format!("/zzz/{index}"))
                .collect(),
        ];
        let scroll_ranges = |scroll_handle: ScrollHandle, cx: &mut VisualTestContext| {
            let ranges = user_exclusions.clone().map(|exclusions| {
                cx.update(|_, cx| {
                    SettingsStore::update_global(cx, |store, cx| {
                        store.update_user_settings(cx, |content| {
                            content.settings_sync.get_or_insert_default().exclude =
                                Some(exclusions);
                        });
                    });
                });
                cx.update(|window, cx| window.draw(cx).clear(cx));
                scroll_handle.max_offset().y
            });
            scroll_handle.scroll_to_bottom();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let list = cx.debug_bounds("settings-sync-exclusions").unwrap();
            (ranges, scroll_handle.bounds().bottom() - list.bottom())
        };

        let status_view = open_status_modal(&workspace, cx);
        let status_view_body = status_view.read_with(cx, |modal, _| modal.scroll_handle.clone());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let buttons = cx.debug_bounds("settings-sync-status-buttons").unwrap();
        assert_eq!(status_view_body.bounds().intersect(&buttons), buttons);
        let status_view_ranges = scroll_ranges(status_view_body, cx);
        turn_sync_on(cx).await;
        let consent_dialog = decision_modal(&workspace, cx);
        let consent_dialog_ranges = scroll_ranges(
            consent_dialog.read_with(cx, |modal, _| modal.scroll_handle.clone()),
            cx,
        );

        assert_eq!(
            [status_view_ranges, consent_dialog_ranges].map(
                |(
                    [
                        no_user_exclusion,
                        one_exclusion,
                        two_exclusions,
                        long_exclusion,
                        many_exclusions,
                    ],
                    space_below_the_list,
                )| {
                    let line = one_exclusion - no_user_exclusion;
                    (
                        line > px(0.),
                        two_exclusions - one_exclusion == line,
                        long_exclusion - no_user_exclusion > line,
                        many_exclusions - no_user_exclusion > line * MAX_CHANGE_LINES as f32,
                        space_below_the_list < line,
                    )
                }
            ),
            [(true, true, true, true, true); 2]
        );
    }

    #[gpui::test]
    async fn test_decision_dialog_joins_the_chosen_group_and_replaces_local_settings(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::<FakeSettingsSyncBackend>::default();
        let other_device = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "home");
        other_device.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 0,
            doc: json!({ "tab_size": 8, "base_keymap": "Atom" }),
            updated_by_system_id: String::from("system-0"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });
        let server = FakeSettingsSyncServer::unregistered(backend);
        let (fs, _engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        write_settings(&fs, json!({ "tab_size": 2, "vim_mode": true })).await;
        cx.simulate_resize(size(px(360.), px(240.)));
        let body_height = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            decision_modal(&workspace, cx)
                .read_with(cx, |modal, _| modal.scroll_handle.bounds().size.height)
        };
        turn_sync_on(cx).await;
        let consent_body = body_height(cx);
        decision_modal(&workspace, cx).update(cx, |modal, cx| modal.accept_consent(cx));
        settle(cx);
        let join_body = body_height(cx);
        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.join_group(
                SyncedSettingsGroupTarget::Existing {
                    group_id: String::from("home"),
                },
                cx,
            )
        });
        settle(cx);
        assert_eq!(
            (join_body, body_height(cx), consent_body > px(0.)),
            (consent_body, consent_body, true)
        );
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.theme.ui_font_size = Some(24.0.into());
                });
            });
        });
        let title_margin = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let dialog = cx.debug_bounds("settings-sync-decision-modal").unwrap();
            dialog.right()
                - cx.debug_bounds("settings-sync-first-sync-title")
                    .unwrap()
                    .right()
        };
        cx.simulate_resize(size(px(1100.), px(560.)));
        let wide_title_margin = title_margin(cx);
        cx.simulate_resize(size(px(520.), px(240.)));
        assert_eq!(title_margin(cx), wide_title_margin);
        cx.simulate_resize(size(px(360.), px(240.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let narrow_dialog = cx.debug_bounds("settings-sync-decision-modal").unwrap();
        assert_eq!(
            [
                "settings-sync-first-sync-choices",
                "settings-sync-first-sync-actions",
            ]
            .map(|selector| {
                let bounds = cx.debug_bounds(selector).unwrap();
                bounds.left() >= narrow_dialog.left() && bounds.right() <= narrow_dialog.right()
            }),
            [true; 2]
        );
        for _ in 0..2 {
            cx.simulate_event(ScrollEvent {
                position: gpui::point(px(180.), px(130.)),
                delta: ScrollDelta::Pixels(gpui::point(px(0.), px(-10000.))),
                ..ScrollEvent::default()
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        let dialog = cx.debug_bounds("settings-sync-decision-modal").unwrap();
        let body =
            decision_modal(&workspace, cx).read_with(cx, |modal, _| modal.scroll_handle.clone());
        assert_eq!(
            (
                dialog.size.height,
                body.bounds().size.height,
                body.offset().y < px(0.),
                body.offset().y,
                dialog.bottom() - body.bounds().bottom(),
            ),
            (px(100.), px(96.), true, -body.max_offset().y, px(57.))
        );
        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.choose_first_sync(FirstSyncChoice::ReplaceLocal, cx)
        });
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                read_settings(&fs).await,
                server.group_id(),
                server.doc().map(|synced| (synced.version, synced.doc)),
            ),
            (
                None,
                json!({
                    "settings_sync": { "enabled": true },
                    "tab_size": 8,
                    "base_keymap": "Atom",
                }),
                Some(String::from("home")),
                Some((1, json!({ "tab_size": 8, "base_keymap": "Atom" }))),
            )
        );
    }

    #[gpui::test]
    async fn test_first_sync_preview_lists_at_most_200_changes(cx: &mut TestAppContext) {
        let (fs, _engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        let languages = (0..=MAX_CHANGE_LINES)
            .map(|index| (format!("Language{index:03}"), json!({ "tab_size": 2 })))
            .collect::<serde_json::Map<_, _>>();
        write_settings(&fs, json!({ "languages": languages })).await;
        enable_and_consent(&workspace, cx).await;

        let options = workspace.read_with(cx, |workspace, cx| {
            let modal = workspace.active_modal::<SettingsSyncDecisionModal>(cx)?;
            let options = &modal.read(cx).first_sync_options;
            Some(
                options
                    .iter()
                    .map(|option| {
                        (
                            option.choice,
                            option.local_changes.clone(),
                            option.remote_changes.clone(),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        });
        let mut uploads = (0..MAX_CHANGE_LINES)
            .map(|index| {
                SharedString::from(format!("add /languages/Language{index:03}/tab_size = 2"))
            })
            .collect::<Vec<_>>();
        uploads.push(SharedString::from("and 1 more"));
        assert_eq!(
            options,
            Some(vec![(FirstSyncChoice::ReplaceRemote, Vec::new(), uploads)])
        );
    }

    #[gpui::test]
    async fn test_rename_shows_the_trimmed_device_name(cx: &mut TestAppContext) {
        let (fs, _engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        let modal = open_status_modal(&workspace, cx);
        modal.update_in(cx, |modal, window, cx| {
            modal
                .label_editor
                .update(cx, |editor, cx| editor.set_text(" laptop ", window, cx));
            modal.rename_this_device(window, cx);
        });
        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, cx| {
                (
                    modal.this_host(cx).map(|host| host.label.clone()),
                    modal.label_editor.read(cx).text(cx),
                )
            }),
            (Some(String::from("laptop")), String::from("laptop"))
        );
    }

    #[gpui::test]
    async fn test_status_view_loads_the_devices_of_an_account_that_signs_in_while_the_sync_is_off(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        let modal = open_status_modal(&workspace, cx);
        let first_account = engine.read_with(cx, |engine, _| engine.account_id());
        let loaded_for_the_first_account =
            modal.read_with(cx, |modal, cx| modal.hosts_account_id(cx)) == first_account;
        let other_account = first_account.map(|account_id| account_id + 1);

        server.set_account(other_account, None);
        cx.update(|_, cx| cx.update_flags(true, Vec::new()));
        settle(cx);

        assert_eq!(
            (
                loaded_for_the_first_account,
                modal.read_with(cx, |modal, cx| modal.hosts_account_id(cx))
            ),
            (true, other_account)
        );
    }

    #[gpui::test]
    async fn test_status_view_operations_send_their_device_version_and_scope(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::<FakeSettingsSyncBackend>::default();
        let server = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "home");
        for _ in 0..2 {
            FakeSettingsSyncServer::in_group(Arc::clone(&backend), "work");
        }
        let (fs, _engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        for tab_size in [2, 4] {
            write_settings(
                &fs,
                json!({ "settings_sync": { "enabled": true }, "tab_size": tab_size }),
            )
            .await;
            settle(cx);
        }
        let modal = open_status_modal(&workspace, cx);
        let rows = modal.read_with(cx, |modal, _| modal.hosts.as_ref().unwrap().hosts.clone());
        let cloud_hosts = |cx: &mut VisualTestContext| {
            modal.read_with(cx, |modal, _| {
                let hosts = &modal.hosts.as_ref().unwrap().hosts;
                hosts
                    .iter()
                    .map(|host| format!("{} in {}", host.system_id, host.group_id))
                    .collect::<Vec<_>>()
            })
        };

        modal.update_in(cx, |modal, window, cx| {
            modal.remove_host(rows[2].clone(), window, cx)
        });
        answer_prompt("Remove", cx);
        assert_eq!(cloud_hosts(cx), ["system-0 in home", "system-1 in work"]);

        modal.update_in(cx, |modal, window, cx| {
            modal.move_host(rows[1].clone(), String::from("home"), window, cx)
        });
        answer_prompt("Move", cx);
        assert_eq!(
            modal.read_with(cx, |modal, _| modal.operation_error.clone()),
            Some(SharedString::from("The fake server does not move devices"))
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.restore_revision(2, window, cx)
        });
        answer_prompt("Restore", cx);
        assert_eq!(
            server.doc().map(|synced| (synced.version, synced.doc)),
            Some((4, json!({ "tab_size": 2 })))
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.erase(SyncedSettingsErasureScope::Group, window, cx)
        });
        answer_prompt("Erase", cx);
        assert_eq!(cloud_hosts(cx), ["system-0 in group-1", "system-1 in work"]);

        modal.update_in(cx, |modal, window, cx| {
            let work = SyncedSettingsGroupTarget::Existing {
                group_id: String::from("work"),
            };
            modal.move_this_device(work, String::from("Move this device?"), window, cx)
        });
        answer_prompt("Move", cx);
        assert_eq!(cloud_hosts(cx), ["system-1 in work", "system-0 in work"]);

        modal.update_in(cx, |modal, window, cx| {
            modal.erase(SyncedSettingsErasureScope::Account, window, cx)
        });
        answer_prompt("Erase All", cx);
        assert_eq!(cloud_hosts(cx), Vec::<String>::new());
    }

    #[gpui::test]
    async fn test_first_sync_inspect_full_diff_shows_untruncated_content_and_switches_sides(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::<FakeSettingsSyncBackend>::default();
        let other_device = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "home");
        let long_remote_value = format!("remote-{}", "r".repeat(MAX_VALUE_CHARS));
        let long_local_value = format!("local-{}", "l".repeat(MAX_VALUE_CHARS));
        let remote_languages = (0..=MAX_CHANGE_LINES)
            .map(|index| (format!("Language{index:03}"), json!({ "tab_size": 2 })))
            .collect::<serde_json::Map<_, _>>();
        let remote_doc = json!({
            "buffer_font_family": long_remote_value,
            "languages": remote_languages,
        });
        other_device.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 0,
            doc: remote_doc.clone(),
            updated_by_system_id: String::from("system-0"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });
        let server = FakeSettingsSyncServer::unregistered(backend);
        let (fs, _engine) = init_test(server, cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        let local_doc = json!({
            "tab_size": 2,
            "ui_font_family": long_local_value,
        });
        write_settings(&fs, local_doc.clone()).await;
        enable_and_consent(&workspace, cx).await;
        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.join_group(
                SyncedSettingsGroupTarget::Existing {
                    group_id: String::from("home"),
                },
                cx,
            )
        });
        settle(cx);

        let merged_doc = json!({
            "buffer_font_family": long_remote_value,
            "languages": remote_languages,
            "tab_size": 2,
            "ui_font_family": long_local_value,
        });
        let expected_local_before =
            format!("{}\n", serde_json::to_string_pretty(&local_doc).unwrap());
        let expected_remote_before =
            format!("{}\n", serde_json::to_string_pretty(&remote_doc).unwrap());
        let expected_merged = format!("{}\n", serde_json::to_string_pretty(&merged_doc).unwrap());

        let modal = decision_modal(&workspace, cx);
        let merge_summary = modal.read_with(cx, |modal, _| {
            let option = modal
                .first_sync_options
                .iter()
                .find(|option| option.choice == FirstSyncChoice::Merge)
                .unwrap();
            (
                option.local_changes.len(),
                option.local_changes.first().cloned(),
                option.local_changes.last().cloned(),
            )
        });
        assert_eq!(
            merge_summary,
            (
                MAX_CHANGE_LINES + 1,
                Some(SharedString::from(format!(
                    "add /buffer_font_family = {}",
                    format_sync_value(&json!(long_remote_value))
                ))),
                Some(SharedString::from("and 2 more")),
            )
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.inspect_full_diff(FirstSyncChoice::Merge, window, cx)
        });
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            (
                cx.debug_bounds("settings-sync-first-sync-diff-editor")
                    .map(|bounds| bounds.size.height > px(0.)),
                inspected_diff_contents(&modal, cx),
            ),
            (
                Some(true),
                Some((
                    DiffSide::Local,
                    Some(expected_local_before.clone()),
                    expected_merged.clone(),
                )),
            )
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.set_diff_side(DiffSide::Remote, window, cx)
        });
        settle(cx);
        assert_eq!(
            inspected_diff_contents(&modal, cx),
            Some((
                DiffSide::Remote,
                Some(expected_remote_before.clone()),
                expected_merged.clone(),
            ))
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.set_diff_side(DiffSide::Local, window, cx)
        });
        settle(cx);
        assert_eq!(
            inspected_diff_contents(&modal, cx),
            Some((
                DiffSide::Local,
                Some(expected_local_before.clone()),
                expected_merged,
            ))
        );

        modal.update_in(cx, |modal, window, cx| modal.close_full_diff(window, cx));
        assert_eq!(inspected_diff_contents(&modal, cx), None);

        modal.update_in(cx, |modal, window, cx| {
            modal.inspect_full_diff(FirstSyncChoice::ReplaceRemote, window, cx)
        });
        settle(cx);
        assert_eq!(
            inspected_diff_contents(&modal, cx),
            Some((
                DiffSide::Remote,
                Some(expected_remote_before),
                expected_local_before,
            ))
        );
    }

    #[gpui::test]
    async fn test_status_view_restore_revision_fetches_fresh_revision_by_version(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, _engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        write_settings(
            &fs,
            json!({
                "settings_sync": { "enabled": true },
                "tab_size": 2,
                "buffer_font_size": 14,
            }),
        )
        .await;
        settle(cx);
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 4 }),
        )
        .await;
        settle(cx);

        let modal = open_status_modal(&workspace, cx);
        let summary_v2 = modal.read_with(cx, |modal, _| {
            modal
                .history
                .as_ref()
                .unwrap()
                .revisions
                .iter()
                .find(|revision| revision.version == 2)
                .cloned()
                .unwrap()
        });
        server.set_revision(SyncedSettingsRevision {
            version: summary_v2.version,
            created_at: summary_v2.created_at,
            system_id: summary_v2.system_id,
            schema_epoch: summary_v2.schema_epoch,
            doc: json!({ "tab_size": 2 }),
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.restore_revision(2, window, cx)
        });
        answer_prompt("Restore", cx);
        assert_eq!(
            (
                read_settings(&fs).await,
                server.doc().map(|synced| (synced.version, synced.doc)),
            ),
            (
                json!({ "settings_sync": { "enabled": true }, "tab_size": 2 }),
                Some((4, json!({ "tab_size": 2 }))),
            )
        );
    }

    #[gpui::test]
    async fn test_status_view_conflict_details_and_show_all_toggles(cx: &mut TestAppContext) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;

        let long_remote_value = format!("remote-{}", "r".repeat(MAX_VALUE_CHARS));
        let long_local_value = format!("local-{}", "l".repeat(MAX_VALUE_CHARS));
        let remote_languages = (0..MAX_CHANGE_LINES)
            .map(|index| (format!("Language{index:03}"), json!({ "tab_size": 8 })))
            .collect::<serde_json::Map<_, _>>();
        let local_languages = (0..MAX_CHANGE_LINES)
            .map(|index| (format!("Language{index:03}"), json!({ "tab_size": 2 })))
            .collect::<serde_json::Map<_, _>>();
        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({
                "buffer_font_family": long_remote_value,
                "languages": remote_languages,
            }),
            ..synced
        });
        write_settings(
            &fs,
            json!({
                "settings_sync": { "enabled": true },
                "buffer_font_family": long_local_value,
                "languages": local_languages,
            }),
        )
        .await;
        settle(cx);

        let first_conflict = engine.read_with(cx, |engine, _| {
            let batch = engine.recent_conflicts().unwrap();
            assert_eq!(batch.conflicts.len(), MAX_CHANGE_LINES + 1);
            batch.conflicts[0].clone()
        });
        assert_eq!(
            (
                format_conflict_detail_value(first_conflict.remote.as_ref()),
                format_conflict_detail_value(first_conflict.local.as_ref()),
                format_conflict_detail_value(None),
            ),
            (
                format!("\"{long_remote_value}\""),
                format!("\"{long_local_value}\""),
                String::from("Removed"),
            )
        );

        let modal = open_status_modal(&workspace, cx);
        let conflict_visibility = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            (
                cx.debug_bounds("settings-sync-conflict-0").is_some(),
                cx.debug_bounds("settings-sync-conflict-200").is_some(),
                cx.debug_bounds("settings-sync-toggle-all-conflicts")
                    .is_some(),
                cx.debug_bounds("settings-sync-conflict-detail-0")
                    .map(|bounds| bounds.size.height > px(0.)),
                cx.debug_bounds("settings-sync-conflict-detail-200")
                    .map(|bounds| bounds.size.height > px(0.)),
            )
        };
        assert_eq!(conflict_visibility(cx), (true, false, true, None, None));

        modal.update(cx, |modal, cx| {
            modal.toggle_conflict_details("/buffer_font_family", cx)
        });
        assert_eq!(
            conflict_visibility(cx),
            (true, false, true, Some(true), None)
        );

        modal.update(cx, |modal, cx| {
            modal.toggle_conflict_details("/buffer_font_family", cx)
        });
        assert_eq!(conflict_visibility(cx), (true, false, true, None, None));

        modal.update(cx, |modal, cx| modal.toggle_show_all_conflicts(cx));
        assert_eq!(conflict_visibility(cx), (true, true, true, None, None));

        modal.update(cx, |modal, cx| {
            modal.toggle_conflict_details("/languages/Language199/tab_size", cx)
        });
        assert_eq!(
            conflict_visibility(cx),
            (true, true, true, None, Some(true))
        );

        modal.update(cx, |modal, cx| modal.toggle_show_all_conflicts(cx));
        assert_eq!(conflict_visibility(cx), (true, false, true, None, None));
    }

    #[gpui::test]
    async fn test_status_view_shows_live_updates_hint_when_on_and_websocket_disconnected(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, _engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        let live_updates_hint_shown = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.debug_bounds("settings-sync-live-updates-unavailable")
                .map(|bounds| bounds.size.height > px(0.))
        };

        let _modal = open_status_modal(&workspace, cx);
        server.set_websocket_connected(false);
        cx.run_until_parked();
        assert_eq!(live_updates_hint_shown(cx), None);

        server.set_websocket_connected(true);
        cx.run_until_parked();
        enable_and_consent(&workspace, cx).await;
        let _modal = open_status_modal(&workspace, cx);
        assert_eq!(live_updates_hint_shown(cx), None);

        server.set_websocket_connected(false);
        cx.run_until_parked();
        assert_eq!(live_updates_hint_shown(cx), Some(true));

        server.set_websocket_connected(true);
        cx.run_until_parked();
        assert_eq!(live_updates_hint_shown(cx), None);
    }

    #[gpui::test]
    async fn test_decision_modal_traps_focus_and_handles_full_diff_keyboard_navigation(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::<FakeSettingsSyncBackend>::default();
        let other_device = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "home");
        other_device.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 0,
            doc: json!({ "buffer_font_size": 16 }),
            updated_by_system_id: String::from("system-0"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });
        let server = FakeSettingsSyncServer::unregistered(backend);
        let (fs, _engine) = init_test(server, cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        write_settings(&fs, json!({ "tab_size": 2 })).await;
        enable_and_consent(&workspace, cx).await;
        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.join_group(
                SyncedSettingsGroupTarget::Existing {
                    group_id: String::from("home"),
                },
                cx,
            )
        });
        settle(cx);

        let modal = decision_modal(&workspace, cx);
        let modal_focus = modal.read_with(cx, |modal, _| modal.focus_handle.clone());
        let (forward_cycle, backward_cycle) = collect_modal_tab_cycles(&modal_focus, 6, cx);
        assert_eq!(forward_cycle.len(), 6);
        assert_eq!(
            backward_cycle,
            forward_cycle.iter().rev().cloned().collect::<Vec<_>>()
        );

        modal.update(cx, |modal, cx| {
            modal.operation_in_flight = true;
            cx.notify();
        });
        cx.update(|window, cx| {
            window.focus(&modal_focus, cx);
            window.draw(cx).clear(cx);
        });
        cx.dispatch_action(menu::SelectNext);
        assert_eq!(
            cx.update(|window, cx| (
                modal_focus.is_focused(window),
                modal_focus.contains_focused(window, cx),
            )),
            (true, true)
        );
        cx.dispatch_action(menu::SelectPrevious);
        assert_eq!(
            cx.update(|window, cx| (
                modal_focus.is_focused(window),
                modal_focus.contains_focused(window, cx),
            )),
            (true, true)
        );
        modal.update(cx, |modal, cx| {
            modal.operation_in_flight = false;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        modal.update_in(cx, |modal, window, cx| {
            modal.inspect_full_diff(FirstSyncChoice::Merge, window, cx)
        });
        settle(cx);
        cx.simulate_resize(size(px(1100.), px(420.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let modal_bounds = cx.debug_bounds("settings-sync-decision-modal").unwrap();
        let editor_bounds = cx
            .debug_bounds("settings-sync-first-sync-diff-editor")
            .unwrap();
        let (max_height, is_modal_focused) = cx.update(|window, cx| {
            (
                rems(28.).to_pixels(window.rem_size()),
                modal_focus.contains_focused(window, cx),
            )
        });
        assert!(is_modal_focused);
        assert!(editor_bounds.size.height < max_height);
        assert!(editor_bounds.bottom() <= modal_bounds.bottom());

        let (diff_editor_focus, diff_uses_modal_editing) = modal.read_with(cx, |modal, cx| {
            let editor = &modal.inspected_diff.as_ref().unwrap().editor;
            (editor.focus_handle(cx), editor.read(cx).use_modal_editing())
        });
        assert!(!diff_uses_modal_editing);
        let (diff_forward_cycle, diff_backward_cycle) =
            collect_modal_tab_cycles(&modal_focus, 6, cx);
        let editor_position = diff_forward_cycle
            .iter()
            .position(|handle| handle == &diff_editor_focus)
            .unwrap();
        assert_eq!(
            diff_backward_cycle,
            diff_forward_cycle.iter().rev().cloned().collect::<Vec<_>>()
        );

        cx.update(|window, cx| {
            window.focus(&diff_editor_focus, cx);
            window.draw(cx).clear(cx);
        });
        cx.dispatch_action(editor::actions::Tab);
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(diff_forward_cycle[(editor_position + 1) % diff_forward_cycle.len()].clone())
        );

        cx.update(|window, cx| {
            window.focus(&diff_editor_focus, cx);
            window.draw(cx).clear(cx);
        });
        cx.dispatch_action(editor::actions::Backtab);
        assert_eq!(
            cx.update(|window, cx| window.focused(cx)),
            Some(
                diff_forward_cycle
                    [(editor_position + diff_forward_cycle.len() - 1) % diff_forward_cycle.len()]
                .clone()
            )
        );

        cx.update(|window, cx| {
            window.focus(&diff_editor_focus, cx);
            window.draw(cx).clear(cx);
        });
        cx.dispatch_action(editor::actions::Cancel);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            (
                inspected_diff_contents(&modal, cx).is_some(),
                shown_decision(&workspace, cx).is_some(),
                cx.update(|window, cx| modal_focus.contains_focused(window, cx)),
            ),
            (false, true, true)
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.inspect_full_diff(FirstSyncChoice::ReplaceRemote, window, cx)
        });
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            cx.debug_bounds("settings-sync-first-sync-diff-unchanged"),
            None
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.set_diff_side(DiffSide::Local, window, cx)
        });
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(
            cx.debug_bounds("settings-sync-first-sync-diff-unchanged")
                .is_some()
        );

        cx.dispatch_action(menu::Cancel);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            (
                inspected_diff_contents(&modal, cx).is_some(),
                shown_decision(&workspace, cx).is_some(),
                cx.update(|window, cx| modal_focus.contains_focused(window, cx)),
            ),
            (false, true, true)
        );

        cx.dispatch_action(menu::Cancel);
        settle(cx);
        assert_eq!(shown_decision(&workspace, cx), None);
    }

    #[gpui::test]
    async fn test_status_modal_traps_focus_reaches_label_editor_and_prunes_conflicts(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;

        let long_remote_value = format!("remote-{}", "r".repeat(MAX_VALUE_CHARS));
        let long_local_value = format!("local-{}", "l".repeat(MAX_VALUE_CHARS));
        let remote_languages = (0..MAX_CHANGE_LINES)
            .map(|index| (format!("Language{index:03}"), json!({ "tab_size": 8 })))
            .collect::<serde_json::Map<_, _>>();
        let local_languages = (0..MAX_CHANGE_LINES)
            .map(|index| (format!("Language{index:03}"), json!({ "tab_size": 2 })))
            .collect::<serde_json::Map<_, _>>();
        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({
                "buffer_font_family": long_remote_value,
                "languages": remote_languages,
            }),
            ..synced
        });
        write_settings(
            &fs,
            json!({
                "settings_sync": { "enabled": true },
                "buffer_font_family": long_local_value,
                "languages": local_languages,
            }),
        )
        .await;
        settle(cx);

        let modal = open_status_modal(&workspace, cx);
        let (modal_focus, label_editor_focus) = modal.read_with(cx, |modal, cx| {
            (
                modal.focus_handle.clone(),
                modal.label_editor.focus_handle(cx),
            )
        });
        let expected_tab_stops = 1 + MAX_CHANGE_LINES * 2 + 1 + 3 + 2 + 2;
        let (forward_cycle, backward_cycle) =
            collect_modal_tab_cycles(&modal_focus, expected_tab_stops, cx);
        assert!(forward_cycle.contains(&label_editor_focus));
        assert_eq!(
            backward_cycle,
            forward_cycle.iter().rev().cloned().collect::<Vec<_>>()
        );

        modal.update(cx, |modal, cx| {
            modal.toggle_conflict_details("/buffer_font_family", cx);
            modal.toggle_conflict_details("/languages/Language000/tab_size", cx);
            modal.toggle_show_all_conflicts(cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let modal_bounds = cx.debug_bounds("settings-sync-status-modal").unwrap();
        let detail_bounds = cx.debug_bounds("settings-sync-conflict-detail-0").unwrap();
        assert!(detail_bounds.left() >= modal_bounds.left());
        assert!(detail_bounds.right() <= modal_bounds.right());

        let first_path = engine.read_with(cx, |engine, _| {
            engine.recent_conflicts().unwrap().conflicts[0].path.clone()
        });
        engine
            .update(cx, |engine, cx| engine.revert_conflicts(&[first_path], cx))
            .await
            .unwrap();
        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.expanded_conflicts.iter().cloned().collect::<Vec<_>>(),
                modal.show_all_conflicts,
            )),
            (vec![String::from("/languages/Language000/tab_size")], false,)
        );

        let remaining_paths = engine.read_with(cx, |engine, _| {
            engine
                .recent_conflicts()
                .unwrap()
                .conflicts
                .iter()
                .map(|conflict| conflict.path.clone())
                .collect::<Vec<_>>()
        });
        engine
            .update(cx, |engine, cx| {
                engine.revert_conflicts(&remaining_paths, cx)
            })
            .await
            .unwrap();
        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.expanded_conflicts.is_empty(),
                modal.show_all_conflicts,
            )),
            (true, false)
        );
    }

    #[gpui::test]
    async fn test_open_status_works_when_feature_flag_is_disabled_on_cold_start(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        server.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 0,
            doc: json!({ "tab_size": 4 }),
            updated_by_system_id: String::from("system-0"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });
        let (fs, _engine) = init_test_with_flag(server.clone(), false, cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        assert!(!cx.update(|_, cx| cx.has_flag::<SettingsSyncFeatureFlag>()));

        cx.update(|window, _| window.activate_window());
        cx.dispatch_action(OpenStatus);
        settle(cx);

        let modal = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<SettingsSyncStatusModal>(cx)
            })
            .unwrap();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        assert!(cx.debug_bounds("settings-sync-feature-disabled").is_some());
        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.hosts_loading || modal.history_loading,
                modal.hosts_load_error.clone(),
                modal.history_load_error.clone(),
                modal.hosts.is_some(),
                modal.history.is_none(),
            )),
            (false, None, None, true, true)
        );
        assert_eq!(server.list_history_calls(), 0);

        let erase_account = cx.debug_bounds("settings-sync-erase-account").unwrap();
        cx.simulate_click(erase_account.center(), Modifiers::none());
        answer_prompt("Erase All", cx);

        assert_eq!(
            modal.read_with(cx, |modal, _| modal.operation_error.clone()),
            None
        );
        assert_eq!(server.doc(), None);
    }

    #[gpui::test]
    async fn test_status_modal_erases_server_group_when_local_state_is_stale_and_hides_group_erase_when_unregistered(
        cx: &mut TestAppContext,
    ) {
        {
            let backend = Arc::<FakeSettingsSyncBackend>::default();
            let other_in_a = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "group-a");
            other_in_a.set_doc(SyncedSettings {
                version: 1,
                schema_epoch: 0,
                doc: json!({ "tab_size": 2 }),
                updated_by_system_id: String::from("system-0"),
                provenance: BTreeMap::new(),
                last_redaction_version: 0,
                tombstone_floor_version: 0,
            });
            let server = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "group-b");
            server.set_doc(SyncedSettings {
                version: 1,
                schema_epoch: 0,
                doc: json!({ "tab_size": 8 }),
                updated_by_system_id: String::from("system-1"),
                provenance: BTreeMap::new(),
                last_redaction_version: 0,
                tombstone_floor_version: 0,
            });
            let (fs, engine) = init_test(server.clone(), cx).await;
            let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
            write_persisted_state(&fs, account_id, Some("group-a")).await;
            let (workspace, visual_cx) = add_workspace(&fs, cx).await;

            let modal = open_status_modal(&workspace, visual_cx);
            visual_cx.update(|window, cx| window.draw(cx).clear(cx));

            assert_eq!(
                engine.read_with(visual_cx, |engine, _| {
                    engine.state().and_then(|state| state.group_id.clone())
                }),
                Some(String::from("group-a"))
            );
            assert_eq!(
                modal.read_with(visual_cx, |modal, cx| modal.current_group_id(cx)),
                Some(String::from("group-b"))
            );

            modal.update_in(visual_cx, |modal, window, cx| modal.reload(window, cx));
            assert_eq!(
                modal.read_with(visual_cx, |modal, cx| (
                    modal.hosts_loading,
                    modal.current_group_id(cx),
                )),
                (true, Some(String::from("group-a")))
            );
            settle(visual_cx);
            assert_eq!(
                modal.read_with(visual_cx, |modal, cx| (
                    modal.hosts_loading,
                    modal.current_group_id(cx),
                )),
                (false, Some(String::from("group-b")))
            );

            let erase_group = visual_cx.debug_bounds("settings-sync-erase-group").unwrap();
            visual_cx.simulate_click(erase_group.center(), Modifiers::none());
            answer_prompt("Erase", visual_cx);

            assert_eq!(
                (
                    modal.read_with(visual_cx, |modal, _| modal.operation_error.clone()),
                    server.doc(),
                    other_in_a.doc().map(|synced| synced.doc),
                ),
                (None, None, Some(json!({ "tab_size": 2 })))
            );
        }

        let unregistered_backend = Arc::<FakeSettingsSyncBackend>::default();
        FakeSettingsSyncServer::in_group(Arc::clone(&unregistered_backend), "group-a");
        let unregistered_server = FakeSettingsSyncServer::unregistered(unregistered_backend);
        let (unregistered_fs, unregistered_engine) = init_test(unregistered_server, cx).await;
        let account_id =
            unregistered_engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        write_persisted_state(&unregistered_fs, account_id, Some("group-a")).await;
        let (unregistered_workspace, visual_cx) = add_workspace(&unregistered_fs, cx).await;

        let unregistered_modal = open_status_modal(&unregistered_workspace, visual_cx);
        visual_cx.update(|window, cx| window.draw(cx).clear(cx));

        assert_eq!(
            unregistered_engine.read_with(visual_cx, |engine, _| {
                engine.state().and_then(|state| state.group_id.clone())
            }),
            Some(String::from("group-a"))
        );
        assert_eq!(
            unregistered_modal.read_with(visual_cx, |modal, cx| modal.current_group_id(cx)),
            None
        );
        assert_eq!(visual_cx.debug_bounds("settings-sync-erase-group"), None);
        assert!(
            visual_cx
                .debug_bounds("settings-sync-erase-account")
                .is_some()
        );
    }

    #[gpui::test]
    async fn test_status_modal_reverse_focus_wrap_and_scroll_reveal_past_4096_tab_stops(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, _engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(560.)));
        enable_and_consent(&workspace, cx).await;

        const CONFLICT_COUNT: usize = 2100;
        let remote_languages = (0..CONFLICT_COUNT)
            .map(|index| (format!("Language{index:04}"), json!({ "tab_size": 8 })))
            .collect::<serde_json::Map<_, _>>();
        let local_languages = (0..CONFLICT_COUNT)
            .map(|index| (format!("Language{index:04}"), json!({ "tab_size": 2 })))
            .collect::<serde_json::Map<_, _>>();
        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({ "languages": remote_languages }),
            ..synced
        });
        write_settings(
            &fs,
            json!({
                "settings_sync": { "enabled": true },
                "languages": local_languages,
            }),
        )
        .await;
        settle(cx);

        let modal = open_status_modal(&workspace, cx);
        modal.update(cx, |modal, cx| modal.toggle_show_all_conflicts(cx));
        let (modal_focus, scroll_handle) = modal.read_with(cx, |modal, _| {
            (modal.focus_handle.clone(), modal.scroll_handle.clone())
        });
        cx.update(|window, cx| {
            window.focus(&modal_focus, cx);
            window.draw(cx).clear(cx);
        });
        assert_eq!(scroll_handle.offset().y, px(0.));
        assert!(scroll_handle.max_offset().y > px(0.));

        cx.dispatch_action(menu::SelectPrevious);
        let last_from_root = cx.update(|window, cx| {
            assert!(modal_focus.contains_focused(window, cx));
            assert!(!modal_focus.is_focused(window));
            window.focused(cx).unwrap()
        });
        let raw_next_escaped = cx.update(|window, cx| {
            window.focus(&last_from_root, cx);
            window.focus_next(cx);
            let escaped = !modal_focus.contains_focused(window, cx);
            window.focus(&last_from_root, cx);
            escaped
        });
        assert!(raw_next_escaped);

        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let erase_account_bounds = cx.debug_bounds("settings-sync-erase-account").unwrap();
        assert!(scroll_handle.offset().y < px(0.));
        assert_eq!(
            scroll_handle.bounds().intersect(&erase_account_bounds),
            erase_account_bounds
        );

        cx.dispatch_action(menu::SelectNext);
        let first_control = cx.update(|window, cx| {
            assert!(modal_focus.contains_focused(window, cx));
            assert!(!modal_focus.is_focused(window));
            window.focused(cx).unwrap()
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let status_buttons_bounds = cx.debug_bounds("settings-sync-status-buttons").unwrap();
        assert_eq!(
            scroll_handle.bounds().intersect(&status_buttons_bounds),
            status_buttons_bounds
        );

        cx.dispatch_action(menu::SelectPrevious);
        let wrapped_from_first = cx.update(|window, cx| window.focused(cx));
        assert_eq!(wrapped_from_first, Some(last_from_root));
        assert_ne!(wrapped_from_first, Some(first_control));
    }

    #[gpui::test]
    async fn test_status_modal_restore_allowed_when_failing_and_blocked_on_update_required(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        for tab_size in [2, 4] {
            write_settings(
                &fs,
                json!({ "settings_sync": { "enabled": true }, "tab_size": tab_size }),
            )
            .await;
            settle(cx);
        }

        server.set_push_failure(Some(StatusCode::PAYLOAD_TOO_LARGE));
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 8 }),
        )
        .await;
        settle(cx);

        let modal = open_status_modal(&workspace, cx);
        assert_eq!(
            (
                engine.read_with(cx, |engine, cx| engine.activity(cx)),
                modal.read_with(cx, |modal, cx| modal.can_restore_history(cx)),
            ),
            (SyncActivity::Failing, true)
        );

        let revision_version = modal.read_with(cx, |modal, _| {
            modal.history.as_ref().unwrap().revisions[0].version
        });
        modal.update_in(cx, |modal, window, cx| {
            modal.restore_revision(revision_version, window, cx);
        });
        cx.run_until_parked();

        server.set_push_failure(None);
        server.set_doc(SyncedSettings {
            version: 10,
            schema_epoch: u64::MAX,
            doc: json!({ "tab_size": 4 }),
            updated_by_system_id: String::from("other"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });
        engine.update(cx, |engine, cx| engine.retry(cx));
        settle(cx);
        answer_prompt("Restore", cx);
        assert_eq!(
            (
                engine.read_with(cx, |engine, cx| (
                    engine.activity(cx),
                    engine.update_required_notified(),
                )),
                modal.read_with(cx, |modal, cx| (
                    modal.can_restore_history(cx),
                    modal.operation_error.clone(),
                )),
                read_settings(&fs).await["tab_size"].clone(),
            ),
            (
                (SyncActivity::Failing, true),
                (
                    false,
                    Some(SharedString::from(
                        "Settings sync is not ready to restore history; restore cancelled",
                    )),
                ),
                json!(8),
            )
        );
        modal.update_in(cx, |modal, window, cx| {
            modal.restore_revision(revision_version, window, cx);
        });
        assert!(!modal.read_with(cx, |modal, _| modal.operation_in_flight));
    }

    #[gpui::test]
    async fn test_status_modal_version_churn_keeps_hosts_and_erasure_available(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, _engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 2 }),
        )
        .await;
        settle(cx);

        let modal = open_status_modal(&workspace, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        modal.update_in(cx, |modal, window, cx| modal.reload_history(window, cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.hosts_loading,
                modal.history_loading,
                modal.hosts.is_some(),
            )),
            (false, true, true)
        );
        let erase_group = cx.debug_bounds("settings-sync-erase-group").unwrap();
        cx.simulate_click(erase_group.center(), Modifiers::none());
        answer_prompt("Erase", cx);
        assert_eq!(server.doc(), None);
    }

    #[gpui::test]
    async fn test_status_modal_account_switch_immediately_invalidates_metadata(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 2 }),
        )
        .await;
        settle(cx);

        let modal = open_status_modal(&workspace, cx);
        let first_account = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        assert_eq!(
            modal.read_with(cx, |modal, cx| (
                modal.hosts_for_current_account(cx).is_some(),
                modal.history_for_current_account(cx).is_some(),
            )),
            (true, true)
        );

        modal.update_in(cx, |modal, window, cx| modal.reload(window, cx));
        assert_eq!(
            modal.read_with(cx, |modal, _| (modal.hosts_loading, modal.history_loading)),
            (true, true)
        );

        let next_account = first_account + 1;
        server.set_account(Some(next_account), None);
        engine.update(cx, |_, cx| cx.notify());
        assert_eq!(
            modal.read_with(cx, |modal, cx| (
                modal.hosts.is_none(),
                modal.history.is_none(),
                modal.hosts_for_current_account(cx).is_none(),
                modal.history_for_current_account(cx).is_none(),
            )),
            (true, true, true, true)
        );

        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, cx| modal.hosts_account_id(cx)),
            Some(next_account)
        );
    }

    #[gpui::test]
    async fn test_status_modal_run_operation_tracks_prompt_lifecycle(cx: &mut TestAppContext) {
        let (fs, _engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        let modal = open_status_modal(&workspace, cx);
        let started = Arc::new(Mutex::new(0usize));

        modal.update_in(cx, |modal, window, cx| {
            let started = Arc::clone(&started);
            modal.run_operation(
                Some(Confirmation {
                    message: String::from("Proceed?"),
                    detail: String::from("Detail"),
                    confirm: "Confirm",
                }),
                window,
                cx,
                move |_, _| {
                    *started.lock() += 1;
                    Task::ready(Ok(()))
                },
            );
        });
        cx.run_until_parked();
        assert!(modal.read_with(cx, |modal, _| modal.operation_in_flight));

        modal.update_in(cx, |modal, window, cx| {
            let started = Arc::clone(&started);
            modal.run_operation(None, window, cx, move |_, _| {
                *started.lock() += 1;
                Task::ready(Ok(()))
            });
        });
        cx.run_until_parked();
        assert_eq!(*started.lock(), 0);

        answer_prompt("Cancel", cx);
        assert_eq!(
            (
                modal.read_with(cx, |modal, _| modal.operation_in_flight),
                *started.lock(),
            ),
            (false, 0)
        );

        modal.update_in(cx, |modal, window, cx| {
            let started = Arc::clone(&started);
            modal.run_operation(
                Some(Confirmation {
                    message: String::from("Proceed?"),
                    detail: String::from("Detail"),
                    confirm: "Confirm",
                }),
                window,
                cx,
                move |_, _| {
                    *started.lock() += 1;
                    Task::ready(Ok(()))
                },
            );
        });
        cx.run_until_parked();
        drop(modal);
        workspace.update_in(cx, SettingsSyncStatusModal::toggle);
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_modal::<SettingsSyncStatusModal>(cx)
                .is_none()
        }));
        answer_prompt("Confirm", cx);
        assert_eq!(*started.lock(), 0);
    }

    #[gpui::test]
    async fn test_status_modal_confirm_in_label_editor_respects_hosts_loading(
        cx: &mut TestAppContext,
    ) {
        let (fs, _engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        let modal = open_status_modal(&workspace, cx);
        let original_label = modal
            .read_with(cx, |modal, cx| {
                modal.this_host(cx).map(|host| host.label.clone())
            })
            .unwrap();
        cx.update(|window, cx| window.draw(cx).clear(cx));

        modal.update_in(cx, |modal, window, cx| {
            modal.reload_hosts(window, cx);
            modal.label_editor.update(cx, |editor, cx| {
                editor.set_text("   ", window, cx);
                window.focus(&editor.focus_handle(cx), cx);
            });
        });
        assert!(modal.read_with(cx, |modal, _| modal.hosts_loading));

        cx.dispatch_action(menu::Confirm);
        assert_eq!(
            modal.read_with(cx, |modal, cx| (
                modal.operation_in_flight,
                modal.operation_error.clone(),
                modal.label_editor.read(cx).text(cx),
            )),
            (false, None, String::from("   "))
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.reload_hosts(window, cx);
            modal
                .label_editor
                .update(cx, |editor, cx| editor.set_text(" new-name ", window, cx));
        });
        assert!(modal.read_with(cx, |modal, _| modal.hosts_loading));

        cx.dispatch_action(menu::Confirm);
        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, cx| (
                modal.this_host(cx).map(|host| host.label.clone()),
                modal.label_editor.read(cx).text(cx),
            )),
            (Some(original_label), String::from(" new-name "))
        );

        cx.dispatch_action(menu::Confirm);
        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, cx| (
                modal.this_host(cx).map(|host| host.label.clone()),
                modal.label_editor.read(cx).text(cx),
            )),
            (Some(String::from("new-name")), String::from("new-name"))
        );
    }

    #[gpui::test]
    async fn test_status_modal_sign_out_clears_metadata_without_errors(cx: &mut TestAppContext) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 2 }),
        )
        .await;
        settle(cx);

        let modal = open_status_modal(&workspace, cx);
        assert_eq!(
            modal.read_with(cx, |modal, cx| (
                modal.hosts_for_current_account(cx).is_some(),
                modal.history_for_current_account(cx).is_some(),
            )),
            (true, true)
        );

        server.set_account(None, None);
        engine.update(cx, |_, cx| cx.notify());
        settle(cx);

        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.hosts.is_none(),
                modal.history.is_none(),
                modal.hosts_loading,
                modal.history_loading,
                modal.hosts_load_error.clone(),
                modal.history_load_error.clone(),
            )),
            (true, true, false, false, None, None)
        );

        modal.update_in(cx, |modal, window, cx| modal.reload(window, cx));
        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.hosts_loading,
                modal.history_loading,
                modal.hosts_load_error.clone(),
                modal.history_load_error.clone(),
            )),
            (false, false, None, None)
        );
    }

    #[gpui::test]
    async fn test_move_confirmations_abort_when_group_changes_while_prompt_is_open(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::<FakeSettingsSyncBackend>::default();
        let server = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "home");
        FakeSettingsSyncServer::in_group(Arc::clone(&backend), "work");
        FakeSettingsSyncServer::in_group(Arc::clone(&backend), "other");
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;

        let modal = open_status_modal(&workspace, cx);
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        let work_host = modal.read_with(cx, |modal, _| {
            modal
                .hosts
                .as_ref()
                .unwrap()
                .hosts
                .iter()
                .find(|host| host.group_id == "work")
                .cloned()
                .unwrap()
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.move_host(work_host, String::from("home"), window, cx);
        });
        cx.run_until_parked();

        engine
            .update(cx, |engine, cx| {
                engine.join_group(
                    account_id,
                    SyncedSettingsGroupTarget::Existing {
                        group_id: String::from("other"),
                    },
                    String::from("this-host"),
                    Some(String::from("home")),
                    cx,
                )
            })
            .await
            .unwrap();
        settle(cx);

        answer_prompt("Move", cx);
        assert_eq!(
            (
                modal.read_with(cx, |modal, _| modal.operation_error.clone()),
                server.group_id(),
            ),
            (
                Some(SharedString::from(
                    "This device's sync group changed; move cancelled",
                )),
                Some(String::from("other")),
            )
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.move_this_device(
                SyncedSettingsGroupTarget::Existing {
                    group_id: String::from("work"),
                },
                String::from("Move this device to work?"),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        engine
            .update(cx, |engine, cx| {
                engine.join_group(
                    account_id,
                    SyncedSettingsGroupTarget::Existing {
                        group_id: String::from("home"),
                    },
                    String::from("this-host"),
                    Some(String::from("other")),
                    cx,
                )
            })
            .await
            .unwrap();
        settle(cx);

        answer_prompt("Move", cx);
        assert_eq!(
            (
                modal.read_with(cx, |modal, _| modal.operation_error.clone()),
                server.group_id(),
            ),
            (
                Some(SharedString::from(
                    "This device's sync group changed; move cancelled",
                )),
                Some(String::from("home")),
            )
        );

        let this_host = modal.read_with(cx, |modal, cx| modal.this_host(cx).cloned().unwrap());
        modal.update_in(cx, |modal, window, cx| {
            modal.move_this_device(
                SyncedSettingsGroupTarget::Existing {
                    group_id: String::from("work"),
                },
                String::from("Move this device to work?"),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        engine
            .update(cx, |engine, cx| {
                engine.update_host(
                    account_id,
                    this_host.system_id,
                    UpdateSyncedSettingsHostBody {
                        label: Some(String::from("Renamed Remotely")),
                        group: None,
                        expected_device_id: this_host.id,
                        expected_current_group_id: None,
                    },
                    cx,
                )
            })
            .await
            .unwrap();
        settle(cx);

        answer_prompt("Move", cx);
        assert_eq!(
            (
                server.group_id(),
                modal.read_with(cx, |modal, cx| {
                    modal.this_host(cx).map(|host| host.label.clone())
                }),
            ),
            (
                Some(String::from("work")),
                Some(String::from("Renamed Remotely")),
            )
        );
    }

    #[gpui::test]
    async fn test_metadata_load_retries_on_reconnect_without_duplicate_in_flight_fetches(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 2 }),
        )
        .await;
        settle(cx);

        server.set_websocket_connected(false);
        server.set_fetch_failure(Some(StatusCode::BAD_GATEWAY));
        settle(cx);
        let modal = open_status_modal(&workspace, cx);
        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.history.is_none(),
                modal.history_loaded_for.is_none(),
                modal.history_load_error.is_some(),
            )),
            (true, true, true)
        );
        let calls_after_failure = server.list_history_calls();

        server.set_fetch_failure(None);
        server.set_websocket_connected(true);
        settle(cx);
        assert_eq!(
            (
                modal.read_with(cx, |modal, _| (
                    modal.history.is_some(),
                    modal.history_loaded_for.is_some(),
                    modal.history_load_error.clone(),
                )),
                server.list_history_calls(),
            ),
            ((true, true, None), calls_after_failure + 1)
        );

        let calls_before_in_flight = server.list_history_calls();
        modal.update_in(cx, |modal, window, cx| {
            modal.history_loaded_for = None;
            modal.history_load_error = Some(SharedString::from("Could not load history: offline"));
            modal.reload_history(window, cx);
        });
        assert!(modal.read_with(cx, |modal, _| {
            modal.history_loading && modal.history_load_error.is_some()
        }));
        engine.update(cx, |_, cx| cx.notify());
        settle(cx);
        assert_eq!(
            (
                modal.read_with(cx, |modal, _| (
                    modal.history_loading,
                    modal.history_load_error.clone(),
                    modal.history_loaded_for.is_some(),
                )),
                server.list_history_calls(),
            ),
            ((false, None, true), calls_before_in_flight + 1)
        );

        server.set_websocket_connected(false);
        settle(cx);
        modal.update(cx, |modal, _| {
            modal.hosts = None;
            modal.hosts_loaded_for = None;
            modal.hosts_load_error = Some(SharedString::from("Could not load devices: offline"));
        });
        server.set_websocket_connected(true);
        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.hosts.is_some(),
                modal.hosts_loaded_for.is_some(),
                modal.hosts_load_error.clone(),
            )),
            (true, true, None)
        );
    }

    #[gpui::test]
    async fn test_group_erasure_uses_live_server_membership_after_feature_flag_revocation(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::<FakeSettingsSyncBackend>::default();
        let other_in_a = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "group-a");
        other_in_a.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 0,
            doc: json!({ "tab_size": 2 }),
            updated_by_system_id: String::from("system-0"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });
        let server = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "group-b");
        server.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 0,
            doc: json!({ "tab_size": 8 }),
            updated_by_system_id: String::from("system-1"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });
        let (fs, engine) = init_test_with_flag(server.clone(), false, cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        write_persisted_state(&fs, account_id, Some("group-a")).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;

        let modal = open_status_modal(&workspace, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));

        assert_eq!(
            modal.read_with(cx, |modal, cx| (
                modal.current_group_id(cx),
                modal.history.is_none(),
            )),
            (Some(String::from("group-b")), true)
        );
        assert_eq!(server.list_history_calls(), 0);

        let erase_group = cx.debug_bounds("settings-sync-erase-group").unwrap();
        cx.simulate_click(erase_group.center(), Modifiers::none());
        answer_prompt("Erase", cx);

        assert_eq!(
            (
                modal.read_with(cx, |modal, _| modal.operation_error.clone()),
                server.doc(),
                other_in_a.doc().map(|synced| synced.doc),
            ),
            (None, None, Some(json!({ "tab_size": 2 })))
        );
    }

    #[gpui::test]
    async fn test_consent_backdrop_dismiss_turns_sync_off_and_disclosure_mentions_client_ban(
        cx: &mut TestAppContext,
    ) {
        let (fs, engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(560.)));

        turn_sync_on(cx).await;
        assert_eq!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::Consent { account_id })
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            CONSENT_SYSTEM_ID_DISCLOSURE,
            concat!(
                "Zed identifies this device by its existing per-machine system ID, ",
                "the same ID used for telemetry and client-ban enforcement."
            )
        );
        assert!(cx.debug_bounds(CONSENT_SYSTEM_ID_DISCLOSURE).is_some());

        cx.simulate_click(point(px(2.), px(2.)), Modifiers::none());
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                engine.read_with(cx, |engine, _| engine.pending_decision().cloned()),
                has_notification::<SettingsSyncDecisionNotification>(&workspace, cx),
                read_settings(&fs).await,
            ),
            (
                None,
                None,
                false,
                json!({ "settings_sync": { "enabled": false } }),
            )
        );

        enable_and_consent(&workspace, cx).await;
        let _status_modal = open_status_modal(&workspace, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_click(point(px(2.), px(2.)), Modifiers::none());
        settle(cx);
        assert_eq!(
            (
                workspace.read_with(cx, |workspace, cx| {
                    workspace
                        .active_modal::<SettingsSyncStatusModal>(cx)
                        .is_some()
                }),
                read_settings(&fs).await,
            ),
            (false, json!({ "settings_sync": { "enabled": true } }))
        );
    }

    #[gpui::test]
    async fn test_conflict_notifications_cannot_be_silenced_for_future_batches(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;

        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({ "tab_size": 8 }),
            ..synced
        });
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 2 }),
        )
        .await;
        settle(cx);
        assert!(has_notification::<SettingsSyncConflictsNotification>(
            &workspace, cx
        ));

        cx.update(|window, cx| {
            let focus = workspace.focus_handle(cx);
            window.focus(&focus, cx);
        });
        cx.dispatch_action(SuppressNotification);
        settle(cx);
        assert!(!has_notification::<SettingsSyncConflictsNotification>(
            &workspace, cx
        ));

        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({ "tab_size": 6 }),
            ..synced
        });
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 4 }),
        )
        .await;
        settle(cx);
        assert!(has_notification::<SettingsSyncConflictsNotification>(
            &workspace, cx
        ));

        let paths = engine.read_with(cx, |engine, _| {
            engine
                .recent_conflicts()
                .unwrap()
                .conflicts
                .iter()
                .map(|conflict| conflict.path.clone())
                .collect::<Vec<_>>()
        });
        engine
            .update(cx, |engine, cx| engine.revert_conflicts(&paths, cx))
            .await
            .unwrap();
        settle(cx);
        assert!(!has_notification::<SettingsSyncConflictsNotification>(
            &workspace, cx
        ));
    }

    #[gpui::test]
    async fn test_repeated_conflicts_pause_notification_and_status_modal_retry(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(560.)));
        enable_and_consent(&workspace, cx).await;

        server.set_fetch_failure(Some(StatusCode::BAD_GATEWAY));
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 2 }),
        )
        .await;
        settle(cx);
        assert_eq!(
            (
                has_notification::<SettingsSyncFailedNotification>(&workspace, cx),
                has_notification::<SettingsSyncPausedNotification>(&workspace, cx),
            ),
            (true, false)
        );

        server.set_fetch_failure(None);
        server.other_devices_win_the_next_pushes(3);
        engine.update(cx, |engine, cx| engine.retry(cx));
        settle(cx);
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            (
                engine.read_with(cx, |engine, cx| (
                    engine.pause_reason(),
                    engine.activity(cx)
                )),
                has_notification::<SettingsSyncPausedNotification>(&workspace, cx),
                has_notification::<SettingsSyncFailedNotification>(&workspace, cx),
                cx.debug_bounds(
                    "Settings sync is paused after repeated remote changes. Retry when ready."
                )
                .map(|bounds| bounds.size.height > px(0.)),
            ),
            (
                (
                    Some(PauseReason::RepeatedConflicts),
                    SyncActivity::Paused(PauseReason::RepeatedConflicts),
                ),
                true,
                false,
                Some(true),
            )
        );

        let modal = open_status_modal(&workspace, cx);
        let (modal_focus, label_editor_focus) = modal.read_with(cx, |modal, cx| {
            (
                modal.focus_handle.clone(),
                modal.label_editor.focus_handle(cx),
            )
        });
        cx.update(|window, cx| {
            window.focus(&modal_focus, cx);
            window.draw(cx).clear(cx);
        });
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::SelectNext);
        let second_stop_while_paused = cx.update(|window, cx| window.focused(cx));

        modal.update_in(cx, |modal, window, cx| modal.retry(window, cx));
        settle(cx);
        cx.update(|window, cx| {
            window.focus(&modal_focus, cx);
            window.draw(cx).clear(cx);
        });
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::SelectNext);
        let second_stop_after_retry = cx.update(|window, cx| window.focused(cx));
        assert_eq!(
            (
                second_stop_while_paused.is_some()
                    && second_stop_while_paused != Some(label_editor_focus.clone()),
                second_stop_after_retry == Some(label_editor_focus),
                engine.read_with(cx, |engine, cx| (
                    engine.pause_reason(),
                    engine.activity(cx)
                )),
                has_notification::<SettingsSyncPausedNotification>(&workspace, cx),
                server.doc().map(|synced| synced.doc),
                read_settings(&fs).await,
            ),
            (
                true,
                true,
                (None, SyncActivity::On),
                false,
                Some(json!({ "tab_size": 2 })),
                json!({ "settings_sync": { "enabled": true }, "tab_size": 2 }),
            )
        );
    }

    #[gpui::test]
    async fn test_move_host_aborts_on_remote_membership_change_via_live_list_hosts(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::<FakeSettingsSyncBackend>::default();
        let server = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "home");
        let work_server = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "work");
        FakeSettingsSyncServer::in_group(Arc::clone(&backend), "other");
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;

        let modal = open_status_modal(&workspace, cx);
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        let work_host = modal.read_with(cx, |modal, _| {
            modal
                .hosts
                .as_ref()
                .unwrap()
                .hosts
                .iter()
                .find(|host| host.group_id == "work")
                .cloned()
                .unwrap()
        });

        modal.update_in(cx, |modal, window, cx| {
            modal.move_host(work_host, String::from("home"), window, cx);
        });
        cx.run_until_parked();

        server.set_account(Some(account_id), Some("other"));
        assert_eq!(
            (
                engine.read_with(cx, |engine, _| {
                    engine.state().and_then(|state| state.group_id.clone())
                }),
                modal.read_with(cx, |modal, cx| {
                    modal.this_host(cx).map(|host| host.group_id.clone())
                }),
            ),
            (Some(String::from("home")), Some(String::from("home")))
        );

        answer_prompt("Move", cx);
        assert_eq!(
            (
                modal.read_with(cx, |modal, _| modal.operation_error.clone()),
                work_server.group_id(),
                server.group_id(),
                modal.read_with(cx, |modal, cx| {
                    modal.this_host(cx).map(|host| host.group_id.clone())
                }),
            ),
            (
                Some(SharedString::from(
                    "This device's sync group changed; move cancelled",
                )),
                Some(String::from("work")),
                Some(String::from("other")),
                Some(String::from("other")),
            )
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.move_this_device(
                SyncedSettingsGroupTarget::Existing {
                    group_id: String::from("work"),
                },
                String::from("Move this device to work?"),
                window,
                cx,
            );
        });
        cx.run_until_parked();

        work_server.set_account(Some(account_id), Some("other"));
        answer_prompt("Move", cx);
        assert_eq!(
            (
                modal.read_with(cx, |modal, _| modal.operation_error.clone()),
                server.group_id(),
            ),
            (
                Some(SharedString::from(
                    "Destination sync group no longer exists; move cancelled",
                )),
                Some(String::from("other")),
            )
        );
    }

    #[gpui::test]
    async fn test_consent_dismiss_with_failing_settings_write_shows_error_then_escapes(
        cx: &mut TestAppContext,
    ) {
        let (fs, engine) = init_test(FakeSettingsSyncServer::new(), cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(560.)));
        turn_sync_on(cx).await;
        assert_eq!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::Consent { account_id })
        );

        let state_file_path = PathBuf::from("/settings_sync/state.json");
        fs.set_write_error(&state_file_path, Some("state read-only"));
        decision_modal(&workspace, cx).update(cx, |modal, cx| modal.accept_consent(cx));
        settle(cx);
        assert_eq!(
            decision_modal(&workspace, cx).read_with(cx, |modal, _| (
                modal.error.is_some(),
                modal.turn_off_failed,
            )),
            (true, false)
        );
        cx.dispatch_action(menu::Cancel);
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                has_notification::<SettingsSyncDecisionNotification>(&workspace, cx),
                engine.read_with(cx, |engine, cx| engine.activity(cx)),
            ),
            (None, false, SyncActivity::Off)
        );
        fs.set_write_error(&state_file_path, None);

        turn_sync_on(cx).await;
        assert_eq!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::Consent { account_id })
        );

        fs.set_write_error(paths::settings_file(), Some("permission denied"));
        cx.dispatch_action(menu::Cancel);
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                decision_modal(&workspace, cx).read_with(cx, |modal, _| modal.error.is_some()),
            ),
            (Some(PendingDecision::Consent { account_id }), true)
        );

        cx.dispatch_action(menu::Cancel);
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                has_notification::<SettingsSyncDecisionNotification>(&workspace, cx),
            ),
            (None, true)
        );

        cx.update(|window, cx| {
            open_decision_modal(engine.clone(), Some(window.window_handle()), cx)
        });
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_click(point(px(2.), px(2.)), Modifiers::none());
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                decision_modal(&workspace, cx).read_with(cx, |modal, _| modal.error.is_some()),
            ),
            (Some(PendingDecision::Consent { account_id }), true)
        );

        cx.simulate_click(point(px(2.), px(2.)), Modifiers::none());
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                has_notification::<SettingsSyncDecisionNotification>(&workspace, cx),
            ),
            (None, true)
        );
    }

    #[gpui::test]
    async fn test_failed_hosts_load_disables_group_erase_exposes_retry_without_flag_and_skips_disconnect_retry(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::in_group(Arc::default(), "group-a");
        server.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 0,
            doc: json!({ "tab_size": 4 }),
            updated_by_system_id: String::from("system-0"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });
        let (fs, engine) = init_test_with_flag(server.clone(), false, cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        write_persisted_state(&fs, account_id, Some("group-a")).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(560.)));

        let modal = open_status_modal(&workspace, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(cx.debug_bounds("settings-sync-status-buttons"), None);

        modal.update(cx, |modal, cx| {
            modal.hosts = None;
            modal.hosts_loaded_for = None;
            modal.hosts_failed_for = Some(HostsLoadedFor::current(&modal.engine, cx));
            modal.hosts_load_error = Some(SharedString::from("Could not load devices: offline"));
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let erase_group = cx.debug_bounds("settings-sync-erase-group").unwrap();
        let retry_buttons = cx.debug_bounds("settings-sync-status-buttons").unwrap();

        cx.simulate_click(erase_group.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            (
                modal.read_with(cx, |modal, _| modal.operation_in_flight),
                server.doc().is_some(),
            ),
            (false, true)
        );

        server.set_websocket_connected(false);
        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.hosts.is_none(),
                modal.hosts_load_error.is_some(),
                modal.hosts_failed_for.is_some(),
            )),
            (true, true, true)
        );

        cx.simulate_click(
            point(retry_buttons.left() + px(12.), retry_buttons.center().y),
            Modifiers::none(),
        );
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            (
                modal.read_with(cx, |modal, _| (
                    modal.hosts.is_some(),
                    modal.hosts_load_error.clone(),
                    modal.hosts_failed_for.clone(),
                )),
                cx.debug_bounds("settings-sync-status-buttons"),
            ),
            ((true, None, None), None)
        );

        modal.update(cx, |modal, cx| {
            modal.hosts = None;
            modal.hosts_loaded_for = None;
            modal.hosts_failed_for = Some(HostsLoadedFor::current(&modal.engine, cx));
            modal.hosts_load_error = Some(SharedString::from("Could not load devices: offline"));
            cx.notify();
        });
        server.set_websocket_connected(true);
        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.hosts.is_some(),
                modal.hosts_load_error.clone(),
                modal.hosts_failed_for.clone(),
            )),
            (true, None, None)
        );

        cx.update(|window, cx| window.draw(cx).clear(cx));
        let erase_group = cx.debug_bounds("settings-sync-erase-group").unwrap();
        cx.simulate_click(erase_group.center(), Modifiers::none());
        answer_prompt("Erase", cx);
        assert_eq!(server.doc(), None);
    }

    #[gpui::test]
    async fn test_partial_conflict_revert_in_status_modal_refreshes_conflicts_notification(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;

        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({
                "buffer_font_size": 18,
                "tab_size": 8,
                "ui_font_size": 18,
            }),
            ..synced
        });
        write_settings(
            &fs,
            json!({
                "settings_sync": { "enabled": true },
                "buffer_font_size": 12,
                "tab_size": 2,
                "ui_font_size": 12,
            }),
        )
        .await;
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            cx.debug_bounds("Settings sync kept the cloud values for 3 conflicting settings")
                .map(|bounds| bounds.size.height > px(0.)),
            Some(true)
        );

        let modal = open_status_modal(&workspace, cx);
        let paths = engine.read_with(cx, |engine, _| {
            engine
                .recent_conflicts()
                .unwrap()
                .conflicts
                .iter()
                .map(|conflict| conflict.path.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(paths.len(), 3);

        let first_path = paths[0].clone();
        modal.update_in(cx, |modal, window, cx| {
            modal.run_operation(None, window, cx, move |engine, cx| {
                engine.revert_conflicts(&[first_path], cx)
            });
        });
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            (
                cx.debug_bounds("Settings sync kept the cloud values for 3 conflicting settings")
                    .is_some(),
                cx.debug_bounds("Settings sync kept the cloud values for 2 conflicting settings")
                    .map(|bounds| bounds.size.height > px(0.)),
            ),
            (false, Some(true))
        );

        let second_path = paths[1].clone();
        modal.update_in(cx, |modal, window, cx| {
            modal.run_operation(None, window, cx, move |engine, cx| {
                engine.revert_conflicts(&[second_path], cx)
            });
        });
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            (
                cx.debug_bounds("Settings sync kept the cloud values for 2 conflicting settings")
                    .is_some(),
                cx.debug_bounds("Settings sync conflict at /ui_font_size: kept 18; yours was 12")
                    .map(|bounds| bounds.size.height > px(0.)),
            ),
            (false, Some(true))
        );

        let third_path = paths[2].clone();
        modal.update_in(cx, |modal, window, cx| {
            modal.run_operation(None, window, cx, move |engine, cx| {
                engine.revert_conflicts(&[third_path], cx)
            });
        });
        settle(cx);
        assert!(!has_notification::<SettingsSyncConflictsNotification>(
            &workspace, cx
        ));
    }

    #[gpui::test]
    async fn test_dismissed_conflicts_notification_stays_dismissed_on_partial_revert(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&workspace, cx).await;

        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({
                "buffer_font_size": 18,
                "tab_size": 8,
            }),
            ..synced
        });
        write_settings(
            &fs,
            json!({
                "settings_sync": { "enabled": true },
                "buffer_font_size": 12,
                "tab_size": 2,
            }),
        )
        .await;
        settle(cx);
        assert!(has_notification::<SettingsSyncConflictsNotification>(
            &workspace, cx
        ));

        let notification = workspace.read_with(cx, |workspace, _| {
            workspace
                .notification_views()
                .into_iter()
                .find_map(|view| view.downcast::<MessageNotification>().ok())
                .unwrap()
        });
        notification.update(cx, |notification, cx| notification.dismiss(cx));
        settle(cx);
        assert!(!has_notification::<SettingsSyncConflictsNotification>(
            &workspace, cx
        ));

        let modal = open_status_modal(&workspace, cx);
        let first_path = engine.read_with(cx, |engine, _| {
            engine.recent_conflicts().unwrap().conflicts[0].path.clone()
        });
        modal.update_in(cx, |modal, window, cx| {
            modal.run_operation(None, window, cx, move |engine, cx| {
                engine.revert_conflicts(&[first_path], cx)
            });
        });
        settle(cx);
        assert!(!has_notification::<SettingsSyncConflictsNotification>(
            &workspace, cx
        ));
    }

    #[gpui::test]
    async fn test_first_sync_choice_tabs_and_move_device_popover_menu(cx: &mut TestAppContext) {
        let backend = Arc::<FakeSettingsSyncBackend>::default();
        let home_device = FakeSettingsSyncServer::in_group(Arc::clone(&backend), "home");
        home_device.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 0,
            doc: json!({ "tab_size": 8, "base_keymap": "Atom" }),
            updated_by_system_id: String::from("system-0"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });
        FakeSettingsSyncServer::in_group(Arc::clone(&backend), "work");
        let server = FakeSettingsSyncServer::unregistered(backend);
        let (fs, _engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(560.)));
        write_settings(&fs, json!({ "tab_size": 2, "vim_mode": true })).await;
        enable_and_consent(&workspace, cx).await;
        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.join_group(
                SyncedSettingsGroupTarget::Existing {
                    group_id: String::from("home"),
                },
                cx,
            )
        });
        settle(cx);

        let modal = decision_modal(&workspace, cx);
        assert_eq!(
            modal.read_with(cx, |modal, _| modal.selected_first_sync_choice),
            Some(FirstSyncChoice::Merge)
        );
        modal.update(cx, |modal, cx| {
            modal.select_first_sync_choice(FirstSyncChoice::ReplaceLocal, cx)
        });
        assert_eq!(
            modal.read_with(cx, |modal, _| modal.selected_first_sync_choice),
            Some(FirstSyncChoice::ReplaceLocal)
        );
        modal.update(cx, |modal, cx| {
            modal.select_first_sync_choice(FirstSyncChoice::ReplaceRemote, cx)
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            modal.read_with(cx, |modal, _| modal.selected_first_sync_choice),
            Some(FirstSyncChoice::ReplaceRemote)
        );

        let choices_bounds = cx.debug_bounds("settings-sync-first-sync-choices").unwrap();
        cx.simulate_click(
            point(choices_bounds.left() + px(12.), choices_bounds.center().y),
            Modifiers::none(),
        );
        cx.run_until_parked();
        assert_eq!(
            modal.read_with(cx, |modal, _| modal.selected_first_sync_choice),
            Some(FirstSyncChoice::Merge)
        );

        modal.update(cx, |modal, cx| {
            modal.choose_first_sync(FirstSyncChoice::Merge, cx)
        });
        settle(cx);
        assert_eq!(shown_decision(&workspace, cx), None);

        let status_modal = open_status_modal(&workspace, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(!status_modal.read_with(cx, |modal, _| {
            modal.move_device_menu_handle.is_deployed()
        }));

        status_modal.update_in(cx, |modal, window, cx| {
            modal.move_device_menu_handle.show(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(status_modal.read_with(cx, |modal, _| {
            modal.move_device_menu_handle.is_deployed()
        }));
        let work_item = cx
            .debug_bounds("MENU_ITEM-Other sync group 1 (system-1)")
            .unwrap();
        assert!(cx.debug_bounds("MENU_ITEM-New sync group").is_some());

        cx.simulate_click(work_item.center(), Modifiers::none());
        answer_prompt("Move", cx);
        assert_eq!(server.group_id(), Some(String::from("work")));

        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.choose_first_sync(FirstSyncChoice::ReplaceRemote, cx)
        });
        settle(cx);
        let status_modal = open_status_modal(&workspace, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        status_modal.update_in(cx, |modal, window, cx| {
            modal.move_device_menu_handle.show(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let new_group_item = cx.debug_bounds("MENU_ITEM-New sync group").unwrap();
        cx.simulate_click(new_group_item.center(), Modifiers::none());
        answer_prompt("Move", cx);
        assert_eq!(server.group_id(), Some(String::from("group-1")));
    }

    async fn init_test(
        server: Arc<FakeSettingsSyncServer>,
        cx: &mut TestAppContext,
    ) -> (Arc<FakeFs>, Entity<SettingsSyncEngine>) {
        init_test_with_flag(server, true, cx).await
    }

    async fn init_test_with_flag(
        server: Arc<FakeSettingsSyncServer>,
        feature_enabled: bool,
        cx: &mut TestAppContext,
    ) -> (Arc<FakeFs>, Entity<SettingsSyncEngine>) {
        ONE_TEST_AT_A_TIME.with(|_| ());
        let fs = cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            release_channel::init(Version::new(0, 0, 0), cx);
            editor::init(cx);
            dismiss_app_notification(
                &NotificationId::unique::<SettingsSyncOperationFailedNotification>(),
                cx,
            );
            settings_sync_notifications::dismiss_all_conflicts_notifications(cx);
            app_state.fs.as_fake()
        });
        fs.insert_tree(paths::config_dir(), json!({ "settings.json": "{}" }))
            .await;
        let engine = cx.update(|cx| {
            cx.set_staff(true);
            if !feature_enabled {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |content| {
                        content.feature_flags = Some(settings::FeatureFlagsMap(
                            [(String::from("settings-sync"), String::from("off"))]
                                .into_iter()
                                .collect(),
                        ));
                    });
                });
            }
            let state_file_path = PathBuf::from("/settings_sync/state.json");
            let engine = settings_sync::init_test(server, fs.clone(), state_file_path, cx);
            settings_sync_notifications::init(cx);
            engine
        });
        (fs, engine)
    }

    async fn write_persisted_state(fs: &Arc<FakeFs>, user_id: u32, group_id: Option<&str>) {
        let state = json!({
            "format_version": 1,
            "user_id": user_id,
            "consented": true,
            "group_id": group_id,
            "base": null,
        });
        fs.insert_tree(
            "/settings_sync",
            json!({ "state.json": serde_json::to_string_pretty(&state).unwrap() }),
        )
        .await;
    }

    async fn add_workspace<'a>(
        fs: &Arc<FakeFs>,
        cx: &'a mut TestAppContext,
    ) -> (Entity<Workspace>, &'a mut VisualTestContext) {
        let project = Project::test(fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        (workspace, cx)
    }

    fn settle(cx: &mut TestAppContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_secs(2));
        }
        cx.run_until_parked();
    }

    fn shown_decision(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Option<PendingDecision> {
        workspace.read_with(cx, |workspace, cx| {
            let modal = workspace.active_modal::<SettingsSyncDecisionModal>(cx)?;
            let decision = modal.read(cx).decision.clone();
            Some(decision.expect("the open dialog has no decision"))
        })
    }

    fn has_notification<T: 'static>(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> bool {
        let target_type = TypeId::of::<T>();
        workspace.read_with(cx, |workspace, _| {
            workspace.notification_ids().into_iter().any(|id| match id {
                NotificationId::Unique(type_id) | NotificationId::Composite(type_id, _) => {
                    type_id == target_type
                }
                NotificationId::Named(_) => false,
            })
        })
    }

    fn copyable_messages(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Vec<SharedString> {
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .notification_views()
                .into_iter()
                .filter_map(|view| view.downcast::<MessageNotification>().ok())
                .filter_map(|notification| notification.read(cx).copied_text().cloned())
                .collect()
        })
    }

    fn paused_and_erased_shown(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> (bool, bool) {
        (
            has_notification::<SettingsSyncPausedNotification>(workspace, cx),
            has_notification::<SettingsSyncErasedNotification>(workspace, cx),
        )
    }

    fn failed_and_conflicts_shown(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> (bool, bool) {
        (
            has_notification::<SettingsSyncFailedNotification>(workspace, cx),
            has_notification::<SettingsSyncConflictsNotification>(workspace, cx),
        )
    }

    fn set_flag_override(value: &str, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.feature_flags = Some(settings::FeatureFlagsMap(
                        [("settings-sync".to_string(), value.to_string())]
                            .into_iter()
                            .collect(),
                    ));
                });
            });
        });
    }

    async fn turn_sync_on(cx: &mut VisualTestContext) {
        cx.update(|_, cx| set_sync_enabled(true, <dyn Fs>::global(cx), cx))
            .await
            .unwrap();
        settle(cx);
    }

    async fn enable_and_consent(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        turn_sync_on(cx).await;
        decision_modal(workspace, cx).update(cx, |modal, cx| modal.accept_consent(cx));
        settle(cx);
    }

    fn decision_modal(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<SettingsSyncDecisionModal> {
        workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<SettingsSyncDecisionModal>(cx)
            })
            .unwrap()
    }

    fn open_status_modal(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<SettingsSyncStatusModal> {
        workspace.update_in(cx, SettingsSyncStatusModal::toggle);
        settle(cx);
        workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<SettingsSyncStatusModal>(cx)
            })
            .unwrap()
    }

    fn modal_and_error_bounds(
        modal: &'static str,
        cx: &mut VisualTestContext,
    ) -> (Bounds<Pixels>, Bounds<Pixels>) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        (
            cx.debug_bounds(modal).unwrap(),
            cx.debug_bounds("settings-sync-errors").unwrap(),
        )
    }

    fn start_failing_operation(
        modal: &Entity<SettingsSyncStatusModal>,
        cx: &mut VisualTestContext,
    ) -> oneshot::Sender<()> {
        let (fail_tx, fail_rx) = oneshot::channel::<()>();
        modal.update_in(cx, |modal, window, cx| {
            modal.run_operation(None, window, cx, move |_, cx| {
                cx.background_spawn(async move {
                    fail_rx.await.ok();
                    Err::<(), _>(anyhow::anyhow!("operation failed"))
                })
            })
        });
        cx.run_until_parked();
        fail_tx
    }

    async fn write_settings(fs: &Arc<FakeFs>, settings: serde_json::Value) {
        fs.atomic_write(
            paths::settings_file().clone(),
            serde_json::to_string_pretty(&settings).unwrap(),
        )
        .await
        .unwrap();
    }

    async fn read_settings(fs: &Arc<FakeFs>) -> serde_json::Value {
        let text = fs.load(paths::settings_file()).await.unwrap();
        settings::parse_json_with_comments(&text).unwrap()
    }

    fn inspected_diff_contents(
        modal: &Entity<SettingsSyncDecisionModal>,
        cx: &mut VisualTestContext,
    ) -> Option<(DiffSide, Option<String>, String)> {
        modal.read_with(cx, |modal, cx| {
            let inspected = modal.inspected_diff.as_ref()?;
            let editor = inspected.editor.read(cx);
            let multibuffer = editor.buffer().read(cx);
            let buffer = multibuffer.all_buffers_iter().next().unwrap();
            let diff = multibuffer.diff_for(buffer.read(cx).remote_id()).unwrap();
            Some((
                inspected.side,
                diff.read(cx).base_text_string(cx),
                buffer.read(cx).text(),
            ))
        })
    }

    fn answer_prompt(answer: &str, cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.simulate_prompt_answer(answer);
        settle(cx);
    }

    fn collect_modal_tab_cycles(
        modal_focus: &FocusHandle,
        expected_count: usize,
        cx: &mut VisualTestContext,
    ) -> (Vec<FocusHandle>, Vec<FocusHandle>) {
        cx.update(|window, cx| {
            window.focus(modal_focus, cx);
            window.draw(cx).clear(cx);
        });
        let mut forward = Vec::new();
        for _ in 0..expected_count {
            cx.dispatch_action(menu::SelectNext);
            let focused = cx.update(|window, cx| {
                assert!(modal_focus.contains_focused(window, cx));
                assert!(!modal_focus.is_focused(window));
                window.focused(cx).unwrap()
            });
            forward.push(focused);
        }
        let last_handle = forward.last().unwrap().clone();
        let raw_next_escaped = cx.update(|window, cx| {
            window.focus(&last_handle, cx);
            window.focus_next(cx);
            let escaped = !modal_focus.contains_focused(window, cx);
            window.focus(&last_handle, cx);
            escaped
        });
        assert!(raw_next_escaped);

        cx.dispatch_action(menu::SelectNext);
        assert_eq!(
            cx.update(|window, cx| {
                assert!(modal_focus.contains_focused(window, cx));
                window.focused(cx)
            }),
            forward.first().cloned()
        );

        let mut backward = Vec::new();
        for _ in 0..expected_count {
            cx.dispatch_action(menu::SelectPrevious);
            let focused = cx.update(|window, cx| {
                assert!(modal_focus.contains_focused(window, cx));
                assert!(!modal_focus.is_focused(window));
                window.focused(cx).unwrap()
            });
            backward.push(focused);
        }
        (forward, backward)
    }
}
