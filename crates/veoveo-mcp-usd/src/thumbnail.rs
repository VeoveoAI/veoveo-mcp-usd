//! A stage's picture for a gallery: one frame drawn on the GPU as the caller, kept by the content
//! it was drawn from. A complete exact local tree can prove those bytes under the caller's current
//! repository grant. Unproven contributors, including linked layers, still need authorized file reads.
mod authored;
mod local;
mod package;

pub(crate) use authored::{cover_path, is_cover_path};

use std::{
    borrow::Borrow,
    collections::{BTreeMap, HashMap},
    future::Future,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, anyhow};
use base64::Engine as _;
use futures::{StreamExt as _, TryStreamExt as _, stream};
use sha2::{Digest, Sha256};
use tokio::sync::{OnceCell, Semaphore};
use usd_bevy::instance::UsdInstanceOverrides;

use crate::{
    contract::{
        BranchName, ReadyThumbnail, RepositoryId, StageThumbnail, ThumbnailRequest, ThumbnailSize,
        ThumbnailStage, ThumbnailStatus, ThumbnailUnavailable,
    },
    hub::{HubError, Probe, Reader},
    render::NoVisibleGeometry,
    scenes::Scenes,
    stage::{self, Scope, StageError},
    work::{self, FRAME},
};

/// Changes when what is drawn changes, so that older pictures are drawn again.
const RECIPE: &str = "3";
/// The width of a small picture. A large one is the frame as it was rendered.
const SMALL_WIDTH: u32 = 480;
/// How long a stage that could not be drawn is left before it is tried again.
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
/// The longest one picture may take.
const DRAW_TIMEOUT: Duration = Duration::from_secs(180);
/// How many stages draw at once. Each one composes the whole stage, on a GPU others use too.
const CONCURRENT_DRAWS: usize = 4;
/// Keeps a gallery batch bounded without serializing a whole screen of source checks.
const CONCURRENT_READY_CHECKS: usize = 4;
/// Caps one result's parallel contributor checks.
const CONCURRENT_CONTRIBUTOR_CHECKS: usize = 8;
/// Caps actual authorization probes across batches, single previews and callers.
const CONCURRENT_SOURCE_PROBES: usize = 16;
/// The quality of the pictures.
const JPEG_QUALITY: u8 = 82;
/// The media type of the pictures.
const MEDIA_TYPE: &str = "image/jpeg";

/// The kept pictures and the draws in progress.
#[derive(Clone)]
pub struct Thumbnails {
    directory: PathBuf,
    permits: Arc<Semaphore>,
    source_probes: Arc<Semaphore>,
    drawing: Arc<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>>,
}

impl Thumbnails {
    /// Pictures are kept under `directory`, which this makes.
    pub fn new(directory: PathBuf) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&directory)
            .with_context(|| format!("making {}", directory.display()))?;
        Ok(Self {
            directory,
            permits: Arc::new(Semaphore::new(CONCURRENT_DRAWS)),
            source_probes: Arc::new(Semaphore::new(CONCURRENT_SOURCE_PROBES)),
            drawing: Arc::default(),
        })
    }

    /// The picture of `request`'s stage for its caller. A refusal of the read is an error; a
    /// stage that cannot be drawn answers no picture.
    pub async fn thumbnail(
        &self,
        reader: &Reader,
        request: &ThumbnailRequest,
    ) -> Result<StageThumbnail, HubError> {
        let ReadyThumbnail {
            media_type, data, ..
        } = self.preview(reader, request, false).await?;
        Ok(StageThumbnail { media_type, data })
    }

    pub async fn preview(
        &self,
        reader: &Reader,
        request: &ThumbnailRequest,
        authored_cover: bool,
    ) -> Result<ReadyThumbnail, HubError> {
        let started = Instant::now();
        let probe = self
            .probe(
                reader,
                &request.repository,
                &request.branch,
                request.path.as_str(),
            )
            .await?;
        let Ok(branch) = frozen_source(&probe) else {
            return Ok(empty(ThumbnailStatus::Error));
        };
        if authored_cover && let Ok(picture) = self.authored_cover(reader, request, &branch).await {
            tracing::info!(
                outcome = "authored_cover",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "usd thumbnail"
            );
            return Ok(ready_picture(picture));
        }
        let key = key(&request.repository, &probe, request.path.as_str());
        if let Some(found) = self.picture(reader, request, &probe, &branch).await {
            tracing::info!(
                outcome = "cache_hit",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "usd thumbnail"
            );
            return Ok(ready_picture(found));
        }
        let queued = Instant::now();
        let turn = self.turn(&key);
        let _turn = turn.lock().await;
        if let Some(found) = self.picture(reader, request, &probe, &branch).await {
            tracing::info!(
                outcome = "cache_hit_after_wait",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "usd thumbnail"
            );
            return Ok(ready_picture(found));
        }
        if let Some(reason) = self.failed_lately(&key).await {
            tracing::info!(
                outcome = "known_failure",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "usd thumbnail"
            );
            return Ok(unavailable_picture(reason));
        }
        let Ok(_permit) = self.permits.acquire().await else {
            return Ok(empty(ThumbnailStatus::Error));
        };
        let reading = Instant::now();
        tracing::info!(
            queue_ms = queued.elapsed().as_millis() as u64,
            "usd thumbnail draw started"
        );
        let gathered = match stage::gather(
            reader,
            &request.repository,
            &branch,
            &request.path,
            Scope::Everything,
            &UsdInstanceOverrides::default(),
        )
        .await
        {
            Ok(gathered) => gathered,
            // That the files could not be read now says nothing of the stage.
            Err(StageError::Hub(error)) => {
                tracing::warn!(%error, outcome = "read_error", elapsed_ms = started.elapsed().as_millis() as u64, "usd thumbnail");
                return Ok(empty(ThumbnailStatus::Error));
            }
            Err(error) => {
                tracing::warn!(%error, outcome = "compose_error", elapsed_ms = started.elapsed().as_millis() as u64, "usd thumbnail");
                return Ok(empty(ThumbnailStatus::Error));
            }
        };
        let gather_ms = reading.elapsed().as_millis() as u64;
        if !gathered.missing.is_empty() {
            tracing::info!(
                outcome = "missing_dependencies",
                gather_ms,
                missing = gathered.missing.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "usd thumbnail"
            );
            return Ok(unavailable_picture(
                ThumbnailUnavailable::MissingDependencies,
            ));
        }
        if package(request.path.as_str()) && gathered.files.len() != 1 {
            tracing::info!(
                outcome = "package_needs_external_files",
                gather_ms,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "usd thumbnail"
            );
            return Ok(unavailable_picture(
                ThumbnailUnavailable::PackageNeedsExternalFiles,
            ));
        }
        match self.draw(reader, request, gathered, &probe, &key).await {
            Ok(draw_ms) => {
                tracing::info!(
                    outcome = "drawn",
                    gather_ms,
                    draw_ms,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "usd thumbnail"
                );
                Ok(self
                    .kept(&key, request.size)
                    .await
                    .map_or_else(|| empty(ThumbnailStatus::Error), ready_picture))
            }
            Err(error) if error.is::<NoVisibleGeometry>() => {
                let _ = tokio::fs::write(self.failed_path(&key), b"no_visible_geometry").await;
                tracing::info!(
                    outcome = "no_visible_geometry",
                    gather_ms,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "usd thumbnail"
                );
                Ok(unavailable_picture(ThumbnailUnavailable::NoVisibleGeometry))
            }
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), outcome = "draw_error", gather_ms, elapsed_ms = started.elapsed().as_millis() as u64, "usd thumbnail");
                Ok(empty(ThumbnailStatus::Error))
            }
        }
    }

    /// One draw of a key at a time, so that a gallery's many asks for one stage draw it once.
    fn turn(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut drawing = self.drawing.lock().unwrap_or_else(|held| held.into_inner());
        drawing.retain(|_, turn| turn.strong_count() > 0);
        if let Some(turn) = drawing.get(key).and_then(Weak::upgrade) {
            return turn;
        }
        let turn = Arc::new(tokio::sync::Mutex::new(()));
        drawing.insert(key.to_owned(), Arc::downgrade(&turn));
        turn
    }

    fn path(&self, key: &str, size: ThumbnailSize) -> PathBuf {
        let name = match size {
            ThumbnailSize::Small => "small",
            ThumbnailSize::Large => "large",
        };
        self.directory.join(format!("{key}.{name}.jpg"))
    }

    fn failed_path(&self, key: &str) -> PathBuf {
        self.directory.join(format!("{key}.draw-failed"))
    }

    /// The small kept picture after fresh caller authorization of its contributing files, drawing nothing.
    pub async fn ready(
        &self,
        reader: &Reader,
        request: &ThumbnailRequest,
    ) -> Option<StageThumbnail> {
        let probe = self
            .probe(
                reader,
                &request.repository,
                &request.branch,
                request.path.as_str(),
            )
            .await
            .ok()?;
        let branch = frozen_source(&probe).ok()?;
        self.picture(reader, request, &probe, &branch).await
    }

    pub async fn ready_batch(
        &self,
        reader: &Reader,
        scenes: &Scenes,
        stages: Vec<ThumbnailStage>,
        size: ThumbnailSize,
        mut budget: usize,
    ) -> Vec<ReadyThumbnail> {
        let started = Instant::now();
        let cache = ProbeCache::default();
        let grants = local::Grants::default();
        let mut answers: Vec<_> = stream::iter(stages.into_iter().enumerate())
            .map(|(index, stage)| {
                let cache = &cache;
                let grants = &grants;
                async move {
                    let authored_cover = stage.authored_cover;
                    let request = stage.thumbnail(size);
                    let local = self
                        .local_ready(reader, scenes, grants, &request, authored_cover, false)
                        .await;
                    (
                        index,
                        match local {
                            Some(answer) => answer,
                            None => {
                                self.ready_item(reader, cache, &request, authored_cover)
                                    .await
                            }
                        },
                    )
                }
            })
            .buffer_unordered(CONCURRENT_READY_CHECKS)
            .collect()
            .await;
        answers.sort_by_key(|(index, _)| *index);
        let mut ready = 0;
        let mut misses = 0;
        let mut unavailable = 0;
        let mut errors = 0;
        let mut deferred = 0;
        let mut base64_bytes = 0;
        let answers: Vec<_> = answers
            .into_iter()
            .map(|(_, mut answer)| {
                match answer.status {
                    ThumbnailStatus::Ready => {
                        ready += 1;
                        let bytes = answer.data.as_ref().map_or(0, String::len);
                        if bytes > budget {
                            deferred += 1;
                            answer = empty(ThumbnailStatus::Pending);
                        } else {
                            budget -= bytes;
                            base64_bytes += bytes;
                        }
                    }
                    ThumbnailStatus::Pending => misses += 1,
                    ThumbnailStatus::Unavailable => unavailable += 1,
                    ThumbnailStatus::Error => errors += 1,
                }
                answer
            })
            .collect();
        tracing::info!(
            items = answers.len(),
            lore_probes = cache.probes.load(Ordering::Relaxed),
            coalesced =
                cache.requested.load(Ordering::Relaxed) - cache.probes.load(Ordering::Relaxed),
            local_ready = grants.hits(),
            grant_lookups = usize::from(grants.elapsed_ms().is_some()),
            grant_ms = grants.elapsed_ms().unwrap_or(0),
            ready,
            misses,
            unavailable,
            errors,
            deferred,
            base64_bytes,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "usd thumbnail readiness"
        );
        answers
    }

    async fn ready_item(
        &self,
        reader: &Reader,
        cache: &ProbeCache,
        request: &ThumbnailRequest,
        authored_cover: bool,
    ) -> ReadyThumbnail {
        let root = request.path.as_str();
        let Ok(probe) = self
            .cached_probe(reader, cache, &request.repository, &request.branch, root)
            .await
        else {
            return empty(ThumbnailStatus::Error);
        };
        let Ok(branch) = frozen_source(&probe) else {
            return empty(ThumbnailStatus::Error);
        };
        let branch = &branch;
        if authored_cover
            && let Ok(probe) = self
                .cached_probe(
                    reader,
                    cache,
                    &request.repository,
                    branch,
                    &cover_path(&request.path),
                )
                .await
            && let Some(picture) = self.ready_cover(&probe.address, request.size).await
        {
            return ready_picture(picture);
        }
        let picture = self
            .reuse(request, &probe, |path| async move {
                probe_address(
                    self.cached_probe(reader, cache, &request.repository, branch, &path)
                        .await,
                )
            })
            .await;
        match picture {
            Ok(Some(picture)) => ready_picture(picture),
            Err(_) => empty(ThumbnailStatus::Error),
            Ok(None) => {
                let key = key(&request.repository, &probe, root);
                if let Some(reason) = self.failed_lately(&key).await {
                    unavailable_picture(reason)
                } else {
                    empty(ThumbnailStatus::Pending)
                }
            }
        }
    }

    async fn cached_probe(
        &self,
        reader: &Reader,
        cache: &ProbeCache,
        repository: &RepositoryId,
        branch: &BranchName,
        path: &str,
    ) -> Result<Probe, Arc<HubError>> {
        cache
            .read(
                (repository.clone(), branch.clone(), path.to_owned()),
                self.probe(reader, repository, branch, path),
            )
            .await
    }

    async fn probe(
        &self,
        reader: &Reader,
        repository: &RepositoryId,
        branch: &BranchName,
        path: &str,
    ) -> Result<Probe, HubError> {
        let _permit = self
            .source_probes
            .acquire()
            .await
            .expect("the probe limiter stays open");
        reader.probe(repository, branch, path).await
    }

    async fn address_now(
        &self,
        reader: &Reader,
        repository: &RepositoryId,
        branch: &BranchName,
        path: &str,
    ) -> Result<Option<String>, HubError> {
        probe_address(self.probe(reader, repository, branch, path).await)
    }

    async fn picture(
        &self,
        reader: &Reader,
        request: &ThumbnailRequest,
        probe: &Probe,
        branch: &BranchName,
    ) -> Option<StageThumbnail> {
        self.reuse(request, probe, |path| async move {
            self.address_now(reader, &request.repository, branch, &path)
                .await
        })
        .await
        .ok()
        .flatten()
    }

    async fn kept(&self, key: &str, size: ThumbnailSize) -> Option<StageThumbnail> {
        let bytes = tokio::fs::read(self.path(key, size)).await.ok()?;
        Some(cached_jpeg(bytes))
    }

    /// A new tip can use the same complete picture when every contributor is readable and unchanged.
    async fn reuse<F, Fut, E>(
        &self,
        request: &ThumbnailRequest,
        probe: &Probe,
        read: F,
    ) -> Result<Option<StageThumbnail>, E>
    where
        F: FnMut(String) -> Fut,
        Fut: Future<Output = Result<Option<String>, E>>,
    {
        let root = request.path.as_str();
        let Ok(noted) = tokio::fs::read(self.uses_path(&request.repository, probe, root)).await
        else {
            return Ok(None);
        };
        let Ok(uses) = serde_json::from_slice::<Uses>(&noted) else {
            return Ok(None);
        };
        if package(root) {
            return if uses.key == key(&request.repository, probe, root)
                && uses.self_contained(&probe.address)
            {
                Ok(self.kept(&uses.key, request.size).await)
            } else {
                Ok(None)
            };
        }
        if uses.readable_unchanged(root, &probe.address, read).await? {
            return Ok(self.kept(&uses.key, request.size).await);
        }
        Ok(None)
    }

    /// What a stage's picture depends on, by the stage's content.
    fn uses_path(&self, repository: &RepositoryId, probe: &Probe, path: &str) -> PathBuf {
        let name = if package(path) {
            key(repository, probe, path)
        } else {
            checksum([RECIPE, "layered", repository.as_str(), path, &probe.address])
        };
        self.directory.join(format!("{name}.uses"))
    }

    async fn failed_lately(&self, key: &str) -> Option<ThumbnailUnavailable> {
        let path = self.failed_path(key);
        let metadata = tokio::fs::metadata(&path).await.ok()?;
        let age = metadata
            .modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())?;
        if age >= RETRY_AFTER {
            return None;
        }
        let reason = tokio::fs::read(path).await.ok()?;
        match reason.as_slice() {
            b"no_visible_geometry" => Some(ThumbnailUnavailable::NoVisibleGeometry),
            b"" => Some(ThumbnailUnavailable::RenderFailed),
            _ => None,
        }
    }

    async fn draw(
        &self,
        reader: &Reader,
        request: &ThumbnailRequest,
        gathered: stage::Gathered,
        probe: &Probe,
        key: &str,
    ) -> anyhow::Result<u64> {
        let read: Vec<String> = gathered.files.keys().cloned().collect();
        let folder = tempfile::tempdir().context("making the picture's temporary folder")?;
        let drawn = draw_frame(folder.path(), gathered).await?;
        let small = self.path(key, ThumbnailSize::Small);
        let large = self.path(key, ThumbnailSize::Large);
        let output = drawn.output;
        let milliseconds = drawn.milliseconds;
        // Failure to authorize/note any contributor prevents future cache hits.
        let branch = stage::frozen_branch(probe.revision.as_deref())?;
        let branch = &branch;
        let addresses: HashMap<_, _> = stream::iter(read.clone())
            .map(|path| async move {
                let address = self
                    .address_now(reader, &request.repository, branch, &path)
                    .await?
                    .context("a contributing file disappeared after drawing")?;
                Ok::<_, anyhow::Error>((path, address))
            })
            .buffer_unordered(CONCURRENT_CONTRIBUTOR_CHECKS)
            .try_collect()
            .await?;
        anyhow::ensure!(
            addresses.get(request.path.as_str()) == Some(&probe.address),
            "the root address changed after drawing"
        );
        let uses = Uses::of(key, read, Vec::new(), &addresses);
        let noted = serde_json::to_vec(&uses)?;
        let manifest = self.uses_path(&request.repository, probe, request.path.as_str());
        tokio::task::spawn_blocking(move || {
            keep(&output, &small, &large)?;
            publish(&manifest, |file| {
                file.write_all(&noted).context("writing picture source")
            })
        })
        .await
        .map_err(|error| anyhow!("{error}"))??;
        Ok(milliseconds)
    }
}

async fn draw_frame(folder: &Path, gathered: stage::Gathered) -> anyhow::Result<work::Drawn> {
    let line = format!("start {}\n", folder.join(FRAME).display());
    anyhow::ensure!(
        line.split_whitespace().count() == 2,
        "the temporary folder's path holds a space"
    );
    work::draw_frame(
        work::FrameUse::Thumbnail,
        folder,
        gathered,
        &line,
        &[],
        DRAW_TIMEOUT,
        std::future::pending(),
    )
    .await
}

type ProbeKey = (RepositoryId, BranchName, String);
type ProbeEntry = Arc<OnceCell<Result<Probe, Arc<HubError>>>>;

/// Memoizes authorized answers only among stages of one caller's readiness request.
#[derive(Default)]
struct ProbeCache {
    answers: Mutex<HashMap<ProbeKey, ProbeEntry>>,
    requested: AtomicUsize,
    probes: AtomicUsize,
}

impl ProbeCache {
    async fn read(
        &self,
        key: ProbeKey,
        read: impl Future<Output = Result<Probe, HubError>>,
    ) -> Result<Probe, Arc<HubError>> {
        self.requested.fetch_add(1, Ordering::Relaxed);
        let answer = {
            let mut answers = self.answers.lock().unwrap_or_else(|held| held.into_inner());
            answers.entry(key).or_default().clone()
        };
        answer
            .get_or_init(|| async {
                self.probes.fetch_add(1, Ordering::Relaxed);
                read.await.map_err(Arc::new)
            })
            .await
            .clone()
    }
}

fn empty(status: ThumbnailStatus) -> ReadyThumbnail {
    ReadyThumbnail {
        status,
        reason: None,
        media_type: None,
        data: None,
    }
}

fn cached_jpeg(bytes: Vec<u8>) -> StageThumbnail {
    StageThumbnail {
        media_type: Some(MEDIA_TYPE.to_owned()),
        data: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
    }
}

fn ready_picture(picture: StageThumbnail) -> ReadyThumbnail {
    ReadyThumbnail {
        media_type: picture.media_type,
        data: picture.data,
        ..empty(ThumbnailStatus::Ready)
    }
}

fn unavailable_picture(reason: ThumbnailUnavailable) -> ReadyThumbnail {
    ReadyThumbnail {
        reason: Some(reason),
        ..empty(ThumbnailStatus::Unavailable)
    }
}

fn frozen_source(probe: &Probe) -> anyhow::Result<BranchName> {
    anyhow::ensure!(
        !probe.address.is_empty(),
        "the root omitted its content address"
    );
    Ok(stage::frozen_branch(probe.revision.as_deref())?)
}

fn probe_address<E: Borrow<HubError>>(answer: Result<Probe, E>) -> Result<Option<String>, E> {
    match answer {
        Ok(probe) => Ok(Some(probe.address).filter(|address| !address.is_empty())),
        Err(error) if error.borrow().is_not_found() => Ok(None),
        Err(error) => Err(error),
    }
}

/// What a drawn picture depends on: every file its stage read, with the content it had, and every
/// file its stage looked for that was not there, as none.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Uses {
    key: String,
    files: BTreeMap<String, Option<String>>,
}

impl Uses {
    /// The whole tree proves only files it names directly, and never returns paths below a mount.
    fn matches_local<'a>(
        &self,
        root: &str,
        root_address: &str,
        address_of: impl Fn(&str) -> Option<&'a str>,
    ) -> bool {
        !root_address.is_empty()
            && self.files.get(root).and_then(Option::as_deref) == Some(root_address)
            && self.files.iter().all(|(path, expected)| {
                expected.as_deref().is_some_and(|expected| {
                    !expected.is_empty() && address_of(path) == Some(expected)
                })
            })
    }

    fn of(
        key: &str,
        read: Vec<String>,
        absent: Vec<String>,
        addresses: &HashMap<String, String>,
    ) -> Self {
        let files = read
            .into_iter()
            .chain(absent)
            .map(|path| {
                let address = addresses.get(&path).cloned();
                (path, address)
            })
            .collect();
        Self {
            key: key.to_owned(),
            files,
        }
    }

    fn self_contained(&self, address: &str) -> bool {
        self.files.len() == 1
            && self.files.values().next().and_then(Option::as_deref) == Some(address)
    }

    async fn readable_unchanged<F, Fut, E>(
        &self,
        root: &str,
        root_address: &str,
        mut probe: F,
    ) -> Result<bool, E>
    where
        F: FnMut(String) -> Fut,
        Fut: Future<Output = Result<Option<String>, E>>,
    {
        if self.files.get(root).and_then(Option::as_deref) != Some(root_address) {
            return Ok(false);
        }
        // Old partial-stage pictures are not complete environment previews.
        if self.files.values().any(Option::is_none) {
            return Ok(false);
        }
        let read: Vec<_> = self
            .files
            .iter()
            .filter(|(path, _)| path.as_str() != root)
            .map(|(path, expected)| (path.clone(), expected.clone()))
            .collect();
        let mut checked = stream::iter(read)
            .map(|(path, expected)| {
                let actual = probe(path);
                async move { actual.await.map(|address| address == expected) }
            })
            .buffer_unordered(CONCURRENT_CONTRIBUTOR_CHECKS);
        let mut unchanged = true;
        while let Some(result) = checked.next().await {
            unchanged &= result?;
        }
        Ok(unchanged)
    }
}

/// The name a picture is kept under: from the file's content, and for a stage that is not one
/// self-contained package, from the branch's tip too, since a layer it names may have changed.
fn key(repository: &RepositoryId, probe: &Probe, path: &str) -> String {
    if package(path) {
        return checksum([RECIPE, "self-contained-package", &probe.address]);
    }
    checksum([
        RECIPE,
        "layered",
        repository.as_str(),
        path,
        &probe.address,
        probe.revision.as_deref().unwrap_or_default(),
    ])
}

fn package(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("usdz"))
}

fn checksum<const N: usize>(parts: [&str; N]) -> String {
    let mut hash = Sha256::new();
    for (index, part) in parts.into_iter().enumerate() {
        if index > 0 {
            hash.update([0]);
        }
        hash.update(part);
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Encodes the frame at `frame` into both pictures. Each appears whole, by a rename.
fn keep(frame: &Path, small: &Path, large: &Path) -> anyhow::Result<()> {
    let image = image::open(frame).context("reading the rendered frame")?;
    keep_image(&image, small, large)
}

fn keep_image(image: &image::DynamicImage, small: &Path, large: &Path) -> anyhow::Result<()> {
    if image.width() > SMALL_WIDTH || image.height() > SMALL_WIDTH {
        write_jpeg(&image.thumbnail(SMALL_WIDTH, SMALL_WIDTH), small)?;
    } else {
        write_jpeg(image, small)?;
    }
    if image.width() > 1280 || image.height() > 1280 {
        write_jpeg(&image.thumbnail(1280, 1280), large)
    } else {
        write_jpeg(image, large)
    }
}

fn write_jpeg(image: &image::DynamicImage, path: &Path) -> anyhow::Result<()> {
    publish(path, |file| {
        image
            .to_rgb8()
            .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
                file,
                JPEG_QUALITY,
            ))
            .context("encoding a picture")
    })
}

fn publish(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let parent = path.parent().context("the cache file's directory")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    write(file.as_file_mut())?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::StagePath;

    #[test]
    fn a_repush_can_reuse_a_complete_local_manifest_only_while_every_address_matches() {
        let mut source = HashMap::from([
            ("root.usda", "unchanged-root"),
            ("parts/geometry.usdc", "unchanged-layer"),
            ("parts/texture.png", "unchanged-texture"),
        ]);
        let mut uses = Uses {
            key: "cache".to_owned(),
            files: source
                .iter()
                .map(|(&path, &address)| (path.to_owned(), Some(address.to_owned())))
                .collect(),
        };
        // An unrelated commit can change the pin without changing any included content.
        source.insert("README.md", "changed");
        assert!(uses.matches_local("root.usda", "unchanged-root", |path| {
            source.get(path).copied()
        }));

        source.insert("parts/texture.png", "replacement");
        assert!(!uses.matches_local("root.usda", "unchanged-root", |path| {
            source.get(path).copied()
        }));
        source.remove("parts/texture.png");
        assert!(!uses.matches_local("root.usda", "unchanged-root", |path| {
            source.get(path).copied()
        }));

        // Even a matching address elsewhere cannot prove a mounted or unstated path.
        source.insert("other/texture.png", "unchanged-texture");
        assert!(!uses.matches_local("root.usda", "unchanged-root", |path| {
            source.get(path).copied()
        }));
        source.insert("parts/texture.png", "unchanged-texture");
        uses.files.insert("parts/texture.png".to_owned(), None);
        assert!(!uses.matches_local("root.usda", "unchanged-root", |path| {
            source.get(path).copied()
        }));
        uses.files
            .insert("parts/texture.png".to_owned(), Some(String::new()));
        assert!(!uses.matches_local("root.usda", "unchanged-root", |path| {
            source.get(path).copied()
        }));
        uses.files.clear();
        assert!(!uses.matches_local("root.usda", "unchanged-root", |path| {
            source.get(path).copied()
        }));
    }

    #[tokio::test]
    async fn kept_picture_requires_every_current_contributing_read() {
        // Synthetic content-address fixtures. No renderer or image validity claim.
        let addresses = HashMap::from([
            ("root.usda".to_owned(), "root-content".to_owned()),
            ("library/site.usda".to_owned(), "private-layer".to_owned()),
        ]);
        let uses = Uses::of(
            "cached-picture",
            addresses.keys().cloned().collect(),
            Vec::new(),
            &addresses,
        );
        assert_eq!(
            uses.readable_unchanged("root.usda", "root-content", |path| std::future::ready(
                Ok::<_, ()>(addresses.get(&path).cloned())
            ))
            .await,
            Ok(true)
        );
        // The root remains readable and the cached image remains present. Revoked
        // child authority still invalidates the cache hit, including a warm gallery.
        assert_eq!(
            uses.readable_unchanged("root.usda", "root-content", |_| std::future::ready(Err(())))
                .await,
            Err(())
        );
        assert_eq!(
            uses.readable_unchanged("root.usda", "root-content", |_| std::future::ready(Ok::<
                _,
                (),
            >(
                None
            )))
            .await,
            Ok(false)
        );
        assert_eq!(
            uses.readable_unchanged("root.usda", "root-content", |_| std::future::ready(Ok::<
                _,
                (),
            >(
                Some("changed".into())
            )))
            .await,
            Ok(false)
        );
        // A cache entry from an older partial composition cannot become a complete preview.
        let partial = Uses::of(
            "partial",
            vec!["root.usda".into()],
            vec!["library/missing.usda".into()],
            &addresses,
        );
        assert_eq!(
            partial
                .readable_unchanged("root.usda", "root-content", |path| std::future::ready(
                    Ok::<_, ()>(addresses.get(&path).cloned())
                ))
                .await,
            Ok(false)
        );
    }

    #[tokio::test]
    async fn contributor_verification_overlaps_eight_reads_without_leaking_a_refusal() {
        let total = CONCURRENT_CONTRIBUTOR_CHECKS + 3;
        let mut files = BTreeMap::from([("root.usda".to_owned(), Some("root".to_owned()))]);
        for index in 0..total {
            files.insert(format!("layer-{index:02}.usda"), Some("part".to_owned()));
        }
        let uses = Uses {
            key: "cached".to_owned(),
            files,
        };
        let started = AtomicUsize::new(0);
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let first_wave = tokio::sync::Barrier::new(CONCURRENT_CONTRIBUTOR_CHECKS);
        let check = uses.readable_unchanged("root.usda", "root", |_| async {
            let probe = started.fetch_add(1, Ordering::Relaxed);
            let inflight = active.fetch_add(1, Ordering::Relaxed) + 1;
            peak.fetch_max(inflight, Ordering::Relaxed);
            if probe < CONCURRENT_CONTRIBUTOR_CHECKS {
                first_wave.wait().await;
            }
            active.fetch_sub(1, Ordering::Relaxed);
            Ok::<_, ()>(Some("part".to_owned()))
        });
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), check)
                .await
                .expect("the first eight authorized reads overlap"),
            Ok(true)
        );
        assert_eq!(started.load(Ordering::Relaxed), total);
        assert_eq!(peak.load(Ordering::Relaxed), CONCURRENT_CONTRIBUTOR_CHECKS);

        let check = uses
            .readable_unchanged("root.usda", "root", |path| async move {
                if path == "layer-00.usda" {
                    return Ok(Some("changed".to_owned()));
                }
                if path == "layer-01.usda" {
                    tokio::task::yield_now().await;
                    return Err("the contributor was refused");
                }
                Ok(Some("part".to_owned()))
            })
            .await;
        assert_eq!(check, Err("the contributor was refused"));
    }

    fn probe(revision: &str) -> Probe {
        Probe {
            address: "abc".to_owned(),
            revision: Some(revision.to_owned()),
        }
    }

    #[test]
    fn equal_root_bytes_at_different_origins_share_only_package_pictures() {
        let repo = RepositoryId::parse("repo").unwrap();
        let other = RepositoryId::parse("other").unwrap();
        let first = probe("r1");
        let second = probe("r2");
        assert_eq!(
            key(&repo, &first, "a/root.usdz"),
            key(&other, &second, "b/root.USDZ")
        );
        let layer = key(&repo, &first, "a/root.usda");
        // Both roots can hold the very same relative reference, e.g. @./geometry.usda@.
        assert_ne!(layer, key(&repo, &first, "b/root.usda"));
        assert_ne!(layer, key(&other, &first, "a/root.usda"));
        assert_ne!(layer, key(&repo, &second, "a/root.usda"));
    }

    #[tokio::test]
    async fn aliases_reuse_a_package_only_after_a_self_contained_draw() {
        let folder = tempfile::tempdir().unwrap();
        let thumbnails = Thumbnails::new(folder.path().to_owned()).unwrap();
        let first = RepositoryId::parse("first").unwrap();
        let other = RepositoryId::parse("other").unwrap();
        let original = probe("r1");
        let alias = probe("r2");
        let original_path = "a/scene.usdz";
        let alias_path = "b/copy.USDZ";
        let picture = key(&first, &original, original_path);
        let manifest = thumbnails.uses_path(&first, &original, original_path);
        assert_eq!(manifest, thumbnails.uses_path(&other, &alias, alias_path));
        let mut uses = Uses {
            key: picture.clone(),
            files: BTreeMap::from([(original_path.to_owned(), Some(original.address.clone()))]),
        };
        let request = ThumbnailRequest {
            repository: other,
            branch: BranchName::parse("@alias").unwrap(),
            path: StagePath::parse(alias_path).unwrap(),
            size: ThumbnailSize::Small,
        };
        std::fs::write(thumbnails.path(&picture, request.size), b"fixture picture").unwrap();
        std::fs::write(&manifest, serde_json::to_vec(&uses).unwrap()).unwrap();
        let no_external_reads =
            |_| async { panic!("a self-contained package needs no additional content reads") };
        let ready: Result<Option<StageThumbnail>, HubError> =
            thumbnails.reuse(&request, &alias, no_external_reads).await;
        assert!(ready.unwrap().is_some());

        uses.files
            .insert("a/shared.usda".to_owned(), Some("external".to_owned()));
        std::fs::write(&manifest, serde_json::to_vec(&uses).unwrap()).unwrap();
        let ready: Result<Option<StageThumbnail>, HubError> =
            thumbnails.reuse(&request, &alias, no_external_reads).await;
        assert!(ready.unwrap().is_none());
    }

    #[tokio::test]
    async fn only_identical_probe_sources_coalesce_within_one_request() {
        let cache = ProbeCache::default();
        let repo = RepositoryId::parse("repo").unwrap();
        let first = BranchName::parse("@first").unwrap();
        let second = BranchName::parse("@second").unwrap();
        let source = (repo.clone(), first, "relative/layer.usda".to_owned());
        let denied = async {
            tokio::task::yield_now().await;
            Err(HubError::Answered {
                status: reqwest::StatusCode::FORBIDDEN,
                problem: Default::default(),
            })
        };
        let (a, b) = tokio::join!(
            cache.read(source.clone(), denied),
            cache.read(source.clone(), async {
                panic!("a duplicate probe must wait for the first")
            }),
        );
        assert!(Arc::ptr_eq(&a.unwrap_err(), &b.unwrap_err()));
        let next = (repo, second, "relative/layer.usda".to_owned());
        assert_eq!(
            cache.read(next, async { Ok(probe("r2")) }).await.unwrap(),
            probe("r2")
        );
        assert_eq!(cache.requested.load(Ordering::Relaxed), 3);
        assert_eq!(cache.probes.load(Ordering::Relaxed), 2);
        assert_eq!(
            ProbeCache::default()
                .read(source, async { Ok(probe("r1")) })
                .await
                .unwrap(),
            probe("r1")
        );
    }

    #[test]
    fn a_frame_becomes_two_pictures() {
        let folder = tempfile::tempdir().unwrap();
        let frame = folder.path().join("frame.png");
        image::RgbaImage::from_pixel(1280, 720, image::Rgba([10, 20, 30, 255]))
            .save(&frame)
            .unwrap();
        let small = folder.path().join("s.jpg");
        let large = folder.path().join("l.jpg");
        keep(&frame, &small, &large).unwrap();
        assert_eq!(image::open(&small).unwrap().width(), SMALL_WIDTH);
        assert_eq!(image::open(&large).unwrap().width(), 1280);
    }

    #[test]
    fn an_authored_cover_smaller_than_both_limits_uses_its_native_dimensions() {
        let folder = tempfile::tempdir().unwrap();
        let small = folder.path().join("small.jpg");
        let large = folder.path().join("large.jpg");
        let authored = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            384,
            256,
            image::Rgb([248, 131, 53]),
        ));
        keep_image(&authored, &small, &large).unwrap();
        let decoded = image::open(&small).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (384, 256));
        assert_eq!(
            std::fs::read(&small).unwrap(),
            std::fs::read(&large).unwrap()
        );
    }

    #[tokio::test]
    async fn a_failure_is_left_for_a_while() {
        let folder = tempfile::tempdir().unwrap();
        let thumbnails = Thumbnails::new(folder.path().to_owned()).unwrap();
        assert_eq!(thumbnails.failed_lately("k").await, None);
        std::fs::write(thumbnails.failed_path("k"), b"").unwrap();
        assert_eq!(
            thumbnails.failed_lately("k").await,
            Some(ThumbnailUnavailable::RenderFailed)
        );
        std::fs::write(thumbnails.failed_path("k"), b"no_visible_geometry").unwrap();
        assert_eq!(
            thumbnails.failed_lately("k").await,
            Some(ThumbnailUnavailable::NoVisibleGeometry)
        );
    }

    #[tokio::test]
    async fn one_key_takes_one_turn_at_a_time() {
        let folder = tempfile::tempdir().unwrap();
        let thumbnails = Thumbnails::new(folder.path().to_owned()).unwrap();
        let first = thumbnails.turn("k");
        let second = thumbnails.turn("k");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &thumbnails.turn("other")));
    }
}
