use crate::style::{
    Button, ButtonVariant, FieldRow, FieldRowInline, FieldRowMeta, Notice, NoticeTone,
    ProgressLane, Section, SectionHeader, TaskProgress,
};
use dioxus::prelude::*;
use dioxus_i18n::t;

use crate::stores::update_store::AppUpdateStatus;

pub(crate) fn updates_section<FCheck, FApply>(
    installed_version: Signal<String>,
    update_state: Signal<AppUpdateStatus>,
    update_checks_enabled: bool,
    on_check_updates: FCheck,
    on_apply_update: FApply,
) -> Element
where
    FCheck: Fn() + Clone + 'static,
    FApply: Fn() + Clone + 'static,
{
    let status = update_state();
    let controls_locked = matches!(
        &status,
        AppUpdateStatus::Checking | AppUpdateStatus::Downloading
    );
    let task = match &status {
        AppUpdateStatus::Checking => Some(t!("checking-for-app-update")),
        AppUpdateStatus::Downloading => Some(t!("downloading-app-update")),
        _ => None,
    };

    rsx! {
        Section {
            SectionHeader { title: t!("updates") }
            FieldRow {
                        FieldRowMeta { title: t!("fleet-version") }
                        FieldRowInline {
                            div { class: "field-row__control-main settings-version",
                                span { class: "mono", "{installed_version()}" }
                            }
                            Button {
                                variant: ButtonVariant::Secondary,
                                disabled: controls_locked || !update_checks_enabled,
                                onclick: move |_| on_check_updates(),
                                {t!("check-now")}
                            }
                            if matches!(
                                &status,
                                AppUpdateStatus::UpdateAvailable { .. } | AppUpdateStatus::Downloading
                            ) {
                                Button {
                                    variant: ButtonVariant::Primary,
                                    disabled: controls_locked,
                                    onclick: move |_| on_apply_update(),
                                    {t!("apply-update")}
                                }
                            }
                        }
            }

            if let Some(label) = task {
                TaskProgress { label, lanes: vec![ProgressLane::default()] }
            }

            match &status {
                        AppUpdateStatus::UpToDate => rsx! {
                            Notice { tone: NoticeTone::Success, {t!("fleet-up-to-date")} }
                        },
                        AppUpdateStatus::UpdateAvailable { version } => rsx! {
                            Notice {
                                {t!("update-available", version: version.as_str())}
                            }
                        },
                        AppUpdateStatus::Error(error) => rsx! {
                            Notice { tone: NoticeTone::Danger, "{error.message}" }
                        },
                        _ => rsx! {},
            }
        }
    }
}
