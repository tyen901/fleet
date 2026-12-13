use crate::operations::{
    check_repo, local_files, CompletedOperation, OperationPublisher, OperationStage,
};
use fleet_domain::health::VerificationKind;
use fleet_domain::Profile;
use std::path::Path;
use tokio_util::sync::CancellationToken;

pub(crate) async fn check(
    profile: &Profile,
    state_root: &Path,
    publisher: OperationPublisher,
    cancellation: CancellationToken,
) -> Result<CompletedOperation, crate::ApiError> {
    publisher.stage(OperationStage::Validating);
    publisher.stage(OperationStage::LoadingExpectedState);
    let input = local_files::load(profile, state_root, VerificationKind::Fast).await?;
    let revision = input.assessment.applied_revision.clone();
    let hints = input.assessment.http_hints.clone();
    publisher.stage(OperationStage::VerifyingInventory);
    let (repo, inventory) = tokio::join!(
        async {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => None,
                report = check_repo::check_repo(profile, revision, hints.as_ref()) => Some(report),
            }
        },
        local_files::inspect(input, cancellation.clone(), local_files::Inspection::Check)
    );
    if cancellation.is_cancelled() {
        return Err(crate::ApiError::new("canceled", "Canceled"));
    }
    publisher.stage(OperationStage::Finalizing);
    Ok(CompletedOperation {
        repo,
        local: inventory?,
    })
}
