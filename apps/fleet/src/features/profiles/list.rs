use dioxus::prelude::*;
use dioxus_i18n::t;
use dioxus_router::use_navigator;
use std::time::Duration;
use tracing::{error, info};

use crate::app::router::Route;
use crate::features::action_error::{use_action_error, ActionError, ActionErrorView};
use crate::features::profiles::common::{profile_icon_src, start_profile_operation};
use crate::features::profiles::operation::{OperationCancel, OperationReveal};
use crate::services::bridge::FleetBridge;
use crate::services::platform::open::open_path;
use crate::stores::app_store::AppStore;
use crate::style::{
    Button, ButtonVariant, ConfirmDialog, IconButton, Notice, NoticeTone, PageFooter,
};
use fleet_core::{
    LocalFileHealth, OperationKind, OperationTerminalStatus, ProfilePrimaryAction,
    RepoCheckFreshness,
};
use icondata::{BsGear, BsPlusLg, BsThreeDots};

#[derive(Clone, Copy, PartialEq, Eq)]
enum GameStartKind {
    Launch,
    Join,
}

#[derive(Clone, PartialEq)]
struct ProfileRowViewState {
    id: String,
    name: String,
    icon_src: Option<String>,
    can_launch: bool,
    can_join: bool,
    destination: String,
    can_open_folder: bool,
    can_verify: bool,
    can_check: bool,
    manual_check_failed: bool,
    needs_fix: bool,
    sync_action: Option<ProfilePrimaryAction>,
    active: Option<fleet_core::ActiveOperationState>,
    operation_error: Option<String>,
}

fn profile_row_view_state(
    core: &fleet_core::Core,
    snapshot: &fleet_core::AppState,
    profile: &fleet_core::Profile,
) -> ProfileRowViewState {
    let runtime = snapshot.profile_runtime_by_id.get(&profile.id);
    let status = runtime.map(|entry| &entry.status);
    let needs_fix = fleet_domain::validated_repo_url(&profile.source).is_err()
        || status.is_some_and(|status| status.primary_action == ProfilePrimaryAction::FixProfile);

    ProfileRowViewState {
        id: profile.id.clone(),
        name: profile.name.clone(),
        icon_src: profile_icon_src(core, &snapshot.settings, profile),
        can_launch: status.is_some_and(|status| status.can_launch),
        can_join: status.is_some_and(|status| status.can_join),
        destination: profile.destination.clone(),
        can_open_folder: status.is_some_and(|state| {
            state.can_launch
                || !matches!(
                    state.local_health,
                    LocalFileHealth::Unknown
                        | LocalFileHealth::InvalidProfile
                        | LocalFileHealth::MissingDestination
                )
        }),
        can_verify: status.is_some_and(|status| status.actions.validate_enabled),
        can_check: status.is_none_or(|status| status.actions.check_enabled),
        manual_check_failed: status.is_some_and(|status| status.manual_check_failed),
        needs_fix,
        sync_action: status
            .filter(|status| !needs_fix && status.actions.sync_enabled)
            .and_then(|status| match status.primary_action {
                action @ (ProfilePrimaryAction::Repair | ProfilePrimaryAction::Update) => {
                    Some(action)
                }
                ProfilePrimaryAction::Sync
                    if status.local_health == LocalFileHealth::InventoryUnavailable
                        || runtime
                            .and_then(|entry| entry.repo_check.as_ref())
                            .is_some_and(|report| {
                                report.remote_revision.is_some()
                                    && report.freshness != RepoCheckFreshness::Error
                            }) =>
                {
                    Some(ProfilePrimaryAction::Sync)
                }
                _ => None,
            }),
        active: runtime.and_then(|runtime| runtime.active.clone()),
        operation_error: runtime
            .and_then(|runtime| runtime.last_operation.as_ref())
            .filter(|outcome| outcome.status == OperationTerminalStatus::Failed)
            .and_then(|outcome| outcome.error.as_ref())
            .map(|error| error.message.clone()),
    }
}

fn spawn_game_start(
    bridge: FleetBridge,
    feedback: ActionError,
    profile_id: String,
    kind: GameStartKind,
    mut loading: Signal<Option<GameStartKind>>,
) {
    if loading().is_some() {
        return;
    }
    feedback.clear();
    loading.set(Some(kind));
    spawn(async move {
        let core = bridge.core();
        let action = match kind {
            GameStartKind::Launch => "launch",
            GameStartKind::Join => "join",
        };
        info!(profile_id = %profile_id, action, "arma3 start requested from profiles");
        let result = match kind {
            GameStartKind::Launch => {
                core.arma3_launch_by_profile_id(profile_id, None, false)
                    .await
            }
            GameStartKind::Join => core.arma3_join_by_profile_id(profile_id, None, false).await,
        };
        match result {
            Ok(_) => tokio::time::sleep(Duration::from_secs(10)).await,
            Err(err) => feedback.set(&err),
        }
        loading.set(None);
    });
}

#[component]
pub fn Profiles() -> Element {
    let bridge = use_context::<FleetBridge>();
    let store = use_context::<AppStore>();
    let nav = use_navigator();
    let core = bridge.core();
    let snapshot = store.state.read();
    let mut profiles = snapshot.profiles.values().collect::<Vec<_>>();
    profiles.sort_by_cached_key(|profile| profile.name.to_lowercase());
    let has_profiles = !profiles.is_empty();

    let nav_for_new = nav;
    let nav_for_settings = nav;

    rsx! {
        div { class: "page-frame profiles-page",
            div { class: "page-frame__body",
                if !has_profiles {
                    div { class: "profiles-page__empty",
                        Button {
                            onclick: move |_| { let _ = nav_for_new.push(Route::NewProfile {}); },
                            {t!("new-profile")}
                        }
                    }
                } else {
                    div { class: "profiles-page__list", role: "list",
                        for profile in profiles {
                            ProfileRow {
                                key: "{profile.id}",
                                row: profile_row_view_state(&core, &snapshot, profile),
                            }
                        }
                    }
                }
            }

            PageFooter {
                actions: Some(rsx! {
                    if has_profiles {
                        IconButton {
                            icon: BsPlusLg,
                            label: t!("new-profile"),
                            onclick: move |_| {
                                let _ = nav_for_new.push(Route::NewProfile {});
                            },
                        }
                    }
                    IconButton {
                        icon: BsGear,
                        label: t!("settings"),
                        onclick: move |_| {
                            let _ = nav_for_settings.push(Route::Settings {});
                        },
                    }
                }),
            }
        }
    }
}

#[component]
fn ProfileRow(row: ProfileRowViewState) -> Element {
    let bridge = use_context::<FleetBridge>();
    let feedback = use_action_error();
    let delete_feedback = use_action_error();
    let nav = use_navigator();
    let starting = use_signal(|| None::<GameStartKind>);
    let pending = use_signal(|| None::<OperationKind>);

    let mut delete_open = use_signal(|| false);
    let mut deleting = use_signal(|| false);
    let menu_id = format!("profile-actions-{}", row.id);
    let menu_trigger_id = format!("{menu_id}-trigger");
    let edit_route = Route::ProfileEdit { id: row.id.clone() };
    let destination = std::path::PathBuf::from(row.destination.trim());

    let on_delete = {
        let bridge = bridge.clone();
        let feedback = delete_feedback.clone();
        let id = row.id.clone();
        move |_| {
            if deleting() {
                return;
            }
            feedback.clear();
            deleting.set(true);
            let bridge = bridge.clone();
            let feedback = feedback.clone();
            let id = id.clone();
            spawn(async move {
                if let Err(err) = bridge.core().profile_delete(id.clone()).await {
                    error!(profile_id = %id, code = %err.code, "profile delete failed");
                    feedback.set(&err);
                    deleting.set(false);
                }
            });
        }
    };

    let on_edit = EventHandler::new(move |_| {
        let _ = nav.push(edit_route.clone());
    });
    let on_check = {
        let bridge = bridge.clone();
        let feedback = feedback.clone();
        let id = row.id.clone();
        move |_| {
            feedback.clear();
            if let Err(err) = bridge.core().check_profile_updates(&id) {
                feedback.set(&err);
            }
        }
    };
    let start_operation = |operation, action, reason| {
        let bridge = bridge.clone();
        let feedback = feedback.clone();
        let id = row.id.clone();
        let mut pending = pending;
        EventHandler::new(move |_| {
            if pending().is_some() || starting().is_some() {
                return;
            }
            pending.set(Some(operation));
            let request = start_profile_operation(
                bridge.clone(),
                feedback.clone(),
                id.clone(),
                operation,
                action,
                reason,
            );
            spawn(async move {
                request.await;
                pending.set(None);
            });
        })
    };
    let on_sync = start_operation(OperationKind::Sync, "sync", "start_sync_failed");
    let on_validate = start_operation(OperationKind::Validate, "validate", "start_validate_failed");

    let start_game = |kind| {
        let bridge = bridge.clone();
        let id = row.id.clone();
        let feedback = feedback.clone();
        move |_| spawn_game_start(bridge.clone(), feedback.clone(), id.clone(), kind, starting)
    };
    let on_launch = start_game(GameStartKind::Launch);
    let on_join = start_game(GameStartKind::Join);

    let task = row.active;
    let starting_game = starting();
    let idle = task.is_none() && starting_game.is_none() && pending().is_none();
    let launching = starting_game == Some(GameStartKind::Launch);
    let joining = starting_game == Some(GameStartKind::Join);
    let show_launch = launching || (idle && row.can_launch);
    let show_join = joining || (idle && row.can_launch);
    let sync_label = if idle {
        row.sync_action.map(|action| match action {
            ProfilePrimaryAction::Repair => t!("repair"),
            ProfilePrimaryAction::Update => t!("update"),
            _ => t!("sync"),
        })
    } else {
        None
    };
    let show_sync = sync_label.is_some();
    let show_fix = idle && row.needs_fix;

    let delete_feedback_on_open = delete_feedback.clone();
    rsx! {
        div { class: "profile-row", role: "listitem",
            div { class: "profile-row__main",
                if let Some(icon_src) = row.icon_src {
                    img { class: "profile-row__icon", src: icon_src, alt: "" }
                }
                div { class: "profile-row__identity",
                    span { class: "profile-row__name", title: row.name.clone(), "{row.name}" }
                    if task.is_none() {
                        if row.manual_check_failed {
                            Notice { tone: NoticeTone::Danger,
                                span { role: "alert", {t!("profile-check-failed")} }
                            }
                        }
                        if let Some(message) = row.operation_error.as_ref() {
                            Notice { tone: NoticeTone::Danger,
                                span { role: "alert", "{message}" }
                            }
                        }
                    }
                }
                if show_launch || show_join || show_sync || show_fix {
                    div { class: "profile-row__buttons",
                        if let Some(label) = sync_label {
                            Button { onclick: on_sync, "{label}" }
                        }
                        if show_fix {
                            Button { onclick: on_edit, {t!("fix-profile")} }
                        }
                        if show_launch {
                            Button {
                                variant: if show_sync { ButtonVariant::Secondary } else { ButtonVariant::Primary },
                                loading: launching,
                                onclick: on_launch,
                                if launching { {t!("launching")} } else { {t!("launch")} }
                            }
                        }
                        if show_join {
                            Button {
                                variant: ButtonVariant::Secondary,
                                disabled: !row.can_join,
                                loading: joining,
                                onclick: on_join,
                                if joining { {t!("joining")} } else { {t!("join")} }
                            }
                        }
                    }
                }
                if let Some(active) = task.clone() {
                    OperationCancel { active }
                } else if let Some(operation) = pending() {
                    Button {
                        loading: true,
                        if operation == OperationKind::Validate { {t!("validating-files")} } else { {t!("syncing")} }
                    }
                } else if idle {
                    IconButton {
                        id: Some(menu_trigger_id.clone()),
                        icon: BsThreeDots,
                        variant: ButtonVariant::Ghost,
                        label: t!("more-actions-for-profile", name: row.name.as_str()),
                        popover_target: Some(menu_id.clone()),
                    }
                    div {
                        id: menu_id.clone(),
                        class: "profile-actions",
                        popover: "auto",
                        role: "group",
                        "aria-label": t!("actions-for-profile", name: row.name.as_str()),
                        Button {
                            variant: ButtonVariant::Ghost,
                            dismiss_popover: Some(menu_id.clone()),
                            onclick: on_edit,
                            {t!("edit-profile")}
                        }
                        if row.can_check {
                            Button {
                                variant: ButtonVariant::Ghost,
                                dismiss_popover: Some(menu_id.clone()),
                                onclick: on_check,
                                if row.manual_check_failed { {t!("retry-check")} } else { {t!("check-for-updates")} }
                            }
                        }
                        if row.can_open_folder {
                            Button {
                                variant: ButtonVariant::Ghost,
                                dismiss_popover: Some(menu_id.clone()),
                                onclick: move |_| {
                                    let destination = destination.clone();
                                    spawn(async move { open_path(destination).await; });
                                },
                                {t!("open-folder")}
                            }
                        }
                        if row.can_verify {
                            Button {
                                variant: ButtonVariant::Ghost,
                                dismiss_popover: Some(menu_id.clone()),
                                onclick: on_validate,
                                {t!("validate-files")}
                            }
                        }
                        Button {
                            variant: ButtonVariant::Danger,
                            dismiss_popover: Some(menu_id.clone()),
                            onclick: move |_| {
                                delete_feedback_on_open.clear();
                                delete_open.set(true);
                            },
                            {t!("delete-profile")}
                        }
                    }
                }
            }
            OperationReveal { active: task.clone() }
            ActionErrorView { feedback: feedback.clone() }
            ConfirmDialog {
                open: delete_open(),
                title: t!("confirm-delete-profile-title", name: row.name.as_str()),
                message: t!("delete-profile-files-kept"),
                confirm_label: t!("confirm-delete-profile"),
                loading: deleting(),
                disabled: task.is_some(),
                feedback: Some(rsx! { ActionErrorView { feedback: delete_feedback.clone() } }),
                return_focus_id: Some(menu_trigger_id),
                on_confirm: on_delete,
                on_cancel: move |_| delete_open.set(false),
            }
        }
    }
}
