use crate::services::bridge::FleetBridge;
use crate::style::{Button, ButtonVariant, ProgressBar};
use dioxus::prelude::*;
use dioxus_i18n::t;
use fleet_core::{
    ActiveOperationState, OperationKind, OperationStage, ProgressTrack, ProgressTrackKind,
};

#[component]
pub(crate) fn OperationCancel(active: ActiveOperationState) -> Element {
    let bridge = use_context::<FleetBridge>();
    let stopping = active.cancel_requested;
    let finishing = active.progress.active_stage == OperationStage::Finalizing;
    rsx! {
        Button {
            variant: ButtonVariant::Secondary,
            disabled: stopping || finishing,
            onclick: move |_| { let _ = bridge.core().cancel_session(active.session_id); },
            if stopping { {t!("stopping")} } else if finishing { {t!("finishing")} } else { {t!("cancel")} }
        }
    }
}
#[component]
fn TransferRate(label: String, bytes_per_sec: u64) -> Element {
    let value = t!("bytes-per-second", bytes: fleet_domain::utils::format_bytes(bytes_per_sec));
    rsx! {
        span { class: "operation-work__rate",
            "{label} "
            span { class: "operation-work__rate-value", "{value}" }
        }
    }
}

#[component]
pub(crate) fn ProfileOperation(active: ActiveOperationState) -> Element {
    let progress = &active.progress;
    let stage = progress.active_stage;
    let frozen = active.cancel_requested || stage == OperationStage::Finalizing;
    let track = |kind| progress.tracks.iter().find(|track| track.kind == kind);
    let patch = track(ProgressTrackKind::Patch);
    let patching =
        active.operation == OperationKind::Sync && stage == OperationStage::Sync && patch.is_some();
    let (label, work) = match (active.operation, stage) {
        (OperationKind::Check, _) => (t!("checking-for-updates"), None),
        (OperationKind::Sync, OperationStage::Planning) => (t!("planning-changes"), None),
        (OperationKind::Sync, OperationStage::Publishing) => (t!("publishing-files"), patch),
        (OperationKind::Sync, OperationStage::Finalizing) => (t!("finishing"), patch),
        (OperationKind::Sync, OperationStage::Sync) if patching => (t!("patching-files"), patch),
        (OperationKind::Sync, _) => (t!("scanning-files"), track(ProgressTrackKind::LocalCheck)),
        (OperationKind::Validate, _) => {
            (t!("validating-files"), track(ProgressTrackKind::LocalCheck))
        }
    };
    let percent = work.and_then(ProgressTrack::percent);
    let value = percent.map(|percent| format!("{percent}%"));
    let eta = progress
        .usage
        .eta_seconds
        .filter(|_| patching && !frozen)
        .map(|seconds| {
            let minutes = seconds / 60;
            let seconds = seconds % 60;
            let time = if minutes < 60 {
                format!("{minutes}:{seconds:02}")
            } else {
                format!("{}:{:02}:{seconds:02}", minutes / 60, minutes % 60)
            };
            t!("time-remaining", time: time)
        });

    rsx! {
        section { class: "operation-work", aria_label: t!("profile-operation"),
            if let Some(value) = value.as_ref() {
                span { class: "operation-work__percent", "{value}" }
            }
            ProgressBar {
                percent,
                indeterminate: percent.is_none(),
                frozen,
                label,
                value_text: value.unwrap_or_else(|| t!("in-progress")),
            }
            if patching {
                div { class: "operation-work__footer",
                    div { class: "operation-work__rates",
                        TransferRate { label: t!("download-rate"), bytes_per_sec: progress.usage.network_bytes_per_sec }
                        TransferRate { label: t!("disk-rate"), bytes_per_sec: progress.usage.disk_bytes_per_sec }
                    }
                    if let Some(eta) = eta {
                        span { class: "operation-work__eta", "{eta}" }
                    }
                }
            }
        }
    }
}

#[component]
pub(crate) fn OperationReveal(active: Option<ActiveOperationState>) -> Element {
    let Some(active) = active.filter(|task| {
        task.operation != OperationKind::Check
            || task.progress.active_stage != OperationStage::Finalizing
    }) else {
        return rsx! {};
    };

    rsx! {
        div { class: "operation-reveal",
            div { class: "operation-reveal__inner",
                ProfileOperation { active }
            }
        }
    }
}
