//! Direct file addresses in whole trees already read for the scenes catalog.
use std::{collections::VecDeque, mem::size_of, sync::Arc};

use crate::{
    contract::RepositoryId,
    hub::{EntryKind, TreeEntry},
};

const MOST_TREES: usize = 64;
const MOST_ENTRIES: usize = 250_000;
const MOST_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct LocalFiles {
    addresses: Box<[(String, String)]>,
    bytes: usize,
}

impl LocalFiles {
    pub(super) fn of(entries: &[TreeEntry]) -> Option<Self> {
        if entries.len() > MOST_ENTRIES {
            return None;
        }
        let mut ordered: Vec<_> = entries.iter().collect();
        ordered.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        if ordered.windows(2).any(|pair| pair[0].path == pair[1].path) {
            return None;
        }
        let mut addresses = Vec::new();
        let mut bytes = 0;
        for &entry in &ordered {
            if entry.kind != EntryKind::File || !inside_local_folders(&entry.path, &ordered) {
                continue;
            }
            let Some(address) = entry.address.as_ref().filter(|address| !address.is_empty()) else {
                continue;
            };
            bytes += entry.path.len() + address.len() + size_of::<(String, String)>();
            if bytes > MOST_BYTES {
                return None;
            }
            addresses.push((entry.path.clone(), address.clone()));
        }
        Some(Self {
            addresses: addresses.into_boxed_slice(),
            bytes,
        })
    }

    pub(crate) fn address(&self, path: &str) -> Option<&str> {
        let index = self
            .addresses
            .binary_search_by(|(found, _)| found.as_str().cmp(path))
            .ok()?;
        Some(&self.addresses[index].1)
    }
}

fn inside_local_folders(mut path: &str, entries: &[&TreeEntry]) -> bool {
    while let Some((parent, _)) = path.rsplit_once('/') {
        let Ok(index) = entries.binary_search_by(|entry| entry.path.as_str().cmp(parent)) else {
            return false;
        };
        if entries[index].kind != EntryKind::Directory {
            return false;
        }
        path = parent;
    }
    true
}

#[derive(Default)]
pub(super) struct LocalTrees {
    trees: VecDeque<(RepositoryId, String, Arc<LocalFiles>)>,
    bytes: usize,
}

impl LocalTrees {
    pub(super) fn get(
        &mut self,
        repository: &RepositoryId,
        revision: &str,
    ) -> Option<Arc<LocalFiles>> {
        let index = self
            .trees
            .iter()
            .position(|(owner, pin, _)| owner == repository && pin == revision)?;
        let entry = self.trees.remove(index)?;
        let files = entry.2.clone();
        self.trees.push_back(entry);
        Some(files)
    }

    pub(super) fn keep(&mut self, repository: &RepositoryId, revision: &str, files: LocalFiles) {
        if self.get(repository, revision).is_some() {
            return;
        }
        while self.trees.len() >= MOST_TREES || self.bytes + files.bytes > MOST_BYTES {
            let Some((_, _, removed)) = self.trees.pop_front() else {
                return;
            };
            self.bytes -= removed.bytes;
        }
        self.bytes += files.bytes;
        self.trees
            .push_back((repository.clone(), revision.to_owned(), Arc::new(files)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, kind: EntryKind, address: Option<&str>) -> TreeEntry {
        TreeEntry {
            path: path.to_owned(),
            kind,
            size: None,
            address: address.map(str::to_owned),
        }
    }

    #[test]
    fn only_unambiguous_addressed_files_outside_mounts_prove_content() {
        use EntryKind::{Directory, File, Link};
        let mut entries = vec![
            entry("root.usda", File, Some("root")),
            entry("parts/textures/mat.png", File, Some("texture")),
            entry("parts/unknown", File, None),
            entry("parts/empty", File, Some("")),
            entry("mount", Link, Some("target")),
            entry("mount/subtree", Directory, None),
            entry("mount/subtree/file.usda", File, Some("linked")),
            entry("missing/parent.usda", File, Some("omitted-parent")),
            entry("parts", Directory, Some("directory")),
            entry("parts/textures", Directory, None),
        ];
        let files = LocalFiles::of(&entries).unwrap();
        assert_eq!(files.address("parts/textures/mat.png"), Some("texture"));
        assert_eq!(files.address("root.usda"), Some("root"));
        for path in [
            "mount",
            "mount/subtree/file.usda",
            "parts",
            "parts/unknown",
            "parts/empty",
            "missing/parent.usda",
        ] {
            assert_eq!(files.address(path), None, "{path}");
        }
        entries.push(entry("root.usda", Link, None));
        assert!(LocalFiles::of(&entries).is_none());
    }

    #[test]
    fn file_addresses_are_isolated_by_repository_and_frozen_revision() {
        let mut trees = LocalTrees::default();
        let first = RepositoryId::parse("first").unwrap();
        let second = RepositoryId::parse("second").unwrap();
        for (owner, pin, address) in [
            (&first, "one", "original"),
            (&first, "two", "changed"),
            (&second, "one", "other repository"),
        ] {
            let tree =
                LocalFiles::of(&[entry("root.usda", EntryKind::File, Some(address))]).unwrap();
            trees.keep(owner, pin, tree);
        }
        assert_eq!(
            trees.get(&first, "one").unwrap().address("root.usda"),
            Some("original")
        );
        assert_eq!(
            trees.get(&first, "two").unwrap().address("root.usda"),
            Some("changed")
        );
        assert_eq!(
            trees.get(&second, "one").unwrap().address("root.usda"),
            Some("other repository")
        );
        assert!(trees.get(&second, "two").is_none());
    }
}
