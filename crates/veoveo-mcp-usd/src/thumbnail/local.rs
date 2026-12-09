//! Cache checks against an immutable local tree and the caller's current repository grants.
use std::{
    collections::HashSet,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

use tokio::sync::OnceCell;

use super::{
    Thumbnails, Uses, cover_path, empty, key, package, ready_picture, unavailable_picture,
};
use crate::{
    contract::{ReadyThumbnail, RepositoryId, ThumbnailRequest, ThumbnailStatus},
    hub::{HubError, Probe, Reader},
    scenes::{LocalFiles, Scenes},
};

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
        let probe = Probe {
            address: root_address.to_owned(),
            revision: Some(request.branch.as_str().strip_prefix('@')?.to_owned()),
        };
        let noted = tokio::fs::read(self.uses_path(&request.repository, &probe, root)).await;
        let uses: Uses = match noted {
            Ok(bytes) => serde_json::from_slice(&bytes).ok()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let key = key(&request.repository, &probe, root);
                return Some(
                    self.failed_lately(&key)
                        .await
                        .map_or_else(|| empty(ThumbnailStatus::Pending), unavailable_picture),
                );
            }
            Err(_) => return None,
        };
        let matches = if package(root) {
            uses.key == key(&request.repository, &probe, root) && uses.self_contained(root_address)
        } else {
            uses.matches_local(root, root_address, |path| files.address(path))
        };
        if !matches {
            return None;
        }
        Some(
            self.kept(&uses.key, request.size)
                .await
                .map_or_else(|| empty(ThumbnailStatus::Pending), ready_picture),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
