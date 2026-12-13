use crate::operations::{local_files, CompletedOperation, OperationPublisher, OperationStage};
use fleet_domain::health::VerificationKind;
use fleet_domain::Profile;
use std::path::Path;
use tokio_util::sync::CancellationToken;

pub(crate) async fn validate(
    profile: &Profile,
    state_root: &Path,
    publisher: OperationPublisher,
    cancellation: CancellationToken,
) -> Result<CompletedOperation, crate::ApiError> {
    publisher.stage(OperationStage::Validating);
    publisher.stage(OperationStage::LoadingExpectedState);
    let input = local_files::load(profile, state_root, VerificationKind::ByteExact).await?;
    publisher.stage(OperationStage::VerifyingInventory);
    local_files::inspect(
        input,
        cancellation,
        local_files::Inspection::Verify(&publisher),
    )
    .await
    .map(|local| CompletedOperation { local, repo: None })
}
