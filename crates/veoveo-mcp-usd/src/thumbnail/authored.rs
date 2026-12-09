//! A stage's authored image, chosen by its conventional sibling path.
use std::io::Cursor;

use anyhow::{Context as _, ensure};

use super::{RECIPE, Thumbnails, checksum, keep_image};
use crate::{
    contract::{BranchName, StagePath, StageThumbnail, ThumbnailRequest, ThumbnailSize},
    hub::{Probe, Reader},
};

const COVER_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn cover_path(stage: &StagePath) -> String {
    let path = stage.as_str();
    let (directory, name) = path
        .rsplit_once('/')
        .map_or(("", path), |(directory, name)| (directory, name));
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let prefix = if directory.is_empty() {
        String::new()
    } else {
        format!("{directory}/")
    };
    format!("{prefix}.thumbs/{stem}_thumbnail.png")
}

pub(crate) fn is_cover_path(path: &str) -> bool {
    path.rsplit_once('/').is_some_and(|(parent, name)| {
        parent.rsplit('/').next() == Some(".thumbs") && name.ends_with("_thumbnail.png")
    })
}

fn key(probe: &Probe) -> Option<String> {
    (!probe.address.is_empty()).then(|| checksum([RECIPE, "authored-png-fit-v2", &probe.address]))
}

impl Thumbnails {
    pub(super) async fn ready_cover(
        &self,
        probe: &Probe,
        size: ThumbnailSize,
    ) -> Option<StageThumbnail> {
        self.kept(&key(probe)?, size).await
    }

    pub(super) async fn authored_cover(
        &self,
        reader: &Reader,
        request: &ThumbnailRequest,
        branch: &BranchName,
    ) -> anyhow::Result<StageThumbnail> {
        let path = cover_path(&request.path);
        let probe = self
            .probe(reader, &request.repository, branch, &path)
            .await?;
        let key = key(&probe).context("the cover omitted its address")?;
        let turn = self.turn(&key);
        let _turn = turn.lock().await;
        if let Some(thumbnail) = self.kept(&key, request.size).await {
            return Ok(thumbnail);
        }
        let file = reader
            .bounded_file(&request.repository, branch, &path, COVER_BYTES)
            .await?;
        ensure!(
            file.address == probe.address,
            "the cover address changed while reading it"
        );
        let small = self.path(&key, ThumbnailSize::Small);
        let large = self.path(&key, ThumbnailSize::Large);
        tokio::task::spawn_blocking(move || {
            let mut reader =
                image::ImageReader::with_format(Cursor::new(file.bytes), image::ImageFormat::Png);
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(4096);
            limits.max_image_height = Some(4096);
            limits.max_alloc = Some(128 * 1024 * 1024);
            reader.limits(limits);
            keep_image(
                &reader.decode().context("decoding the authored PNG")?,
                &small,
                &large,
            )
        })
        .await??;
        self.kept(&key, request.size)
            .await
            .context("the authored JPEG was not kept")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authored_thumbnails_keep_the_roots_actual_filename_and_directory() {
        for (root, picture) in [
            ("box.usda", ".thumbs/box_thumbnail.png"),
            (
                "asset/simready_usd/table.v2.usd",
                "asset/simready_usd/.thumbs/table.v2_thumbnail.png",
            ),
        ] {
            assert_eq!(cover_path(&StagePath::parse(root).unwrap()), picture);
            assert!(is_cover_path(picture));
        }
        assert!(!is_cover_path("asset/artwork/table_thumbnail.png"));
    }
}
