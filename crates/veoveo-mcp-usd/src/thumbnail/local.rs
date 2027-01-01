//! Cache checks against an immutable local tree and the caller's current repository grants.
use std::{
    collections::HashSet,
    fs::File,
    io::Read as _,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use futures::StreamExt as _;
use tokio::sync::{OnceCell, Semaphore};

use super::{
    Thumbnails, Uses, authored, cached_jpeg, cover_path, empty, key, package, ready_picture,
};
use crate::{
    contract::{
        ReadyThumbnail, RepositoryId, Scene, StageThumbnail, ThumbnailRequest, ThumbnailSize,
        ThumbnailStatus,
    },
    hub::{HubError, Probe, Reader},
    scenes::{LocalFiles, Scenes},
    stage,
};

/// The initial listing never queues behind other callers' optional disk work.
const INITIAL_PICTURE_READS: usize = 4;
static INITIAL_READS: Semaphore = Semaphore::const_new(INITIAL_PICTURE_READS);
const INITIAL_MANIFEST_BYTES: usize = 64 * 1024;
const INITIAL_JPEG_BYTES: usize = 96 * 1024;
const INITIAL_PREVIEW_BYTES: usize = 128 * 1024;
const INITIAL_PREVIEW_TIME: Duration = Duration::from_millis(50);

fn read_bounded(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    let size = usize::try_from(metadata.len()).ok()?;
    if !metadata.is_file() || size == 0 || size > limit {
        return None;
    }
    let mut bytes = Vec::with_capacity(size);
    file.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() == size).then_some(bytes)
}

#[derive(Default)]
pub(super) struct Grants {
    read: OnceCell<(Result<HashSet<RepositoryId>, HubError>, u64)>,
    ready: AtomicUsize,
}

impl Grants {
    async fn read(&self, reader: &Reader) -> &Result<HashSet<RepositoryId>, HubError> {
        &self
            .read
            .get_or_init(|| async {
                let started = Instant::now();
                let repositories = reader
                    .repositories()
                    .await
                    .map(|found| found.into_iter().map(|repository| repository.id).collect());
                (repositories, started.elapsed().as_millis() as u64)
            })
            .await
            .0
    }

    pub(super) fn elapsed_ms(&self) -> Option<u64> {
        self.read.get().map(|(_, elapsed)| *elapsed)
    }

    pub(super) fn hits(&self) -> usize {
        self.ready.load(Ordering::Relaxed)
    }
}

fn permits(grants: &Result<HashSet<RepositoryId>, HubError>, repository: &RepositoryId) -> bool {
    grants
        .as_ref()
        .is_ok_and(|allowed| allowed.contains(repository))
}

impl Thumbnails {
    pub(crate) async fn initial_pictures(
        &self,
        sources: &Scenes,
        scenes: &mut [Scene],
        count: usize,
    ) -> (usize, usize, u64) {
        if count == 0 {
            return (0, 0, 0);
        }
        let started = Instant::now();
        let mut found = Vec::new();
        {
            let candidates: Vec<_> = scenes
                .iter()
                .take(count)
                .enumerate()
                .filter_map(|(index, scene)| {
                    let repository = scene.repository.as_ref()?.id.clone();
                    let branch = stage::frozen_branch(scene.revision.as_deref()).ok()?;
                    let request = ThumbnailRequest {
                        repository,
                        branch,
                        path: scene.path.clone(),
                        size: ThumbnailSize::Small,
                    };
                    Some((index, request, scene.authored_cover))
                })
                .collect();
            let mut checks = futures::stream::iter(candidates)
                .map(|(index, request, cover)| {
                    let checked = self.initial_local_picture(sources, request, cover);
                    async move { (index, checked.await) }
                })
                .buffer_unordered(INITIAL_PICTURE_READS);
            let _ = tokio::time::timeout(INITIAL_PREVIEW_TIME, async {
                while let Some((index, answer)) = checks.next().await {
                    if let Some(picture) = answer {
                        found.push((index, picture));
                    }
                }
            })
            .await;
        }
        found.sort_unstable_by_key(|(index, _)| *index);
        let mut left = INITIAL_PREVIEW_BYTES;
        let mut ready = 0;
        for (index, picture) in found {
            let bytes = picture.data.as_ref().map_or(0, String::len);
            if let Some(remaining) = left.checked_sub(bytes) {
                left = remaining;
                scenes[index].picture = Some(picture);
                ready += 1;
            }
        }
        (
            ready,
            INITIAL_PREVIEW_BYTES - left,
            started.elapsed().as_millis() as u64,
        )
    }

    /// The listing has just received this repository in the current caller's grants.
    /// This path reads only kept files and has no network client or draw capability.
    async fn initial_local_picture(
        &self,
        scenes: &Scenes,
        request: ThumbnailRequest,
        authored_cover: bool,
    ) -> Option<StageThumbnail> {
        let files = scenes.local_files(&request.repository, &request.branch)?;
        let cache = self.clone();
        let permit = INITIAL_READS.try_acquire().ok()?;
        tokio::task::spawn_blocking(move || {
            // Preserve the global bound even when the listing's deadline drops its waiter.
            let _permit = permit;
            cache.read_initial_picture(request, &files, authored_cover)
        })
        .await
        .ok()
        .flatten()
    }

    fn read_initial_picture(
        &self,
        request: ThumbnailRequest,
        files: &LocalFiles,
        authored_cover: bool,
    ) -> Option<StageThumbnail> {
        let root = request.path.as_str();
        let address = files.address(root)?;
        let picture_key = if authored_cover {
            let address = files.address(&cover_path(&request.path))?;
            authored::key(address)?
        } else {
            let probe = local_probe(&request, address)?;
            let manifest = self.uses_path(&request.repository, &probe, root);
            let bytes = read_bounded(&manifest, INITIAL_MANIFEST_BYTES)?;
            let uses = verified_uses(&request, &probe, files, &bytes)?;
            if uses.no_visible_geometry_at.is_some() {
                return None;
            }
            uses.key
        };
        let picture = self.path(&picture_key, request.size);
        let bytes = read_bounded(&picture, INITIAL_JPEG_BYTES)?;
        Some(cached_jpeg(bytes))
    }

    pub(crate) async fn gallery_preview(
        &self,
        reader: &Reader,
        scenes: &Scenes,
        request: &ThumbnailRequest,
        authored_cover: bool,
    ) -> Result<ReadyThumbnail, HubError> {
        let started = Instant::now();
        let grants = Grants::default();
        if let Some(answer) = self
            .local_ready(reader, scenes, &grants, request, authored_cover, true)
            .await
        {
            tracing::info!(
                outcome = if answer.status == ThumbnailStatus::Ready {
                    "cache_hit"
                } else {
                    "local_cache_refused_or_empty"
                },
                local_ready = grants.hits(),
                grant_ms = grants.elapsed_ms().unwrap_or(0),
                lore_probes = 0,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "usd thumbnail"
            );
            return Ok(answer);
        }
        self.preview(reader, request, authored_cover).await
    }

    pub(super) async fn local_ready(
        &self,
        reader: &Reader,
        scenes: &Scenes,
        grants: &Grants,
        request: &ThumbnailRequest,
        authored_cover: bool,
        selected: bool,
    ) -> Option<ReadyThumbnail> {
        let files = scenes.local_files(&request.repository, &request.branch)?;
        let root = request.path.as_str();
        let root_address = files.address(root)?;
        if !permits(grants.read(reader).await, &request.repository) {
            return Some(empty(ThumbnailStatus::Error));
        }
        let cover = authored_cover.then(|| cover_path(&request.path));
        let cover_address = cover.as_deref().and_then(|path| files.address(path));
        // A missing entry could be under a mount. Its caller-bound file read still owns the check.
        if authored_cover && cover_address.is_none() {
            return None;
        }
        let picture = if let Some(address) = cover_address
            && let Some(picture) = self.ready_cover(address, request.size).await
        {
            ready_picture(picture)
        } else if authored_cover && selected {
            // The selected preview prefers an authored PNG, even if it has not been encoded yet.
            return None;
        } else {
            self.local_rendered(request, &files, root_address).await?
        };
        if selected && picture.status == ThumbnailStatus::Pending {
            return None;
        }
        if picture.status == ThumbnailStatus::Ready {
            grants.ready.fetch_add(1, Ordering::Relaxed);
        }
        Some(picture)
    }

    async fn local_rendered(
        &self,
        request: &ThumbnailRequest,
        files: &LocalFiles,
        root_address: &str,
    ) -> Option<ReadyThumbnail> {
        let root = request.path.as_str();
        let probe = local_probe(request, root_address)?;
        let noted = tokio::fs::read(self.uses_path(&request.repository, &probe, root)).await;
        let bytes = match noted {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Some(empty(ThumbnailStatus::Pending));
            }
            Err(_) => return None,
        };
        let uses = verified_uses(request, &probe, files, &bytes)?;
        Some(
            self.verified_preview(&uses, request.size)
                .await
                .unwrap_or_else(|| empty(ThumbnailStatus::Pending)),
        )
    }
}

fn local_probe(request: &ThumbnailRequest, address: &str) -> Option<Probe> {
    Some(Probe {
        address: address.to_owned(),
        revision: Some(request.branch.as_str().strip_prefix('@')?.to_owned()),
    })
}

fn verified_uses(
    request: &ThumbnailRequest,
    probe: &Probe,
    files: &LocalFiles,
    bytes: &[u8],
) -> Option<Uses> {
    let root = request.path.as_str();
    let uses: Uses = serde_json::from_slice(bytes).ok()?;
    let matches = if package(root) {
        uses.key == key(&request.repository, probe, root) && uses.self_contained(&probe.address)
    } else {
        uses.matches_local(root, &probe.address, |path| files.address(path))
    };
    matches.then_some(uses)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contract::{BranchName, RepositorySummary, StagePath, ThumbnailUnavailable},
        hub::{EntryKind, TreeEntry},
        thumbnail::{RETRY_AFTER, keep_image, unavailable_picture},
    };

    fn entry(path: &str, kind: EntryKind, address: Option<&str>) -> TreeEntry {
        TreeEntry {
            path: path.to_owned(),
            kind,
            size: None,
            address: address.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn root_access_alone_cannot_reveal_a_cached_composition_outcome() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Thumbnails::new(directory.path().to_owned()).unwrap();
        let scenes = Scenes::default();
        let revision = "a".repeat(64);
        let request = ThumbnailRequest {
            repository: RepositoryId::parse("fixture").unwrap(),
            branch: BranchName::parse(format!("@{revision}")).unwrap(),
            path: StagePath::parse("root.usda").unwrap(),
            size: ThumbnailSize::Small,
        };
        let repository = &request.repository;
        let root = request.path.as_str();
        let entries = [
            entry(root, EntryKind::File, Some("stage")),
            entry("external", EntryKind::Link, None),
            entry("external/part.usda", EntryKind::File, Some("layer")),
        ];
        scenes.remember_local(repository, Some(&revision), &entries);
        let files = scenes.local_files(repository, &request.branch).unwrap();
        let probe = local_probe(&request, "stage").unwrap();
        let key = key(repository, &probe, root);
        std::fs::write(cache.failed_path(&key), b"no_visible_geometry").unwrap();
        let answer = cache
            .local_rendered(&request, &files, "stage")
            .await
            .unwrap();
        assert_eq!(answer, empty(ThumbnailStatus::Pending));

        let mut uses = Uses {
            key: key.clone(),
            no_visible_geometry_at: Some(std::time::SystemTime::now()),
            files: [
                (root.to_owned(), Some("stage".to_owned())),
                ("external/part.usda".to_owned(), Some("layer".to_owned())),
            ]
            .into(),
        };
        let note = cache.uses_path(repository, &probe, root);
        let record =
            |uses: &Uses| std::fs::write(&note, serde_json::to_vec(uses).unwrap()).unwrap();
        record(&uses);
        // The folder's link and a stale JPEG cannot answer for the layer.
        std::fs::write(cache.path(&key, request.size), b"unrelated old image").unwrap();
        assert!(
            cache
                .local_rendered(&request, &files, "stage")
                .await
                .is_none()
        );
        let allowed = |path: String| {
            assert_eq!(path, "external/part.usda");
            std::future::ready(Ok::<_, ()>(Some("layer".to_owned())))
        };
        let empty_stage = unavailable_picture(ThumbnailUnavailable::NoVisibleGeometry);
        assert_eq!(
            cache.reuse(&request, &probe, allowed).await,
            Ok(Some(empty_stage.clone()))
        );
        assert_eq!(
            cache
                .reuse(&request, &probe, |_| std::future::ready(Err(())))
                .await,
            Err(())
        );
        assert_eq!(
            cache
                .reuse(&request, &probe, |_| std::future::ready(Ok::<_, ()>(Some(
                    "new".to_owned()
                ))))
                .await,
            Ok(None)
        );
        assert_eq!(
            cache.reuse(&request, &probe, allowed).await,
            Ok(Some(empty_stage.clone()))
        );

        // A direct file address can prove the observation without a network probe.
        let entries = [
            entry(root, EntryKind::File, Some("stage")),
            entry("external", EntryKind::Directory, None),
            entry("external/part.usda", EntryKind::File, Some("layer")),
        ];
        let direct = Scenes::default();
        direct.remember_local(repository, Some(&revision), &entries);
        let files = direct.local_files(repository, &request.branch).unwrap();
        assert_eq!(
            cache.local_rendered(&request, &files, "stage").await,
            Some(empty_stage)
        );
        assert!(
            cache
                .read_initial_picture(request.clone(), &files, false)
                .is_none()
        );
        uses.no_visible_geometry_at = Some(std::time::SystemTime::now() - RETRY_AFTER);
        record(&uses);
        assert_eq!(cache.reuse(&request, &probe, allowed).await, Ok(None));
        assert_eq!(
            cache.local_rendered(&request, &files, "stage").await,
            Some(empty(ThumbnailStatus::Pending))
        );
        assert!(
            cache
                .read_initial_picture(request.clone(), &files, false)
                .is_none()
        );
    }

    #[tokio::test]
    async fn initial_pictures_fill_eight_rows_and_skip_unproved_cold_or_busy_reads() {
        let directory = tempfile::tempdir().unwrap();
        let cache = Thumbnails::new(directory.path().to_path_buf()).unwrap();
        let scenes = Scenes::default();
        let repository = RepositoryId::parse("fixture").unwrap();
        let revision = "a".repeat(64);
        let image = image::DynamicImage::new_rgb8(2, 2);
        let mut entries = vec![
            entry("external", EntryKind::Link, None),
            entry(
                "external/part.usda",
                EntryKind::File,
                Some("linked-geometry"),
            ),
            entry(".thumbs", EntryKind::Directory, None),
            entry(
                ".thumbs/stage7_thumbnail.png",
                EntryKind::File,
                Some("cover"),
            ),
        ];
        let mut rows = Vec::new();
        for index in 0..9 {
            let path = StagePath::parse(format!("stage{index}.usda")).unwrap();
            entries.push(entry(path.as_str(), EntryKind::File, Some("root-address")));
            let probe = Probe {
                address: "root-address".to_owned(),
                revision: Some(revision.clone()),
            };
            let key = if index == 7 {
                authored::key("cover").unwrap()
            } else {
                key(&repository, &probe, path.as_str())
            };
            let mut uses = Uses {
                no_visible_geometry_at: None,
                key: key.clone(),
                files: [(path.as_str().to_owned(), Some(probe.address.clone()))].into(),
            };
            if index == 8 {
                uses.files.insert(
                    "external/part.usda".to_owned(),
                    Some("linked-geometry".to_owned()),
                );
            }
            std::fs::write(
                cache.uses_path(&repository, &probe, path.as_str()),
                serde_json::to_vec(&uses).unwrap(),
            )
            .unwrap();
            keep_image(
                &image,
                &cache.path(&key, ThumbnailSize::Small),
                &cache.path(&key, ThumbnailSize::Large),
            )
            .unwrap();
            rows.push(Scene {
                name: path.as_str().to_owned(),
                path,
                size: None,
                repository: Some(RepositorySummary {
                    id: repository.clone(),
                    name: "fixture".to_owned(),
                }),
                picture: None,
                revision: Some(revision.clone()),
                layer: false,
                indexing: false,
                authored_cover: index == 7,
            });
        }
        scenes.remember_local(&repository, Some(&revision), &entries);

        let (ready, bytes, _) = cache.initial_pictures(&scenes, &mut rows[..8], 8).await;
        assert_eq!(ready, 8);
        assert!(bytes > 0 && bytes <= INITIAL_PREVIEW_BYTES);
        assert!(rows[..8].iter().all(|row| row.picture.is_some()));
        let (ready, _, _) = cache.initial_pictures(&scenes, &mut rows[8..], 1).await;
        assert_eq!(ready, 0);
        assert_eq!(
            rows[8].picture, None,
            "a mounted layer must remain on the native read path"
        );

        rows[0].picture = None;
        let permit = INITIAL_READS
            .try_acquire_many(INITIAL_PICTURE_READS as u32)
            .unwrap();
        let (ready, bytes, _) = tokio::time::timeout(
            Duration::from_millis(100),
            cache.initial_pictures(&scenes, &mut rows[..1], 1),
        )
        .await
        .expect("the listing must not wait for capacity");
        assert_eq!((ready, bytes), (0, 0));
        drop(permit);

        let root = rows[0].path.as_str();
        let probe = local_probe(
            &ThumbnailRequest {
                repository: repository.clone(),
                branch: stage::frozen_branch(Some(&revision)).unwrap(),
                path: rows[0].path.clone(),
                size: ThumbnailSize::Small,
            },
            "root-address",
        )
        .unwrap();
        std::fs::remove_file(cache.path(&key(&repository, &probe, root), ThumbnailSize::Small))
            .unwrap();
        let (ready, _, _) = cache.initial_pictures(&scenes, &mut rows[..1], 1).await;
        assert_eq!(ready, 0, "a cold or lost JPEG never draws from the listing");

        rows[1].picture = None;
        rows[1].repository = None;
        let (ready, _, _) = cache.initial_pictures(&scenes, &mut rows[1..2], 1).await;
        assert_eq!(
            ready, 0,
            "a row without a current grant witness must never seed"
        );
        assert_eq!(rows[1].picture, None);
    }

    #[test]
    fn a_current_grant_does_not_come_from_the_kept_tree_or_an_earlier_caller() {
        let repository = RepositoryId::parse("readable").unwrap();
        let another = RepositoryId::parse("another").unwrap();
        assert!(permits(
            &Ok(HashSet::from([repository.clone()])),
            &repository
        ));
        assert!(!permits(&Ok(HashSet::from([another])), &repository));
        assert!(!permits(&Ok(HashSet::new()), &repository));
    }
}
