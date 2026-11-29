use crate::services::bridge::FleetBridge;
use crate::style::{Button, ButtonVariant, ProgressLane, ProgressTone, TaskProgress};
use dioxus::prelude::*;
use dioxus_i18n::t;
use fleet_core::{
    ActiveOperationState, OperationKind, OperationStage, ProgressTrack, ProgressTrackKind,
};
use fleet_domain::utils::{format_byte_totals, format_bytes};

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

fn measured_lane(
    track: &ProgressTrack,
    label: String,
    bytes_per_sec: Option<u64>,
    tone: ProgressTone,
) -> ProgressLane {
    let amount = if let Some(total) = track.total {
        let (done, total) = format_byte_totals(track.done, total);
        t!("operation-byte-progress", done: done, total: total)
    } else {
        format_bytes(track.done)
    };
    let rate = bytes_per_sec.map(|bytes| t!("bytes-per-second", bytes: format_bytes(bytes)));
    ProgressLane {
        label: Some(label),
        percent: track.percent(),
        amount: Some(amount),
        rate,
        tone,
    }
}

#[component]
pub(crate) fn ProfileOperation(active: ActiveOperationState) -> Element {
    let progress = &active.progress;
    let stage = progress.active_stage;
    let frozen = active.cancel_requested || stage == OperationStage::Finalizing;
    let track = |kind| progress.tracks.iter().find(|track| track.kind == kind);
    let patch = track(ProgressTrackKind::Patch).filter(|_| {
        active.operation == OperationKind::Sync
            && matches!(
                stage,
                OperationStage::Sync | OperationStage::Publishing | OperationStage::Finalizing
            )
    });
    let scanning =
        stage == OperationStage::VerifyingInventory && active.operation != OperationKind::Check;
    let eta = progress
        .usage
        .eta_seconds
        .filter(|_| (patch.is_some() || scanning) && !frozen)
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

    let (label, percent, lanes) = if let Some(patch) = patch {
        let transfer_active = stage == OperationStage::Sync;
        let mut lanes = Vec::with_capacity(2);
        if let Some(download) = track(ProgressTrackKind::Download) {
            let speed = if download.total.is_some_and(|total| download.done >= total) {
                0
            } else {
                progress.usage.network_bytes_per_sec
            };
            lanes.push(measured_lane(
                download,
                t!("download-rate"),
                transfer_active.then_some(speed),
                ProgressTone::Transfer,
            ));
        }
        lanes.push(measured_lane(
            patch,
            t!("patch-rate"),
            transfer_active.then_some(progress.usage.disk_bytes_per_sec),
            ProgressTone::Work,
        ));
        (t!("syncing"), patch.percent(), lanes)
    } else {
        let label = match (active.operation, stage) {
            (OperationKind::Check, _) => t!("checking-for-updates"),
            (OperationKind::Validate, _) => t!("validating-files"),
            (_, OperationStage::VerifyingInventory) => t!("scanning-files"),
            (_, OperationStage::Planning) => t!("planning-changes"),
            (_, OperationStage::Finalizing) => t!("finishing"),
            _ => t!("syncing"),
        };
        let lane = if !scanning {
            ProgressLane::default()
        } else if let Some(scan) = track(ProgressTrackKind::LocalCheck) {
            let speed = progress.usage.disk_bytes_per_sec;
            measured_lane(
                scan,
                t!("scan-read"),
                (speed > 0).then_some(speed),
                ProgressTone::Work,
            )
        } else {
            let amount = track(ProgressTrackKind::DiscoveredFiles)
                .zip(track(ProgressTrackKind::DiscoveredBytes))
                .map(|(files, bytes)| {
                    t!("scan-discovery-amount", files: files.done, bytes: format_bytes(bytes.done))
                });
            ProgressLane {
                label: Some(t!("scan-finding-files")),
                amount,
                ..Default::default()
            }
        };
        (label, lane.percent, vec![lane])
    };

    rsx! { TaskProgress { label, percent, eta, frozen, lanes } }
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
