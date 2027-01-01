//! The scenes of a repository at one revision, by one read of its whole tree. A scene is a folder
//! with exactly one stage in it at any depth, or with a stage named for it beside other layers,
//! known by the folder's name; or else a stage on its own, known by its file's. A revision fixes
//! all of this, so it is held in memory, and each person's read of the repository's top is what
//! says they may read it now.
mod catalog;
mod local;

pub(crate) use catalog::CatalogEntry;
pub(crate) use local::LocalFiles;

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use tokio::sync::Semaphore;

use crate::{
    contract::{BranchName, RepositoryId, StagePath},
    hub::{EntryKind, HubError, Reader, TreeEntry},
    thumbnail::{cover_path, is_cover_path},
};

const STAGES: [&str; 4] = ["usd", "usda", "usdc", "usdz"];
const CATALOG_RETRY: Duration = Duration::from_secs(4);
static CATALOG_SCANS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(4));

fn stage_stem(name: &str) -> Option<&str> {
    let (stem, extension) = name.rsplit_once('.')?;
    STAGES
        .contains(&extension.to_ascii_lowercase().as_str())
        .then_some(stem)
}

/// One scene.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    pub path: String,
    pub size: Option<u64>,
    pub address: String,
}

/// A repository's scenes at one revision.
#[derive(Debug)]
pub struct RepositoryScenes {
    pub revision: Option<String>,
    pub scenes: Vec<Found>,
    authored_covers: HashSet<String>,
    entries: Vec<TreeEntry>,
    catalog: Mutex<BrowserCatalog>,
}

#[derive(Debug)]
struct BrowserCatalog {
    items: Arc<[CatalogEntry]>,
    evidence: catalog::Evidence,
    pending: bool,
    running: bool,
    retry_at: Instant,
    follow: bool,
}

pub(crate) struct CatalogPage {
    pub(crate) items: Arc<[CatalogEntry]>,
    pub(crate) indexing: bool,
}

#[derive(Default)]
struct Folder<'a> {
    folders: Vec<&'a TreeEntry>,
    stages: Vec<&'a TreeEntry>,
    /// The stage that stands for everything in this folder, and how many it holds.
    only: Option<&'a TreeEntry>,
    count: usize,
}

impl RepositoryScenes {
    pub fn find(entries: Vec<TreeEntry>, revision: Option<String>) -> Self {
        let mut folders: HashMap<&str, Folder> = HashMap::new();
        folders.entry("").or_default();
        for entry in &entries {
            let parent = entry.path.rsplit_once('/').map_or("", |(parent, _)| parent);
            let name = entry.path.rsplit('/').next().unwrap_or_default();
            match entry.kind {
                EntryKind::Directory => {
                    folders.entry(&entry.path).or_default();
                    folders.entry(parent).or_default().folders.push(entry);
                }
                EntryKind::File if stage_stem(name).is_some() => {
                    folders.entry(parent).or_default().stages.push(entry);
                }
                _ => {}
            }
        }
        let mut paths: Vec<&str> = folders.keys().copied().collect();
        paths.sort_by_key(|path| {
            std::cmp::Reverse(path.matches('/').count() + usize::from(!path.is_empty()))
        });
        for path in paths {
            let name = path.rsplit('/').next().unwrap_or_default();
            let inside: Vec<_> = folders[path]
                .folders
                .iter()
                .filter_map(|entry| folders.get(entry.path.as_str()))
                .map(|folder| (folder.count, folder.only))
                .collect();
            let Some(folder) = folders.get_mut(path) else {
                continue;
            };
            let root = folder.stages.iter().copied().find(|stage| {
                let file = stage.path.rsplit('/').next().unwrap_or_default();
                !name.is_empty() && stage_stem(file) == Some(name)
            });
            folder.count =
                folder.stages.len() + inside.iter().map(|(count, _)| count).sum::<usize>();
            folder.only = root.or_else(|| {
                (folder.count == 1)
                    .then(|| folder.stages.first().copied())
                    .flatten()
                    .or_else(|| {
                        (folder.count == 1)
                            .then(|| inside.iter().find_map(|(_, only)| *only))
                            .flatten()
                    })
            });
            if root.is_some() {
                folder.count = 1;
            }
        }
        let mut scenes = Vec::new();
        let mut stack = vec![""];
        while let Some(path) = stack.pop() {
            let folder = &folders[path];
            for entry in &folder.folders {
                let inside = &folders[entry.path.as_str()];
                match inside.only {
                    Some(stage) => {
                        let name = entry.path.rsplit('/').next().unwrap_or_default();
                        scenes.extend(found(name, stage, entry.size));
                    }
                    None => stack.push(entry.path.as_str()),
                }
            }
            if !path.is_empty() && folder.only.is_some() {
                continue;
            }
            for stage in &folder.stages {
                let file = stage.path.rsplit('/').next().unwrap_or_default();
                scenes.extend(found(stage_stem(file).unwrap_or(file), stage, stage.size));
            }
        }
        scenes.sort_by_key(|scene| scene.path.to_lowercase());
        let authored_covers = entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::File && is_cover_path(&entry.path))
            .map(|entry| entry.path.clone())
            .collect();
        let entries: Vec<_> = entries
            .into_iter()
            .filter(|entry| {
                entry.kind == EntryKind::File
                    && (stage_stem(&entry.path).is_some()
                        || catalog::is_root_declaration(&entry.path))
            })
            .collect();
        let items = catalog::initial(&entries, &scenes);
        let pending = !items.is_empty();
        Self {
            revision,
            scenes,
            authored_covers,
            entries,
            catalog: Mutex::new(BrowserCatalog {
                items: items.into(),
                evidence: catalog::Evidence::default(),
                pending,
                running: false,
                retry_at: Instant::now(),
                follow: pending,
            }),
        }
    }

    pub(crate) fn has_authored_cover(&self, stage: &StagePath) -> bool {
        self.authored_covers.contains(&cover_path(stage))
    }

    pub(crate) fn catalog(
        self: &Arc<Self>,
        reader: &Reader,
        repository: &RepositoryId,
        start: bool,
    ) -> CatalogPage {
        let mut cache = self
            .catalog
            .lock()
            .unwrap_or_else(|cache| cache.into_inner());
        let due = start && cache.pending && !cache.running && cache.retry_at <= Instant::now();
        if due && let Ok(permit) = CATALOG_SCANS.try_acquire() {
            cache.running = true;
            let evidence = cache.evidence.clone();
            let start_count = evidence.len();
            let (reader, repository, source) = (reader.clone(), repository.clone(), self.clone());
            tokio::spawn(async move {
                let _permit = permit;
                let (items, evidence, incomplete) = catalog::catalog(
                    &reader,
                    &repository,
                    source.revision.as_deref(),
                    &source.entries,
                    &source.scenes,
                    evidence,
                )
                .await;
                let progressed = evidence.len() > start_count;
                let mut cache = source
                    .catalog
                    .lock()
                    .unwrap_or_else(|cache| cache.into_inner());
                cache.items = items.into();
                cache.evidence = evidence;
                cache.pending = incomplete;
                cache.running = false;
                cache.retry_at = Instant::now() + CATALOG_RETRY;
                cache.follow = incomplete && progressed;
            });
        }
        CatalogPage {
            items: cache.items.clone(),
            indexing: start && (cache.running || cache.follow || due),
        }
    }
}

fn found(name: &str, stage: &TreeEntry, size: Option<u64>) -> Option<Found> {
    Some(Found {
        name: name.to_owned(),
        path: stage.path.clone(),
        size,
        address: stage.address.clone()?,
    })
}

// Scope the cache by the exact selection, including withdrawals within a revision.
type Place = (RepositoryId, BranchName, Vec<String>);
type Held = HashMap<Place, Arc<RepositoryScenes>>;

pub(crate) fn under(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

/// Keep only ancestor directories required for traversal, never neighboring stages.
fn published(entries: Vec<TreeEntry>, roots: &[String]) -> Vec<TreeEntry> {
    entries
        .into_iter()
        .filter(|entry| {
            roots.iter().any(|root| under(&entry.path, root))
                || (entry.kind == EntryKind::Directory
                    && roots.iter().any(|root| {
                        root.strip_prefix(&entry.path)
                            .is_some_and(|suffix| suffix.starts_with('/'))
                    }))
        })
        .collect()
}

#[derive(Clone, Default)]
pub struct Scenes {
    held: Arc<Mutex<Held>>,
    turns: Arc<Mutex<HashMap<Place, Arc<tokio::sync::Mutex<()>>>>>,
    local: Arc<Mutex<local::LocalTrees>>,
}

impl Scenes {
    /// Addresses from an existing exact tree. A moving ref or an isolated preview never starts a tree read.
    pub(crate) fn local_files(
        &self,
        repository: &RepositoryId,
        branch: &BranchName,
    ) -> Option<Arc<LocalFiles>> {
        let revision = branch.as_str().strip_prefix('@')?;
        self.local
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .get(repository, revision)
    }

    pub(crate) fn remember_local(
        &self,
        repository: &RepositoryId,
        revision: Option<&str>,
        entries: &[TreeEntry],
    ) {
        if let Some(revision) = revision
            && entries
                .iter()
                .any(|entry| entry.kind == EntryKind::File && stage_stem(&entry.path).is_some())
            && let Some(files) = LocalFiles::of(entries)
        {
            self.local
                .lock()
                .unwrap_or_else(|held| held.into_inner())
                .keep(repository, revision, files);
        }
    }

    /// Recheck the caller even for a warm immutable tree.
    pub async fn collection(
        &self,
        reader: &Reader,
        repository: &RepositoryId,
        branch: &BranchName,
        roots: Vec<String>,
    ) -> Result<Arc<RepositoryScenes>, HubError> {
        let expected = branch
            .as_str()
            .strip_prefix('@')
            .ok_or(HubError::Revision)?;
        let authorized = |scenes| async move {
            let tip = reader.listing(repository, branch, &[]).await?.revision;
            if tip.as_deref() != Some(expected) {
                return Err(HubError::Revision);
            }
            Ok(scenes)
        };
        let key = (repository.clone(), branch.clone(), roots);
        let current = || {
            self.held
                .lock()
                .unwrap_or_else(|held| held.into_inner())
                .get(&key)
                .cloned()
        };
        if let Some(scenes) = current() {
            return authorized(scenes).await;
        }
        let turn = {
            let mut turns = self.turns.lock().unwrap_or_else(|held| held.into_inner());
            turns.retain(|_, turn| Arc::strong_count(turn) > 1);
            turns.entry(key.clone()).or_default().clone()
        };
        let _turn = turn.lock().await;
        if let Some(scenes) = current() {
            drop(_turn);
            return authorized(scenes).await;
        }
        let tree = reader.tree(repository, branch).await?;
        if tree.revision.as_deref() != Some(expected) {
            return Err(HubError::Revision);
        }
        self.remember_local(repository, tree.revision.as_deref(), &tree.entries);
        let entries = published(tree.entries, &key.2);
        let scenes = Arc::new(RepositoryScenes::find(entries, tree.revision));
        let mut held = self.held.lock().unwrap_or_else(|held| held.into_inner());
        if held.len() >= 64
            && let Some(evicted) = held.keys().next().cloned()
        {
            held.remove(&evicted);
        }
        held.insert(key, scenes.clone());
        Ok(scenes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, kind: EntryKind) -> TreeEntry {
        TreeEntry {
            path: path.to_owned(),
            kind,
            size: Some(3),
            address: (kind == EntryKind::File).then(|| "ad".to_owned()),
        }
    }

    #[test]
    fn classification_only_receives_published_subtrees_and_their_ancestors() {
        use EntryKind::{Directory as D, File as F};
        let rows = vec![
            entry("hall", D),
            entry("hall/root.usda", F),
            entry("hallway", D),
            entry("hallway/hidden.usda", F),
            entry("floor", D),
            entry("floor/chosen.usdz", F),
            entry("floor/private.usda", F),
        ];
        let roots = ["hall".to_owned(), "floor/chosen.usdz".to_owned()];
        let selected = published(rows.clone(), &roots);
        assert_eq!(
            selected
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["hall", "hall/root.usda", "floor", "floor/chosen.usdz"]
        );
        assert!(published(rows.clone(), &[]).is_empty());
        let narrowed = published(rows, &roots[1..]);
        assert_eq!(narrowed.len(), 2);
        assert_eq!(narrowed[1].path, "floor/chosen.usdz");
    }

    #[test]
    fn scenes_are_found_at_any_depth_by_their_folders_names() {
        use EntryKind::{Directory as D, File as F};
        let entries = [
            ("chameleon", D),
            ("chameleon/chameleon.usdz", F),
            ("franka", D),
            ("franka/arm.usd", F),
            ("franka/franka.usd", F),
            ("rigid", D),
            ("rigid/R001", D),
            ("rigid/R001/01_compact", D),
            ("rigid/R001/01_compact/meta.json", F),
            ("rigid/R001/01_compact/physx", D),
            ("rigid/R001/01_compact/physx/model.usdc", F),
            ("rigid/R001/02_steel", D),
            ("rigid/R001/02_steel/physx", D),
            ("rigid/R001/02_steel/physx/model.usdc", F),
            ("parts", D),
            ("parts/a.usda", F),
            ("parts/b.usda", F),
            ("src", D),
            ("src/main.rs", F),
            ("top.usdz", F),
        ]
        .map(|(path, kind)| entry(path, kind));
        let found = RepositoryScenes::find(entries.to_vec(), None);
        let names: Vec<(&str, &str)> = found
            .scenes
            .iter()
            .map(|scene| (scene.name.as_str(), scene.path.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("chameleon", "chameleon/chameleon.usdz"),
                ("franka", "franka/franka.usd"),
                ("a", "parts/a.usda"),
                ("b", "parts/b.usda"),
                ("01_compact", "rigid/R001/01_compact/physx/model.usdc"),
                ("02_steel", "rigid/R001/02_steel/physx/model.usdc"),
                ("top", "top.usdz"),
            ]
        );
    }
}
