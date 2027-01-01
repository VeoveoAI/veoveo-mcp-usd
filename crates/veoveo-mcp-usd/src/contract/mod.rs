//! The server's public types. Consumers select `default-features = false,
//! features = ["contract"]`, which builds without a runtime dependency.

mod calls;
mod collection;
pub use calls::UsdProvider;
pub use collection::SceneCollection;
mod ids;
mod permissions;
mod resource;
mod stages;

pub use ids::{BranchName, PrimPath, RepositoryId, StagePath, UsdIdError};
pub use permissions::{UsdPermission, UsdScope};
pub use resource::{UsdDocument, UsdResource, UsdResourceError};
pub use stages::{
    InspectStageRequest, ListScenesRequest, MAX_LISTED, PreviewThumbnailRequest, RENDERED_FORMAT,
    ReadyThumbnail, RenderCamera, RenderStageRequest, RenderedStage, RepositorySummary,
    STAGE_FORMAT, Scene, SceneListing, StageReport, StageThumbnail, StageThumbnails,
    ThumbnailPackageRequest, ThumbnailRequest, ThumbnailSize, ThumbnailStage, ThumbnailStatus,
    ThumbnailUnavailable, ThumbnailsRequest, TypeCount, VariantChoice, VariantSetReport,
};
