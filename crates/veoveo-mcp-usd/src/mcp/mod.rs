//! One typed route table binds requests, outputs, discovery and current permissions.
mod declarations;
mod requirements;
mod setup;
mod tasks;

use futures::StreamExt as _;
use rmcp::{ErrorData as McpError, RoleServer, model::ClientCapabilities, service::RequestContext};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, LazyLock},
    time::Instant,
};
use usd_bevy::instance::UsdInstanceOverrides;
use veoveo_hub_sdk::{
    apps::{AppHtml, AppUri, UiVisibility},
    calls::ToolCall,
    definition::Product,
    hosting::{AppBuilder, ClientContext, DomainServer, RoutePolicy, Routes, ToolError},
    server_contract::McpServerSetup,
};
use veoveo_mcp_artifact::{
    client::ArtifactClient,
    contract::{ArtifactId, ArtifactPermission},
};

use crate::{
    contract::{
        BranchName, InspectStageRequest, ListScenesRequest, PreviewThumbnailRequest,
        ReadyThumbnail, RenderStageRequest, RenderedStage, RepositoryId, RepositorySummary, Scene,
        SceneCollection, SceneListing, StagePath, StageReport, StageThumbnail, StageThumbnails,
        ThumbnailPackageRequest, ThumbnailRequest, ThumbnailSize, ThumbnailStage, ThumbnailStatus,
        ThumbnailsRequest, UsdPermission,
    },
    hub::{Hub, HubError, Reader},
    stage::{self, Scope, StageError},
    thumbnail::Thumbnails,
};

pub use declarations::{REGISTRATION, registration};
pub use requirements::AUTHORIZATION;
use setup::SERVER_SETUP;
pub use setup::UsdContract;
pub use tasks::UsdTasks;

/// The App's address.
pub const APP_URI: &str = "ui://usd/scenes";
/// The App's programmatic resource name.
const APP_NAME: &str = "scenes";
/// The extensions the viewer takes.
pub const VIEWER_EXTENSIONS: [&str; 4] = ["usd", "usda", "usdc", "usdz"];
/// The viewer's public route under the server's mount.
pub const VIEWER_ROUTE: &str = "viewer/";
/// The viewer holds only published files, so the route needs no body and a page's few requests
/// a minute from every open browser fit.
const VIEWER_REQUESTS_PER_MINUTE: u32 = 6000;

/// The App's title.
const APP_TITLE: &str = "USD scenes";
/// What the App adds to the gallery.
const APP_ADAPTER: &str = include_str!("../../assets/scenes.js");

/// The App's document.
pub fn app_document() -> std::io::Result<AppHtml> {
    AppHtml::load(&veoveo_hub_ui::gallery_file(APP_TITLE, APP_ADAPTER)?)
}

pub fn force_setup() {
    LazyLock::force(&SERVER_SETUP);
}

#[derive(Clone)]
pub struct UsdMcp {
    hub: Hub,
    app: AppHtml,
    thumbnails: Thumbnails,
    scenes: Scenes,
}

use crate::scenes::{CatalogPage, Found, Scenes};

/// How many scenes a page holds unless asked.
const PAGE: u32 = 60;
/// The most scenes one page holds.
const MOST_ON_A_PAGE: u32 = 120;
/// How many repositories are read at once.
const READS_AT_ONCE: usize = 8;
/// The most base64 one page answers. A page's other pictures are asked for afterwards.
const MOST_PAGE_BYTES: usize = 3 * 1024 * 1024;
/// One visible batch in the shared gallery.
const MOST_THUMBNAILS: usize = 24;
/// The seed is a small head start. The browser measures the viewport for all further work.
const INITIAL_PREVIEWS: usize = 8;

fn initial_preview_count(request: &ListScenesRequest) -> usize {
    if request.metadata_only
        && request.branch.is_none()
        && !request.include_layers
        && request.repository.is_none()
        && request.path.is_none()
        && request.cursor.is_none()
        && request.search.is_none()
    {
        request
            .ready_previews
            .unwrap_or_default()
            .min(INITIAL_PREVIEWS as u32) as usize
    } else {
        0
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, serde::Serialize)]
struct Publisher {
    label: String,
    deployment: String,
    revision: String,
}

type Collections = BTreeMap<(RepositoryId, BranchName), BTreeMap<String, BTreeSet<Publisher>>>;

fn published_collections(
    resources: &[rmcp::model::Resource],
    selected: Option<(&RepositoryId, &BranchName)>,
) -> (Collections, bool) {
    use veoveo_hub_sdk::publication::{Publication, source};
    let mut groups = Collections::new();
    let mut incomplete = false;
    for descriptor in resources {
        let (source, collection) = match source::<SceneCollection>(descriptor) {
            Ok(None) => continue,
            Ok(Some(pair)) => pair,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        let provider = Publisher {
            label: format!("{} · {}", source.server, collection.path()),
            deployment: source.deployment.to_string(),
            revision: source.revision.clone(),
        };
        let Ok((repository, revision, root)) = collection.resolve(source) else {
            incomplete = true;
            continue;
        };
        let Ok(branch) = stage::frozen_branch(Some(&revision)) else {
            incomplete = true;
            continue;
        };
        if selected.is_some_and(|pair| pair != (&repository, &branch)) {
            continue;
        }
        groups
            .entry((repository, branch))
            .or_default()
            .entry(root)
            .or_default()
            .insert(provider);
    }
    (groups, incomplete)
}

type SceneRow<'a> = (usize, &'a Found, bool);

// The ordered projection is materialized before picture reads. Page its
// positions against the exact publication and row digest, then load media
// only for the selected positions.
struct ScenePositions;
impl veoveo_types::Collection for ScenePositions {
    type Item = usize;
    type Key = usize;
    type Filters = ();
    type Limit = veoveo_types::PageSize<MOST_ON_A_PAGE>;
    type Policy = veoveo_types::RevisionBound;
    const NAME: &'static str = "usd.scenes";
    fn key(index: &usize) -> usize {
        *index
    }
}

fn scene_page(
    caller: &str,
    revision: veoveo_types::Sha256Digest,
    limit: u32,
    cursor: Option<&str>,
    total: usize,
) -> Option<veoveo_types::Page<ScenePositions>> {
    use veoveo_types::{CursorToken, PageSize, Pager, RevisionBound};
    let token = cursor
        .map(|value| CursorToken::parse(Default::default(), value))
        .transpose()
        .ok()?;
    let pager = Pager::<ScenePositions>::new(
        caller,
        (),
        PageSize::new(limit).ok()?,
        RevisionBound::new(revision),
        token.as_ref(),
    )
    .ok()?;
    let start = match pager.after() {
        Some(index) => index.checked_add(1).filter(|start| *start < total)?,
        None => 0,
    };
    let rows = (start..total).take(pager.fetch_limit() as usize).collect();
    pager.finish(rows).ok()
}

fn scene_rows<'a>(
    projections: &'a [CatalogPage],
    request: &ListScenesRequest,
) -> Vec<SceneRow<'a>> {
    let wanted = request
        .search
        .as_deref()
        .map(str::trim)
        .filter(|search| !search.is_empty())
        .map(str::to_lowercase);
    let holds = |name: &str| {
        wanted
            .as_ref()
            .is_none_or(|wanted| name.to_lowercase().contains(wanted))
    };
    projections
        .iter()
        .enumerate()
        .flat_map(|(index, page)| {
            let holds = &holds;
            page.items.iter().filter_map(move |entry| {
                let matches = request.path.as_ref().map_or_else(
                    || {
                        (request.include_layers || !entry.layer)
                            && (holds(&entry.found.name) || holds(&entry.found.path))
                    },
                    |path| entry.found.path == path.as_str(),
                );
                matches.then_some((index, &entry.found, entry.layer))
            })
        })
        .collect()
}

fn page_indexing(
    page: &[SceneRow<'_>],
    mut scan: impl FnMut(usize) -> bool,
) -> HashMap<usize, bool> {
    let mut indexing = HashMap::new();
    for &(repository, _, _) in page {
        indexing
            .entry(repository)
            .or_insert_with(|| scan(repository));
    }
    indexing
}

impl UsdMcp {
    pub fn new(hub: Hub, app: AppHtml, thumbnails: Thumbnails) -> Self {
        Self {
            hub,
            app,
            thumbnails,
            scenes: Scenes::default(),
        }
    }

    fn reader(&self, context: &RequestContext<RoleServer>) -> Result<Reader, McpError> {
        Ok(Reader {
            hub: self.hub.clone(),
            client: context.client()?,
        })
    }

    async fn list_scenes(
        &self,
        request: ListScenesRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<SceneListing, ToolError> {
        let started = Instant::now();
        let reader = self.reader(&context)?;
        let selected = match (&request.repository, &request.branch) {
            (None, None) if request.path.is_none() => None,
            (Some(repository), Some(branch))
                if stage::frozen_branch(branch.as_str().strip_prefix('@')).is_ok() =>
            {
                Some((repository, branch))
            }
            _ => {
                return Err(ToolError::Rejected(
                    "select a published repository and exact @revision together".into(),
                ));
            }
        };
        let initial = initial_preview_count(&request);
        let limit = request.limit.unwrap_or(PAGE).clamp(1, MOST_ON_A_PAGE);
        let identity = veoveo_hub_sdk::hosting::hub_identity(&context)?;
        let caller = serde_json::to_string(&(
            &identity.authority.tenant,
            &identity.actor.id,
            &identity.profile,
            &identity.deployment,
        ))
        .expect("serializable caller");
        let listing = reader.client.delegated_resources().await.map_err(|_| {
            ToolError::Rejected("scene publication discovery is unavailable".into())
        })?;
        let discovery_ms = started.elapsed().as_millis() as u64;
        let selecting = Instant::now();
        let (collections, invalid) = published_collections(&listing.items, selected);
        let mut incomplete = invalid || !listing.is_complete();
        let mut gathered = Vec::new();
        let mut reads = futures::stream::iter(collections)
            .map(|((repository, branch), roots)| {
                let reader = &reader;
                async move {
                    let paths = roots.keys().cloned().collect();
                    let held = self
                        .scenes
                        .collection(reader, &repository, &branch, paths)
                        .await?;
                    Ok::<_, HubError>((repository, branch, roots, held))
                }
            })
            .buffered(READS_AT_ONCE);
        while let Some(result) = reads.next().await {
            match result {
                Ok(group) => gathered.push(group),
                Err(_) => incomplete = true,
            }
        }
        let selection_ms = selecting.elapsed().as_millis() as u64;
        let projections: Vec<_> = gathered
            .iter()
            .map(|(repository, _, _, held)| held.catalog(&reader, repository, false))
            .collect();
        let matching = scene_rows(&projections, &request);
        let total = matching.len();
        let mut digest = Sha256::new();
        digest.update(
            serde_json::to_vec(&(
                &request.repository,
                &request.branch,
                &request.search,
                &request.path,
                request.include_layers,
                request.metadata_only,
                incomplete,
            ))
            .expect("serializable listing filters"),
        );
        for (repo, revision, roots, _) in &gathered {
            digest.update(
                serde_json::to_vec(&(repo, revision, roots)).expect("serializable collection"),
            );
        }
        for (index, item, layer) in &matching {
            digest.update(index.to_be_bytes());
            digest.update([u8::from(*layer)]);
            digest.update(item.path.as_bytes());
            digest.update([0]);
        }
        let selection = veoveo_types::Sha256Digest::from_bytes(digest.finalize().into());
        let Some(positions) =
            scene_page(&caller, selection, limit, request.cursor.as_deref(), total)
        else {
            return Ok(SceneListing {
                restart: true,
                incomplete,
                scenes: vec![],
                total: None,
                next_cursor: None,
                indexing: false,
            });
        };
        let page: Vec<_> = positions
            .items()
            .iter()
            .map(|index| matching[*index])
            .collect();
        let repos_indexing = if request.path.is_none() {
            page_indexing(&page, |index| {
                let (repository, _, _, held) = &gathered[index];
                let now = held.catalog(&reader, repository, true);
                now.indexing || !Arc::ptr_eq(&projections[index].items, &now.items)
            })
        } else {
            HashMap::new()
        };
        let indexing = repos_indexing.values().any(|&indexing| indexing);
        let mut previews = Vec::new();
        let mut scenes = Vec::with_capacity(page.len());
        for (index, scene, layer) in page {
            let (repository, branch, roots, held) = &gathered[index];
            let Ok(path) = StagePath::parse(scene.path.as_str()) else {
                continue;
            };
            if request.path.is_some() {
                reader
                    .probe(repository, branch, path.as_str())
                    .await
                    .map_err(|error| refused("reading the stage", error))?;
            }
            let authored_cover = held.has_authored_cover(&path);
            if !request.metadata_only {
                previews.push(ThumbnailStage {
                    repository: repository.clone(),
                    branch: branch.clone(),
                    path: path.clone(),
                    authored_cover,
                });
            }
            let publishers = roots
                .iter()
                .filter(|(root, _)| crate::scenes::under(path.as_str(), root))
                .flat_map(|(_, publishers)| publishers.iter().map(|p| p.label.clone()))
                .collect::<BTreeSet<_>>();
            scenes.push(Scene {
                name: scene.name.clone(),
                path,
                size: scene.size,
                repository: Some(RepositorySummary {
                    id: repository.clone(),
                    name: publishers.into_iter().collect::<Vec<_>>().join(", "),
                }),
                picture: None,
                revision: held.revision.clone(),
                layer,
                indexing: repos_indexing.get(&index).copied().unwrap_or_default(),
                authored_cover,
            });
        }
        let mut base64_bytes = 0;
        if !previews.is_empty() {
            let pictures = self
                .thumbnails
                .ready_batch(
                    &reader,
                    &self.scenes,
                    previews,
                    ThumbnailSize::Small,
                    MOST_PAGE_BYTES,
                )
                .await;
            for (scene, picture) in scenes.iter_mut().zip(pictures) {
                if picture.status == ThumbnailStatus::Ready {
                    base64_bytes += picture.data.as_ref().map_or(0, String::len);
                    scene.picture = Some(StageThumbnail {
                        media_type: picture.media_type,
                        data: picture.data,
                    });
                }
            }
        }
        let (initial_ready, initial_bytes, initial_ms) = self
            .thumbnails
            .initial_pictures(&self.scenes, &mut scenes, initial)
            .await;
        tracing::info!(
            metadata_only = request.metadata_only,
            repositories = gathered.len(),
            scenes = scenes.len(),
            page_catalogs = repos_indexing.len(),
            indexing,
            discovery_ms,
            selection_ms,
            base64_bytes,
            initial_previews = initial,
            initial_ready,
            initial_bytes,
            initial_ms,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "usd scene listing"
        );
        Ok(SceneListing {
            restart: false,
            incomplete,
            scenes,
            total: Some(total as u64),
            next_cursor: positions
                .next_cursor()
                .map(|token| token.as_str().to_owned()),
            indexing,
        })
    }

    async fn inspect_stage(
        &self,
        request: InspectStageRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<StageReport, ToolError> {
        let reader = self.reader(&context)?;
        let gathered = stage::gather(
            &reader,
            &request.repository,
            &request.branch,
            &request.path,
            Scope::Layers,
            &UsdInstanceOverrides::default(),
        )
        .await
        .map_err(stage_refused)?;
        stage::report(gathered, request.repository, request.branch)
            .await
            .map_err(stage_refused)
    }

    async fn thumbnail(
        &self,
        request: ThumbnailRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<StageThumbnail, ToolError> {
        let reader = self.reader(&context)?;
        self.thumbnails
            .thumbnail(&reader, &request)
            .await
            .map_err(|error| refused("reading the stage", error))
    }

    async fn thumbnails(
        &self,
        request: ThumbnailsRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<StageThumbnails, ToolError> {
        if request.stages.len() > MOST_THUMBNAILS {
            return Err(ToolError::Rejected(format!(
                "at most {MOST_THUMBNAILS} stages fit a thumbnail request"
            )));
        }
        let reader = self.reader(&context)?;
        Ok(StageThumbnails {
            thumbnails: self
                .thumbnails
                .ready_batch(
                    &reader,
                    &self.scenes,
                    request.stages,
                    request.size,
                    MOST_PAGE_BYTES,
                )
                .await,
        })
    }

    async fn preview_thumbnail(
        &self,
        request: PreviewThumbnailRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadyThumbnail, ToolError> {
        let reader = self.reader(&context)?;
        let authored_cover = request.stage.authored_cover;
        self.thumbnails
            .gallery_preview(
                &reader,
                &self.scenes,
                &request.stage.thumbnail(request.size),
                authored_cover,
            )
            .await
            .map_err(|error| refused("reading the stage", error))
    }

    async fn thumbnail_package(
        &self,
        request: ThumbnailPackageRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<StageThumbnail, ToolError> {
        let id = ArtifactId::parse(request.artifact_id)
            .map_err(|error| ToolError::Rejected(error.to_string()))?;
        let client = ArtifactClient::new(context.client()?, self.hub.http().clone());
        self.thumbnails
            .artifact_package(&client, id, request.size)
            .await
            .map_err(|error| ToolError::Rejected(error.to_string()))
    }

    async fn render_stage(
        &self,
        _: RenderStageRequest,
        _: RequestContext<RoleServer>,
    ) -> Result<Product<RenderedStage>, McpError> {
        Err(McpError::missing_required_client_capability(
            ClientCapabilities::builder().enable_tasks().build(),
        ))
    }
}

fn refused(what: &str, error: HubError) -> ToolError {
    ToolError::Rejected(format!("{what}: {error}"))
}

fn stage_refused(error: StageError) -> ToolError {
    ToolError::Rejected(format!("reading the stage: {error}"))
}

fn policy(permission: UsdPermission) -> RoutePolicy {
    RoutePolicy::permission(permission).expect("the server's permission")
}

fn app() -> AppUri {
    AppUri::parse(APP_URI).expect("the App's address")
}

static ROUTES: LazyLock<Routes<UsdMcp>> = LazyLock::new(|| {
    Routes::<UsdMcp>::builder(policy(UsdPermission::StagesRead))
        .uses(ArtifactPermission::ArtifactsRead.name())
        .uses(ArtifactPermission::ArtifactsWrite.name())
        .calls_hub()
        .publication(SceneCollection::new("examples", "assets").expect("USD example collection"))
        .public_route(VIEWER_ROUTE, 1, VIEWER_REQUESTS_PER_MINUTE)
        .viewer(&VIEWER_EXTENSIONS, VIEWER_ROUTE)
        .tool::<ListScenesRequest, _, _>(
            "List USD scenes from active MCP collections. Results name the exact revision for each stage. Pass repository and branch @revision together to narrow published choices. metadata_only skips picture checks. include_layers includes supporting layers. An incomplete listing can omit sources. Pass nextCursor unchanged as cursor with the same filters and limit. On restart discard earlier pages and list again without a cursor.",
            policy(UsdPermission::StagesRead),
            |domain, request, context| async move { domain.list_scenes(request, context).await },
        )
        .tool::<InspectStageRequest, _, _>(
            "Report what a USD stage in a Lore repository holds: its layers, up axis, units, time range, prims by type, cameras, variant sets, payloads and missing files.",
            policy(UsdPermission::StagesRead),
            |domain, request, context| async move { domain.inspect_stage(request, context).await },
        )
        .task::<RenderStageRequest, _, _>(
            "Render one frame of a USD stage in a Lore repository on the GPU, as a Task, and store it as a PNG in Artifact, with metadata naming the repository, revision and path. The product's `resultUri` is the PNG.",
            policy(UsdPermission::StagesRender),
            |domain, request, context| async move { domain.render_stage(request, context).await.map_err(Into::into) },
        )
        .tool::<ThumbnailRequest, _, _>(
            "Draw a picture of a USD stage in a Lore repository, or say there is none, for a gallery. The first call for a stage draws it on the GPU; later ones answer from what the stage's content drew.",
            policy(UsdPermission::StagesRead),
            |domain, request, context| async move { domain.thumbnail(request, context).await },
        )
        .tool::<ThumbnailsRequest, _, _>(
            "Check the readiness of pictures for up to 24 stages. Returns one result per stage in the same order. A pending result can be requested from preview_thumbnail.",
            policy(UsdPermission::StagesRead),
            |domain, request, context| async move { domain.thumbnails(request, context).await },
        )
        .tool::<PreviewThumbnailRequest, _, _>(
            "Draw a preview of one USD stage and report its availability.",
            policy(UsdPermission::StagesRead),
            |domain, request, context| async move { domain.preview_thumbnail(request, context).await },
        )
        .tool::<ThumbnailPackageRequest, _, _>(
            "Draw a thumbnail of a self-contained USDZ stored in Artifact, under the caller's current grant.",
            policy(UsdPermission::StagesRead),
            |domain, request, context| async move { domain.thumbnail_package(request, context).await },
        )
        .app(
            AppBuilder::new(app(), APP_NAME)
                .title(APP_TITLE)
                .description("The USD scenes you can read, as a gallery. Choosing one shows a larger picture and opens it in the viewer.")
                .policy(policy(UsdPermission::StagesRead))
                .reader(|domain: UsdMcp, _| async move { Ok(domain.app.clone()) }),
        )
        .app_tools(&app(), &[ListScenesRequest::TOOL], &[UiVisibility::Model, UiVisibility::App])
        .app_tools(&app(), &[ThumbnailRequest::TOOL, ThumbnailsRequest::TOOL, PreviewThumbnailRequest::TOOL], &[UiVisibility::App])
        .build()
});

impl DomainServer for UsdMcp {
    type Contract = UsdContract;
    fn setup() -> &'static McpServerSetup<UsdContract> {
        &SERVER_SETUP
    }
    fn routes() -> &'static Routes<Self> {
        &ROUTES
    }
}

#[cfg(test)]
mod tests {
    use super::{initial_preview_count, page_indexing, scene_rows};
    use crate::{
        contract::{BranchName, ListScenesRequest},
        scenes::{CatalogEntry, CatalogPage, Found},
    };

    #[test]
    fn published_roots_follow_the_admitted_provider_and_allow_a_historical_selection() {
        let declaration = |name: &str, root: &str| {
            serde_json::from_value::<rmcp::model::Resource>(serde_json::json!({
                "uri": format!("gallery://scene-collections/{name}"), "name": name,
                "_meta": {
                    "ai.veoveo/usd":{"revision":1,"name":name,"root":root},
                    "ai.veoveo/source":{
                        "repository":"ab".repeat(16),"server":"gallery","branch":"experiment",
                        "deployment":"019a5b30-0000-7000-8000-000000000002","revision":"b".repeat(64)
                    }
                }
            })).unwrap()
        };
        let current = declaration("current", "floor");
        let mut earlier = declaration("earlier", "hall");
        earlier
            .meta
            .as_mut()
            .unwrap()
            .0
            .get_mut("ai.veoveo/usd")
            .unwrap()["pin"] =
            serde_json::json!({"repository":"cd".repeat(16),"revision":"a".repeat(64)});
        let mut unbound = declaration("unbound", "hidden");
        unbound.meta.as_mut().unwrap().0.remove("ai.veoveo/source");
        let (groups, incomplete) =
            super::published_collections(&[current.clone(), earlier, unbound], None);
        assert!(incomplete);
        assert_eq!(groups.len(), 2);
        let historical = groups
            .keys()
            .find(|(repo, _)| repo.as_str() == "cd".repeat(16))
            .unwrap();
        assert_eq!(historical.1.as_str(), format!("@{}", "a".repeat(64)));
        let (withdrawn, incomplete) =
            super::published_collections(&[current], Some((&historical.0, &historical.1)));
        assert!(!incomplete);
        assert!(withdrawn.is_empty());
    }

    #[test]
    fn a_cursor_needs_the_same_selection_and_a_real_continuation() {
        let page = |reader, byte, limit, cursor| {
            super::scene_page(
                reader,
                veoveo_types::Sha256Digest::from_bytes([byte; 32]),
                limit,
                cursor,
                4,
            )
        };
        let first = page("one", 1, 2, None).unwrap();
        assert_eq!(first.items(), &[0, 1]);
        let cursor = Some(first.next_cursor().unwrap().as_str());
        let last = page("one", 1, 2, cursor).unwrap();
        assert_eq!(last.items(), &[2, 3]);
        assert!(last.next_cursor().is_none());
        assert!(page("two", 1, 2, cursor).is_none());
        assert!(page("one", 2, 2, cursor).is_none());
        assert!(page("one", 1, 1, cursor).is_none());
        assert!(page("one", 1, 2, Some("1")).is_none());
        assert!(page("one", 1, 2, Some(&"a".repeat(4097))).is_none());
        let wire = serde_json::to_value(super::SceneListing {
            next_cursor: cursor.map(str::to_owned),
            restart: false,
            incomplete: false,
            scenes: vec![],
            total: Some(4),
            indexing: false,
        })
        .unwrap();
        assert_eq!(wire["nextCursor"].as_str(), cursor);
        assert!(wire.get("next").is_none());
    }

    #[test]
    fn the_setup_and_documents_admit() {
        std::sync::LazyLock::force(&super::SERVER_SETUP);
        assert!(super::setup::SERVER_DOCS.agent_manual().is_some());
    }

    #[test]
    fn the_routes_declare_the_hub_artifact_and_the_viewer() {
        let authorization = super::ROUTES.authorization();
        assert!(authorization.calls_hub);
        let surfaces = super::ROUTES.surfaces().expect("the viewer's surfaces");
        let viewer = surfaces.viewer.expect("the viewer");
        assert_eq!(viewer.route.as_str(), "/usd/viewer/");
        assert_eq!(viewer.extensions.len(), 4);
    }
    fn provisional(paths: &[&str]) -> CatalogPage {
        CatalogPage {
            items: paths
                .iter()
                .map(|path| CatalogEntry {
                    found: Found {
                        name: (*path).to_owned(),
                        path: (*path).to_owned(),
                        size: None,
                        address: "fixture".to_owned(),
                    },
                    layer: false,
                })
                .collect::<Vec<_>>()
                .into(),
            indexing: false,
        }
    }

    #[test]
    fn pictures_do_not_change_which_scenes_are_listed() {
        let mut page = provisional(&["first.usda", "first/root.usda", "other.usda"]);
        std::sync::Arc::get_mut(&mut page.items).unwrap()[1].layer = true;
        let projections = [page];
        for metadata_only in [false, true] {
            for include_layers in [false, true] {
                let request = ListScenesRequest {
                    metadata_only,
                    include_layers,
                    search: Some("FIRST".into()),
                    ..Default::default()
                };
                let rows = scene_rows(&projections, &request);
                assert_eq!(rows.len(), if include_layers { 2 } else { 1 });
                assert_eq!(rows[0].1.path, "first.usda");
                assert!(!rows[0].2);
                if include_layers {
                    assert_eq!(rows[1].1.path, "first/root.usda");
                    assert!(rows[1].2);
                }
            }
        }
    }

    #[test]
    fn only_repositories_on_the_requested_page_start_catalog_work() {
        let projections = vec![
            provisional(&["a.usda", "b.usda"]),
            provisional(&["secondary.usda"]),
        ];
        let all = scene_rows(&projections, &ListScenesRequest::default());
        let mut scheduled = Vec::new();
        let indexing = page_indexing(&all[..2], |repo| {
            scheduled.push(repo);
            true
        });
        assert_eq!(scheduled, [0]);
        assert!(!indexing.contains_key(&1));

        let following = page_indexing(&all[2..], |repo| {
            scheduled.push(repo);
            true
        });
        assert_eq!(following.get(&1), Some(&true));
        let search = scene_rows(
            &projections,
            &ListScenesRequest {
                search: Some("secondary".into()),
                ..Default::default()
            },
        );
        let indexing = page_indexing(&search, |repo| {
            scheduled.push(repo);
            true
        });
        assert_eq!(indexing.get(&1), Some(&true));
        assert_eq!(scheduled, [0, 1, 1]);
    }

    #[test]
    fn only_an_explicit_unfiltered_first_metadata_page_gets_pictures() {
        let initial = ListScenesRequest {
            metadata_only: true,
            ..Default::default()
        };
        assert_eq!(initial_preview_count(&initial), 0);
        let requested = ListScenesRequest {
            ready_previews: Some(99),
            ..initial
        };
        assert_eq!(initial_preview_count(&requested), 8);
        for other in [
            ListScenesRequest {
                cursor: Some("60".to_owned()),
                ..requested.clone()
            },
            ListScenesRequest {
                search: Some("robot".to_owned()),
                ..requested.clone()
            },
            ListScenesRequest {
                include_layers: true,
                ..requested.clone()
            },
            ListScenesRequest {
                metadata_only: false,
                ..requested.clone()
            },
            ListScenesRequest {
                branch: Some(BranchName::parse(format!("@{}", "a".repeat(64))).unwrap()),
                ..requested
            },
        ] {
            assert_eq!(initial_preview_count(&other), 0);
        }
    }
}
