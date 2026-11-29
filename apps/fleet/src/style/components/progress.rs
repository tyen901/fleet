use dioxus::prelude::*;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ProgressTone {
    #[default]
    Work,
    Transfer,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct ProgressLane {
    pub label: Option<String>,
    pub percent: Option<u64>,
    pub amount: Option<String>,
    pub rate: Option<String>,
    pub tone: ProgressTone,
}

#[component]
pub(crate) fn TaskProgress(
    label: String,
    lanes: Vec<ProgressLane>,
    #[props(default)] percent: Option<u64>,
    #[props(default)] eta: Option<String>,
    #[props(default)] frozen: bool,
) -> Element {
    rsx! {
        section { class: "task-progress", aria_label: label.clone(),
            div { class: "task-progress__heading",
                span { class: "task-progress__task", "{label}" }
                if let Some(percent) = percent {
                    span { class: "task-progress__percent", "{percent}%" }
                }
                if let Some(eta) = eta {
                    span { class: "task-progress__eta", "{eta}" }
                }
            }
            div { class: "task-progress__meter",
                for (index, lane) in lanes.into_iter().enumerate() {
                    Lane { key: "{index}", lane, task: label.clone(), frozen }
                }
            }
        }
    }
}

#[component]
fn Lane(lane: ProgressLane, task: String, frozen: bool) -> Element {
    let class = match lane.tone {
        ProgressTone::Work => "task-progress__lane",
        ProgressTone::Transfer => "task-progress__lane task-progress__lane--transfer",
    };
    let label = lane.label.clone().unwrap_or(task);
    let percent = lane.percent.map(|percent| percent.min(100));
    rsx! {
        div { class,
            if let Some(percent) = percent {
                progress {
                    class: "task-progress__bar",
                    max: "100",
                    value: "{percent}",
                    aria_label: label,
                    aria_valuetext: lane.amount.clone(),
                }
            } else {
                div {
                    class: if frozen { "task-progress__bar task-progress__bar--frozen" } else { "task-progress__bar" },
                    role: "progressbar",
                    aria_label: label,
                    aria_valuetext: lane.amount.clone(),
                    div { class: "task-progress__indeterminate" }
                }
            }
            if let Some(label) = lane.label {
                span { class: "task-progress__label", aria_hidden: true, "{label}" }
            }
            if let Some(amount) = lane.amount {
                span { class: "task-progress__amount", aria_hidden: true, "{amount}" }
            }
            if let Some(rate) = lane.rate {
                span { class: "task-progress__rate", "{rate}" }
            }
        }
    }
}
