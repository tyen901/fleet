mod progress;
mod scanner;
use crate::inventory::{Inventory, InventoryPolicy};
use flux::{LocalFile, Outcome, Request};
pub use progress::{ScanProgress, ScanSample};
use relative_path::RelativePath;
use std::{collections::BTreeMap, future::Future, io, sync::Arc};
use tokio_util::sync::CancellationToken;

const FLUX_DIRECTORY: &str = "flux";
#[derive(Debug, thiserror::Error)]
pub enum InspectionError {
    #[error("inventory is missing")]
    InventoryMissing,
    #[error("inventory is corrupt: {0}")]
    InventoryCorrupt(String),
    #[error("inventory: {0}")]
    Inventory(String),
    #[error(transparent)]
    File(#[from] io::Error),
    #[error(transparent)]
    Operation(#[from] flux::Error),
    #[error(transparent)]
    Worker(#[from] tokio::task::JoinError),
}
type Result<T> = std::result::Result<T, InspectionError>;
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Check,
    Verify,
    Prepare(InventoryPolicy),
}
type Files = BTreeMap<Arc<RelativePath>, LocalFile>;
pub struct Prepared {
    request: Request,
    inventory: Inventory,
}
impl Prepared {
    pub fn materialize(
        self,
        mut options: flux::Options,
    ) -> (impl Future<Output = Result<Outcome>>, flux::ProgressMonitor) {
        options.workspace =
            Some(RelativePath::new(crate::input::FLEET_DIRECTORY).join(FLUX_DIRECTORY));
        let goal = self.request.goal.clone();
        let (run, monitor) = flux::materialize(self.request, options);
        (
            async move {
                let outcome = run.await?;
                tokio::task::spawn_blocking(move || {
                    let rows = outcome
                        .published
                        .iter()
                        .map(|(path, stamp)| {
                            (
                                path.clone(),
                                LocalFile {
                                    stamp: stamp.clone(),
                                    recipe: goal.files()[path].clone(),
                                },
                            )
                        })
                        .collect();
                    self.inventory
                        .update(&rows, (outcome.deleted_entries > 0).then_some(&goal))?;
                    Ok(outcome)
                })
                .await?
            },
            monitor,
        )
    }
}
async fn inspect(
    mut request: Request,
    mode: Mode,
    cancel: CancellationToken,
    progress: Arc<ScanProgress>,
) -> Result<(bool, Option<Prepared>)> {
    tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            return Err(flux::Error::Cancelled.into());
        }
        let preparing = matches!(mode, Mode::Prepare(_));
        let root = scanner::root(&request.target, preparing)?;
        let inventory = Inventory::open(&root, mode)?;
        let (exact, files) =
            scanner::observe(&root, &inventory, &request.goal, mode, &cancel, &progress)?;
        if cancel.is_cancelled() {
            return Err(flux::Error::Cancelled.into());
        }
        if exact || !preparing {
            return Ok((exact, None));
        }
        request.local = files.into();
        Ok((exact, Some(Prepared { request, inventory })))
    })
    .await?
}
pub async fn check(request: Request, cancel: CancellationToken) -> Result<bool> {
    Ok(inspect(request, Mode::Check, cancel, Default::default())
        .await?
        .0)
}
pub async fn verify(
    request: Request,
    cancel: CancellationToken,
    progress: Arc<ScanProgress>,
) -> Result<bool> {
    Ok(inspect(request, Mode::Verify, cancel, progress).await?.0)
}
pub async fn prepare(
    request: Request,
    cancel: CancellationToken,
    progress: Arc<ScanProgress>,
    policy: InventoryPolicy,
) -> Result<Option<Prepared>> {
    Ok(inspect(request, Mode::Prepare(policy), cancel, progress)
        .await?
        .1)
}

#[cfg(test)]
mod tests;
