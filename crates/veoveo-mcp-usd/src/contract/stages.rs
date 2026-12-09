//! The tools: finding scenes, reporting what a stage holds and rendering it.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use veoveo_hub_sdk::definition::Product;

use super::{BranchName, PrimPath, RepositoryId, StagePath, UsdProvider};

/// The format of a stage's report.
pub const STAGE_FORMAT: &str = "https://veoveo.ai/formats/usd-stage";
/// The format of a finished render.
pub const RENDERED_FORMAT: &str = "https://veoveo.ai/formats/usd-render";
/// The branch `list_scenes` reads when none is named.
pub const DEFAULT_BRANCH: &str = "main";
/// The most entries one list of a report holds.
pub const MAX_LISTED: usize = 500;

/// The arguments of `list_scenes`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[veoveo_hub_sdk::tool(provider = UsdProvider, output = SceneListing, name = "list_scenes")]
pub struct ListScenesRequest {
    /// The repository whose scenes to list. Without one, lists the repositories you can read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<RepositoryId>,
    /// The branch to read; `main` by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<BranchName>,
    /// The scenes of every repository you can read, instead of naming one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    /// Find scenes whose name holds this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    /// The `next` of the page before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// How many scenes, at most 120.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Return the browser's scene catalog without checking for kept pictures.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub metadata_only: bool,
    /// First-page small cache hits, at most eight, for an unfiltered metadata listing of all repositories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_previews: Option<u32>,
    /// Include supporting USD layers in the browser catalog.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_layers: bool,
    /// Resolve a specific stage in `repository`, including supporting layers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<StagePath>,
}

/// A repository the caller can read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositorySummary {
    pub id: RepositoryId,
    pub name: String,
}

/// A folder at a repository's top level whose root stage bears its name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Scene {
    /// The folder's name, or the stage's when it has no folder of its own.
    pub name: String,
    /// The stage to open.
    pub path: StagePath,
    /// The bytes of the folder, as the Hub lists them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// The repository it is in, when `all` asked for every repository's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<RepositorySummary>,
    /// Its small picture, when `all` or a page has one ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<StageThumbnail>,
    /// The exact repository revision for a browser catalog item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The browser found this file as a supporting layer of another scene.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub layer: bool,
    /// This repository's scene classification is still being checked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub indexing: bool,
    /// The repository lists an authored companion picture for the browser to check.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub authored_cover: bool,
}

/// What `list_scenes` answers: the repositories, or the scenes of one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(veoveo_hub_sdk::SingleOutput)]
pub struct SceneListing {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repositories: Vec<RepositorySummary>,
    /// The repository `scenes` belong to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<RepositoryId>,
    /// The branch `scenes` were read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<BranchName>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scenes: Vec<Scene>,
    /// How many scenes there are in all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Asks for the next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// A background scan is checking scene and layer identities for the browser.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub indexing: bool,
}

/// How large a thumbnail to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ThumbnailSize {
    /// For a gallery's card: 480 pixels wide.
    #[default]
    Small,
    /// For a closer look: 1280 pixels wide.
    Large,
}

/// The arguments of `thumbnail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[veoveo_hub_sdk::tool(provider = UsdProvider, output = StageThumbnail, name = "thumbnail")]
pub struct ThumbnailRequest {
    pub repository: RepositoryId,
    pub branch: BranchName,
    /// The root stage.
    pub path: StagePath,
    #[serde(default)]
    pub size: ThumbnailSize,
}

/// Ask for the thumbnail of an immutable USDZ in Artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[veoveo_hub_sdk::tool(provider = UsdProvider, output = StageThumbnail, name = "thumbnail_package")]
pub struct ThumbnailPackageRequest {
    /// Artifact's canonical UUIDv7 identifier, validated by Artifact's native type before a read.
    pub artifact_id: String,
    #[serde(default)]
    pub size: ThumbnailSize,
}

/// A stage's picture, or none when it could not be drawn.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(veoveo_hub_sdk::SingleOutput)]
pub struct StageThumbnail {
    /// The picture's media type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    /// The picture, in base64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

/// The source of a stage thumbnail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThumbnailStage {
    pub repository: RepositoryId,
    pub branch: BranchName,
    pub path: StagePath,
    /// Check the stage's conventional authored cover before using the renderer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub authored_cover: bool,
}

impl ThumbnailStage {
    pub fn thumbnail(self, size: ThumbnailSize) -> ThumbnailRequest {
        ThumbnailRequest {
            repository: self.repository,
            branch: self.branch,
            path: self.path,
            size,
        }
    }
}

/// The arguments of an app's single-stage preview with a typed draw outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[veoveo_hub_sdk::tool(provider = UsdProvider, output = ReadyThumbnail, name = "preview_thumbnail")]
pub struct PreviewThumbnailRequest {
    pub stage: ThumbnailStage,
    #[serde(default)]
    pub size: ThumbnailSize,
}

/// The arguments of the cache-only `thumbnails` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[veoveo_hub_sdk::tool(provider = UsdProvider, output = StageThumbnails, name = "thumbnails")]
pub struct ThumbnailsRequest {
    /// The visible stages, at most 24.
    pub stages: Vec<ThumbnailStage>,
    #[serde(default)]
    pub size: ThumbnailSize,
}

/// Whether a stage's picture can be served now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ThumbnailStatus {
    /// The picture and all its contributing reads were verified.
    Ready,
    /// The single-stage tool can still provide a picture.
    Pending,
    /// A previous attempt recorded why this stage could not be drawn.
    Unavailable,
    /// This request could not verify the source. A later request can try again.
    Error,
}

/// A recorded reason this composition had no picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ThumbnailUnavailable {
    NoVisibleGeometry,
    MissingDependencies,
    PackageNeedsExternalFiles,
    RenderFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(veoveo_hub_sdk::SingleOutput)]
pub struct ReadyThumbnail {
    pub status: ThumbnailStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ThumbnailUnavailable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

/// What `thumbnails` answers, in request order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(veoveo_hub_sdk::SingleOutput)]
pub struct StageThumbnails {
    pub thumbnails: Vec<ReadyThumbnail>,
}

/// The arguments of `inspect_stage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[veoveo_hub_sdk::tool(provider = UsdProvider, output = StageReport, name = "inspect_stage")]
pub struct InspectStageRequest {
    pub repository: RepositoryId,
    pub branch: BranchName,
    /// The root stage, relative to the repository's top.
    pub path: StagePath,
}

/// How many prims of a schema type a stage holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TypeCount {
    pub type_name: String,
    pub count: u64,
}

/// A variant set on a prim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VariantSetReport {
    pub prim: String,
    pub set: String,
    /// The effective selection, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<String>,
    pub options: Vec<String>,
}

/// What a stage holds, read as the caller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(veoveo_hub_sdk::SingleOutput)]
pub struct StageReport {
    /// `https://veoveo.ai/formats/usd-stage`.
    pub format: String,
    pub repository: RepositoryId,
    pub branch: BranchName,
    pub path: StagePath,
    /// The root file's content address in Lore.
    pub address: String,
    /// The files read, by their paths in the repository.
    pub layers: Vec<String>,
    /// The bytes read.
    pub bytes: u64,
    /// Files the stage asks for that the repository does not hold, and files it names that
    /// this report did not need, such as textures.
    pub missing: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_axis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meters_per_unit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_prim: Option<String>,
    pub start_time_code: f64,
    pub end_time_code: f64,
    pub time_codes_per_second: f64,
    /// How many prims the composed stage holds.
    pub prims: u64,
    /// Prims by schema type, the most numerous first.
    pub types: Vec<TypeCount>,
    pub cameras: Vec<String>,
    pub variant_sets: Vec<VariantSetReport>,
    /// Prims with a payload.
    pub payloads: Vec<String>,
    /// Whether a list stopped at its limit.
    pub truncated: bool,
}

/// Where a render looks from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum RenderCamera {
    /// Through one of the stage's cameras.
    Prim { prim: PrimPath },
    /// From an eye at a focus, in world space.
    Look { eye: [f32; 3], focus: [f32; 3] },
}

/// One variant selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VariantChoice {
    pub prim: PrimPath,
    pub set: String,
    pub selection: String,
}

/// The arguments of `render_stage`, which runs as a Task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[veoveo_hub_sdk::tool(provider = UsdProvider, output = Product<RenderedStage>, name = "render_stage", task = true)]
pub struct RenderStageRequest {
    pub repository: RepositoryId,
    pub branch: BranchName,
    /// The root stage, relative to the repository's top.
    pub path: StagePath,
    /// The time code to draw; the stage's start by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<f64>,
    /// Where to look from; by default the whole stage is framed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<RenderCamera>,
    /// Variant selections to apply first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<VariantChoice>,
}

/// What a render stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(veoveo_hub_sdk::SingleOutput)]
pub struct RenderedStage {
    /// `https://veoveo.ai/formats/usd-render`.
    pub format: String,
    pub repository: RepositoryId,
    pub branch: BranchName,
    pub path: StagePath,
    /// The branch's tip when the root was read, when the Hub names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The root file's content address in Lore.
    pub address: String,
    /// The PNG's size in bytes.
    pub size: u64,
    /// The GPU that drew it.
    pub adapter: String,
    /// How long the child took.
    pub render_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_listing_checks_for_pictures_unless_opted_out() {
        let ordinary: ListScenesRequest = serde_json::from_str(r#"{"all":true}"#).unwrap();
        let metadata: ListScenesRequest =
            serde_json::from_str(r#"{"all":true,"metadata_only":true}"#).unwrap();
        assert!(!ordinary.metadata_only);
        assert!(metadata.metadata_only);
        assert_eq!(
            serde_json::to_value(ordinary).unwrap(),
            serde_json::json!({"all": true})
        );
    }

    #[test]
    fn a_render_camera_is_a_prim_or_a_look() {
        let prim: RenderCamera = serde_json::from_str(r#"{"prim":"/World/Cam"}"#).unwrap();
        assert_eq!(
            prim,
            RenderCamera::Prim {
                prim: PrimPath::parse("/World/Cam").unwrap()
            }
        );
        let look: RenderCamera =
            serde_json::from_str(r#"{"eye":[1,2,3],"focus":[4,5,6]}"#).unwrap();
        assert_eq!(
            look,
            RenderCamera::Look {
                eye: [1.0, 2.0, 3.0],
                focus: [4.0, 5.0, 6.0]
            }
        );
        assert!(serde_json::from_str::<RenderCamera>(r#"{"prim":"World"}"#).is_err());
    }

    #[test]
    fn a_render_request_needs_a_repository_branch_and_path() {
        let request: RenderStageRequest = serde_json::from_str(
            r#"{"repository":"r","branch":"main","path":"a/a.usda","time":3}"#,
        )
        .unwrap();
        assert_eq!(request.time, Some(3.0));
        assert!(serde_json::from_str::<RenderStageRequest>(r#"{"repository":"r"}"#).is_err());
    }
}
