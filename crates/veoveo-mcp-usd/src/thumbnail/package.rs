//! Thumbnails for self-contained stages in Artifact.
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, ensure};
use futures::StreamExt as _;
use veoveo_mcp_artifact::{
    client::ArtifactClient,
    contract::{ArtifactId, ArtifactState, ReadArtifact},
};

use super::{RECIPE, Thumbnails, checksum, draw_frame, keep};
use crate::{
    contract::{StageThumbnail, ThumbnailSize},
    stage,
};

const MAX_PACKAGE_BYTES: u64 = 128 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

impl Thumbnails {
    pub(crate) async fn artifact_package(
        &self,
        client: &ArtifactClient,
        id: ArtifactId,
        size: ThumbnailSize,
    ) -> anyhow::Result<StageThumbnail> {
        let record = client
            .calls()
            .read(ReadArtifact { artifact: id })
            .await
            .map_err(|_| anyhow!("the artifact could not be read"))?
            .artifact;
        let is_package = super::package(record.name.as_str())
            || record.media_type.as_str() == "model/vnd.usdz+zip";
        let Some(expected) = record
            .size
            .map(|bytes| bytes.bytes())
            .filter(|&bytes| bytes > 0 && bytes <= MAX_PACKAGE_BYTES)
        else {
            return Ok(StageThumbnail::default());
        };
        if record.state != ArtifactState::Available || !is_package {
            return Ok(StageThumbnail::default());
        }
        let started = Instant::now();
        let id_text = id.to_string();
        let key = checksum([RECIPE, "artifact-usdz", &id_text]);
        let turn = self.turn(&key);
        let _turn = turn.lock().await;
        if let Some(picture) = self.kept(&key, size).await {
            tracing::info!(
                outcome = "cache_hit",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "usd artifact package thumbnail"
            );
            return Ok(picture);
        }
        if self.package_failed_lately(&key).await.is_some() {
            return Ok(StageThumbnail::default());
        }
        let _permit = self.permits.acquire().await?;
        let bytes = tokio::time::timeout(DOWNLOAD_TIMEOUT, package_bytes(client, id, expected))
            .await
            .context("the package download timed out")??;
        let Some(package) = stage::self_contained_package(bytes, id_text).await? else {
            return Ok(StageThumbnail::default());
        };
        let folder = tempfile::tempdir().context("making the package thumbnail folder")?;
        let drawn = match draw_frame(folder.path(), package).await {
            Ok(drawn) => drawn,
            Err(error) if error.is::<crate::render::NoVisibleGeometry>() => {
                let _ = tokio::fs::write(self.failed_path(&key), b"no_visible_geometry").await;
                return Ok(StageThumbnail::default());
            }
            Err(error) => return Err(error),
        };
        let small = self.path(&key, ThumbnailSize::Small);
        let large = self.path(&key, ThumbnailSize::Large);
        let draw_ms = drawn.milliseconds;
        tokio::task::spawn_blocking(move || keep(&drawn.output, &small, &large)).await??;
        tracing::info!(
            outcome = "drawn",
            bytes = expected,
            draw_ms,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "usd artifact package thumbnail"
        );
        Ok(self.kept(&key, size).await.unwrap_or_default())
    }
}

async fn package_bytes(
    client: &ArtifactClient,
    id: ArtifactId,
    size: u64,
) -> anyhow::Result<Vec<u8>> {
    let downloaded = client
        .download(id)
        .await
        .map_err(|_| anyhow!("the artifact bytes could not be read"))?;
    ensure!(
        downloaded.artifact.artifact_id == id
            && downloaded.length.is_none_or(|length| length == size),
        "the package did not match its artifact record"
    );
    let mut bytes = Vec::new();
    let mut body = downloaded.body;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|_| anyhow!("the artifact bytes could not be read"))?;
        ensure!(
            (bytes.len() as u64 + chunk.len() as u64) <= size,
            "the package exceeded its stated size"
        );
        bytes.extend_from_slice(&chunk);
    }
    ensure!(
        bytes.len() as u64 == size,
        "the package did not match its stated size"
    );
    Ok(bytes)
}
