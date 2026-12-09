//! Composition metadata for the browser's scene and layer listings.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    hash::Hash,
    sync::Arc,
    time::Duration,
};

use futures::{StreamExt as _, stream};
use openusd::{sdf, vt::Value};
use serde::Deserialize;
use tokio::time::{Instant, timeout_at};

use super::{Found, found, stage_stem};
use crate::{
    contract::{BranchName, RepositoryId, StagePath},
    hub::{EntryKind, Reader, TreeEntry},
    stage::frozen_branch,
};

const ROOTS_FILE: &str = ".metadata/com.nvidia.simready.root_usds.json";
const SCAN_TIME: Duration = Duration::from_secs(30);
const READ_TIME: Duration = Duration::from_secs(4);
const SCAN_FILES: usize = 64;
const SCAN_BYTES: u64 = 12 * 1024 * 1024;
const LAYER_BYTES: u64 = 2 * 1024 * 1024;
const MANIFEST_BYTES: u64 = 64 * 1024;
const SCAN_CONCURRENCY: usize = 8;

#[derive(Debug)]
pub(crate) struct CatalogEntry {
    pub(crate) found: Found,
    pub(crate) layer: bool,
}

/// Composition edges derived only from layers in the parent's own authorized tree.
type Edges = BTreeMap<String, BTreeSet<String>>;

#[derive(Debug, Default, Clone)]
pub(super) struct Evidence {
    edges: Edges,
    declarations: BTreeMap<String, Vec<String>>,
    retry_declarations: HashSet<String>,
    retry_edges: HashSet<String>,
}

impl Evidence {
    pub(super) fn len(&self) -> usize {
        self.edges.len() + self.declarations.len()
    }
}

fn stage_files(entries: &[TreeEntry]) -> BTreeMap<&str, &TreeEntry> {
    entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::File && StagePath::parse(&entry.path).is_ok())
        .map(|entry| (entry.path.as_str(), entry))
        .collect()
}

pub(super) fn initial(entries: &[TreeEntry], previous: &[Found]) -> Vec<CatalogEntry> {
    items(stage_files(entries), previous, &HashSet::new())
}

pub(super) async fn catalog(
    reader: &Reader,
    repository: &RepositoryId,
    revision: Option<&str>,
    entries: &[TreeEntry],
    previous: &[Found],
    mut evidence: Evidence,
) -> (Vec<CatalogEntry>, Evidence, bool) {
    let started = Instant::now();
    let files = stage_files(entries);
    let mut directory_counts = HashMap::new();
    let mut tree_counts = HashMap::new();
    for &path in files.keys() {
        let mut folder = parent(path);
        *directory_counts.entry(folder).or_insert(0) += 1;
        loop {
            *tree_counts.entry(folder).or_insert(0) += 1;
            if folder.is_empty() {
                break;
            }
            folder = parent(folder);
        }
    }
    let structural_roots = files.keys().filter(|&&path| {
        let folder = parent(path);
        let folder_name = filename(folder);
        is_package(path)
            || (!folder.is_empty()
                && (stage_stem(filename(path)) == Some(folder_name)
                    || (directory_counts[folder] == 1 && tree_counts[folder] > 1)))
    });
    let mut roots: BTreeSet<String> = structural_roots.map(|&path| path.to_owned()).collect();
    let mut incomplete = false;
    if let Ok(branch) = frozen_branch(revision) {
        let deadline = Instant::now() + SCAN_TIME;
        incomplete |= read_declarations(
            reader,
            repository,
            &branch,
            entries,
            deadline,
            &mut evidence.declarations,
            &mut evidence.retry_declarations,
        )
        .await;
        roots.extend(
            evidence
                .declarations
                .values()
                .flatten()
                .filter(|path| files.contains_key(path.as_str()))
                .cloned(),
        );
        let mut queue: VecDeque<_> = roots.iter().cloned().collect();
        queue.extend(evidence.edges.values().flatten().cloned());
        // Several stages beside each other can be siblings or a root and its layers. Only the
        // authored arcs tell the difference. An isolated leaf needs no scan to remain listed.
        queue.extend(
            files
                .keys()
                .copied()
                .filter(|&path| tree_counts[parent(path)] > 1 && !roots.contains(path))
                .map(str::to_owned),
        );
        incomplete |= read_edges(
            reader,
            repository,
            &branch,
            &files,
            queue,
            deadline,
            &mut evidence,
        )
        .await;
    }
    let layers = supporting_layers(&files, &roots, &evidence.edges);
    let items = items(files, previous, &layers);
    tracing::info!(
        stages = items.len(),
        declared_or_structural_roots = roots.len(),
        inspected_layers = evidence.edges.len(),
        supporting_layers = layers.len(),
        incomplete,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "usd scene composition catalog"
    );
    (items, evidence, incomplete)
}

fn items(
    files: BTreeMap<&str, &TreeEntry>,
    previous: &[Found],
    layers: &HashSet<String>,
) -> Vec<CatalogEntry> {
    let previous_names: HashMap<_, _> = previous
        .iter()
        .map(|scene| (scene.path.as_str(), scene.name.as_str()))
        .collect();
    let mut items = Vec::new();
    for (path, file) in files {
        let name = previous_names
            .get(path)
            .copied()
            .unwrap_or_else(|| stage_stem(filename(path)).unwrap_or(path));
        if let Some(found) = found(name, file, file.size) {
            items.push(CatalogEntry {
                found,
                layer: layers.contains(path),
            });
        }
    }
    items.sort_by_cached_key(|entry| entry.found.path.to_lowercase());
    items
}

#[derive(Deserialize)]
struct RootDeclaration {
    format_version: String,
    entries: Vec<String>,
}

async fn read_declarations(
    reader: &Reader,
    repository: &RepositoryId,
    branch: &BranchName,
    entries: &[TreeEntry],
    deadline: Instant,
    declarations: &mut BTreeMap<String, Vec<String>>,
    retried: &mut HashSet<String>,
) -> bool {
    let mut waiting: Vec<_> = entries
        .iter()
        .filter(|entry| {
            entry.kind == EntryKind::File
                && entry.size.is_some_and(|size| size <= MANIFEST_BYTES)
                && is_root_declaration(&entry.path)
                && !declarations.contains_key(&entry.path)
        })
        .collect();
    waiting.sort_by_key(|entry| retried.contains(&entry.path));
    let mut incomplete = waiting.len() > SCAN_FILES;
    let paths: Vec<_> = waiting
        .into_iter()
        .take(SCAN_FILES)
        .map(|entry| entry.path.clone())
        .collect();
    let results: Vec<_> = stream::iter(paths)
        .map(|path| async move {
            let result = timeout_at(
                (Instant::now() + READ_TIME).min(deadline),
                reader.bounded_file(repository, branch, &path, MANIFEST_BYTES as usize),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .map(|file| roots_from_declaration(&path, &file.bytes).unwrap_or_default());
            (path, result)
        })
        .buffer_unordered(SCAN_CONCURRENCY)
        .collect()
        .await;
    for (path, result) in results {
        if let Some(roots) = result {
            retried.remove(&path);
            declarations.insert(path, roots);
        } else {
            retried.insert(path);
            incomplete = true;
        }
    }
    incomplete
}

fn roots_from_declaration(path: &str, bytes: &[u8]) -> Option<Vec<String>> {
    let declaration: RootDeclaration = serde_json::from_slice(bytes).ok()?;
    if declaration.format_version != "1.0" {
        return None;
    }
    // The declarations are in an asset's .metadata folder and name files from the asset folder.
    let asset = parent(parent(path));
    Some(
        declaration
            .entries
            .iter()
            .filter_map(|entry| local_path(asset, entry))
            .collect(),
    )
}

async fn read_edges(
    reader: &Reader,
    repository: &RepositoryId,
    branch: &BranchName,
    files: &BTreeMap<&str, &TreeEntry>,
    mut queue: VecDeque<String>,
    deadline: Instant,
    evidence: &mut Evidence,
) -> bool {
    let edges = &mut evidence.edges;
    let retried = &mut evidence.retry_edges;
    queue
        .make_contiguous()
        .sort_by_key(|path| retried.contains(path));
    let mut seen: HashSet<_> = edges.keys().cloned().collect();
    let mut attempts = 0;
    let mut bytes_left = SCAN_BYTES;
    let mut incomplete = false;
    while !queue.is_empty() && attempts < SCAN_FILES && Instant::now() < deadline {
        let mut batch = Vec::new();
        while batch.len() < SCAN_CONCURRENCY && attempts < SCAN_FILES {
            let Some(path) = queue.pop_front() else { break };
            if !seen.insert(path.clone()) {
                continue;
            }
            let Some(size) = files[path.as_str()]
                .size
                .filter(|&size| size <= LAYER_BYTES)
            else {
                continue;
            };
            if is_package(&path) {
                continue;
            }
            if size > bytes_left {
                incomplete = true;
                continue;
            }
            attempts += 1;
            bytes_left -= size;
            batch.push(path);
        }
        let found: Vec<_> = stream::iter(batch)
            .map(|path| async move {
                let read = async {
                    let file = reader
                        .bounded_file(repository, branch, &path, LAYER_BYTES as usize)
                        .await
                        .ok()?;
                    let result = tokio::task::spawn_blocking(move || {
                        authored_arcs(Arc::from(&file.bytes[..]))
                    })
                    .await
                    .ok()?;
                    Some(result.unwrap_or_default())
                };
                let assets = timeout_at((Instant::now() + READ_TIME).min(deadline), read)
                    .await
                    .ok()
                    .flatten();
                (path, assets)
            })
            .buffer_unordered(SCAN_CONCURRENCY)
            .collect()
            .await;
        for (path, assets) in found {
            if let Some(assets) = assets {
                let targets: BTreeSet<_> = assets
                    .iter()
                    .filter_map(|asset| local_path(parent(&path), asset))
                    .filter(|target| *target != path && files.contains_key(target.as_str()))
                    .collect();
                for target in &targets {
                    if !seen.contains(target) {
                        queue.push_front(target.clone());
                    }
                }
                retried.remove(&path);
                edges.insert(path, targets);
            } else {
                retried.insert(path);
                incomplete = true;
            }
        }
    }
    incomplete || !queue.is_empty()
}

fn authored_arcs(bytes: Arc<[u8]>) -> Option<BTreeSet<String>> {
    let layer = sdf::Layer::from_bytes("gallery", bytes).ok()?;
    let data = layer.data();
    let fields = ["subLayers", "references", "payload"];
    let mut result = BTreeSet::new();
    for path in data.spec_paths() {
        let mask = data.field_mask(&path, &fields);
        for (index, &field) in fields.iter().enumerate() {
            if mask & (1 << index) == 0 {
                continue;
            }
            if let Some(value) = data.try_field(&path, field).ok()? {
                match value.as_ref() {
                    Value::StringVec(paths) => result.extend(paths.iter().cloned()),
                    Value::AssetPathVec(paths) => {
                        result.extend(paths.iter().map(|path| path.as_str().to_owned()))
                    }
                    Value::ReferenceListOp(op) => {
                        result.extend(authored_items(op).map(|arc| arc.asset_path.clone()))
                    }
                    Value::PayloadListOp(op) => {
                        result.extend(authored_items(op).map(|arc| arc.asset_path.clone()))
                    }
                    Value::Payload(arc) => {
                        result.insert(arc.asset_path.clone());
                    }
                    _ => {}
                }
            }
        }
    }
    Some(result)
}

fn authored_items<T: Clone + PartialEq + Hash>(op: &sdf::ListOp<T>) -> impl Iterator<Item = &T> {
    [
        op.explicit_items(),
        op.added_items(),
        op.prepended_items(),
        op.appended_items(),
    ]
    .into_iter()
    .flatten()
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn filename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

fn is_package(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("usdz"))
}

pub(super) fn is_root_declaration(path: &str) -> bool {
    path.strip_suffix(ROOTS_FILE)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
}

fn local_path(folder: &str, authored: &str) -> Option<String> {
    let path = authored
        .split_once('[')
        .map_or(authored, |(package, _)| package);
    if path.is_empty() || path.starts_with('/') || path.contains(['\\', ':']) {
        return None;
    }
    let mut parts: Vec<_> = folder.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "." => {}
            ".." => {
                parts.pop()?;
            }
            "" => return None,
            part => parts.push(part),
        }
    }
    let path = parts.join("/");
    StagePath::parse(&path).ok().map(|_| path)
}

fn supporting_layers(
    files: &BTreeMap<&str, &TreeEntry>,
    roots: &BTreeSet<String>,
    edges: &Edges,
) -> HashSet<String> {
    let targets: HashSet<_> = edges.values().flatten().map(String::as_str).collect();
    let mut queue: Vec<_> = files
        .keys()
        .copied()
        .filter(|&path| roots.contains(path) || !targets.contains(path))
        .collect();
    let mut visited = HashSet::new();
    let mut layers = HashSet::new();
    while let Some(path) = queue.pop() {
        if !visited.insert(path) {
            continue;
        }
        for target in edges.get(path).into_iter().flatten() {
            if !roots.contains(target) {
                layers.insert(target.clone());
            }
            queue.push(target);
        }
    }
    layers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_binary_root_exposes_arcs_from_unselected_variants() {
        let text = r#"#usda 1.0
(
    subLayers = [@./payloads/base.usda@]
)
def Xform "Asset" (
    references = @./payloads/geometry.usdc@</Geometry>
    variantSets = "physics"
    variants = { string physics = "disabled" }
)
{
    variantSet "physics" = {
        "disabled" { }
        "enabled" {
            def "Instances" (
                prepend payload = @./payloads/instances_physx.usda@</Instances>
            )
            {
            }
        }
    }
}
"#;
        let source = sdf::Layer::from_bytes("test.usda", text.as_bytes()).unwrap();
        let mut binary = std::io::Cursor::new(Vec::new());
        openusd::usdc::CrateWriter::write(source.data(), &mut binary).unwrap();
        assert_eq!(&binary.get_ref()[..8], b"PXR-USDC");
        let wanted = authored_arcs(Arc::from(binary.into_inner())).unwrap();
        assert_eq!(
            wanted,
            BTreeSet::from([
                "./payloads/base.usda".to_owned(),
                "./payloads/geometry.usdc".to_owned(),
                "./payloads/instances_physx.usda".to_owned(),
            ])
        );
    }

    #[test]
    fn declared_roots_and_unreferenced_stages_stay_beside_composed_roots() {
        let files = [
            "asset/simready_usd/table.usd",
            "asset/simready_usd/payloads/base.usda",
            "asset/simready_usd/payloads/instances_physx.usda",
            "asset/simready_usd/payloads/geometries.usd",
            "asset/standalone.usd",
            "arena/arena.usda",
        ]
        .map(|path| TreeEntry {
            path: path.to_owned(),
            kind: EntryKind::File,
            size: Some(42),
            address: Some("fixture".into()),
        });
        let declared = roots_from_declaration(
            "asset/.metadata/com.nvidia.simready.root_usds.json",
            br#"{"format_version":"1.0","entries":["simready_usd/table.usd"]}"#,
        )
        .unwrap();
        let roots = BTreeSet::from_iter(declared);
        let edges = [
            (
                "arena/arena.usda",
                ["asset/simready_usd/table.usd"].as_slice(),
            ),
            (
                "asset/simready_usd/table.usd",
                [
                    "asset/simready_usd/payloads/base.usda",
                    "asset/simready_usd/payloads/instances_physx.usda",
                ]
                .as_slice(),
            ),
            (
                "asset/simready_usd/payloads/base.usda",
                ["asset/simready_usd/payloads/geometries.usd"].as_slice(),
            ),
        ]
        .into_iter()
        .map(|(from, to)| {
            (
                from.to_owned(),
                to.iter().map(|path| (*path).to_owned()).collect(),
            )
        })
        .collect();
        let layers = supporting_layers(&stage_files(&files), &roots, &edges);
        assert_eq!(
            layers,
            HashSet::from([
                "asset/simready_usd/payloads/base.usda".to_owned(),
                "asset/simready_usd/payloads/instances_physx.usda".to_owned(),
                "asset/simready_usd/payloads/geometries.usd".to_owned(),
            ])
        );
        assert_eq!(
            local_path("asset/simready_usd", "../../library.usda").as_deref(),
            Some("library.usda")
        );
        assert!(local_path("asset", "../../outside.usd").is_none());
        assert!(local_path("asset", "https://other.example/scene.usd").is_none());
    }
}
