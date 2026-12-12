pub mod events;

pub(crate) const INVENTORY_CORRUPT: &str = "inventory_corrupt";

#[cfg(feature = "flux")]
pub(crate) mod check;
#[cfg(feature = "flux")]
pub(crate) mod check_repo;
#[cfg(feature = "flux")]
pub(crate) mod local_files;
#[cfg(feature = "flux")]
pub(crate) mod progress;
mod reservation;
pub(crate) mod runtime;
#[cfg(feature = "flux")]
pub(crate) mod sync;
#[cfg(feature = "flux")]
pub(crate) mod validate;

pub use events::{
    OperationOutput, OperationProgressEvent, OperationSessionEvent, OperationSessionEventKind,
    OperationStage, ProgressTrack, ProgressTrackKind, TaskUsage,
};
#[cfg(feature = "flux")]
pub(crate) use runtime::OperationPublisher;
pub(crate) use runtime::OperationRuntime;

pub(crate) struct LocalInspection {
    pub report: fleet_domain::LocalFileReport,
    pub servers: Vec<fleet_domain::RepoServer>,
    pub mod_names: Vec<String>,
}

#[cfg(not(feature = "flux"))]
pub(crate) fn backend_unavailable() -> crate::ApiError {
    crate::ApiError::new(
        "backend_unavailable",
        "File maintenance is unavailable in this build of Fleet.",
    )
}
