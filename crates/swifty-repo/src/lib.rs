use anyhow::{Context, Result};
use async_trait::async_trait;
use atomic_write_file::AtomicWriteFile;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderValue, IF_MODIFIED_SINCE, IF_NONE_MATCH};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::debug;

use fleet_download::{DownloadResult, DownloadService, DownloadSpec};

/// Check a remote manifest without writing repository cache or downloading mods.
pub async fn validate_remote_manifest(repo_url: &str, downloads: &DownloadService) -> Result<()> {
    let DownloadResult::Downloaded(manifest) =
        downloads.download_one("repo.json", repo_url, None).await?
    else {
        anyhow::bail!("unexpected 304 for an unconditional manifest request");
    };
    swifty_artifacts::read_repo_json(&manifest.bytes).context("parse repo.json")?;
    Ok(())
}

/// Internal cached blob stored as JSON.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepoCacheBlob {
    pub schema_version: u32,
    pub repo_url: String,
    pub repo: swifty_artifacts::RepoSpec,
    pub mods: BTreeMap<String, CachedModSrf>,
    pub repo_http: Option<HttpCacheHints>,
    #[serde(default)]
    pub icon_image_checksum: Option<String>,
    #[serde(default)]
    pub repo_json_checksum: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedModSrf {
    pub checksum: swifty_artifacts::Md5Digest,
    pub manifest: swifty_artifacts::SrfMod,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpCacheHints {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[async_trait]
pub trait RepoCacheStore: Send + Sync {
    async fn load_repo_cache(&self, repo_url: &str) -> Result<Option<RepoCacheBlob>>;
    async fn save_repo_cache(&self, repo_url: &str, blob: &RepoCacheBlob) -> Result<()>;
    fn cache_root_path(&self) -> Option<&Path> {
        None
    }
}

/// Simple filesystem-backed store: writes JSON files under a cache dir.
///
/// This is the single authority for cache paths/filenames.
pub struct FsRepoCacheStore {
    root: PathBuf,
}

impl FsRepoCacheStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn blob_path(&self, repo_url: &str) -> PathBuf {
        repo_cache_blob_path(&self.root, repo_url)
    }
}

pub fn repo_cache_key(repo_url: &str) -> String {
    fleet_domain::hash::sha1_hex(repo_url.as_bytes())
}

pub fn repo_cache_blob_path(cache_root: &Path, repo_url: &str) -> PathBuf {
    cache_root.join(format!("{}.json", repo_cache_key(repo_url)))
}

pub fn repo_icon_cache_path(cache_root: &Path, repo_url: &str) -> PathBuf {
    cache_root.join(format!("{}.icon.png", repo_cache_key(repo_url)))
}

pub fn load_cached_repo_blocking(
    cache_root: &Path,
    repo_url: &str,
) -> Result<Option<RepoCacheBlob>> {
    let path = repo_cache_blob_path(cache_root, repo_url);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(anyhow::Error::new(err))
                .with_context(|| format!("read cache file {}", path.display()));
        }
    };
    let cache = serde_json::from_slice(&bytes).context("parse cache json")?;
    Ok(Some(cache))
}

#[async_trait]
impl RepoCacheStore for FsRepoCacheStore {
    async fn load_repo_cache(&self, repo_url: &str) -> Result<Option<RepoCacheBlob>> {
        let p = self.blob_path(repo_url);
        let bytes = match tokio::fs::read(&p).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("read cache file {}", p.display()))
            }
        };
        let b: RepoCacheBlob = tokio::task::spawn_blocking(move || {
            serde_json::from_slice(&bytes).context("parse cache json")
        })
        .await
        .context("parse cache json task join")??;
        Ok(Some(b))
    }

    async fn save_repo_cache(&self, repo_url: &str, blob: &RepoCacheBlob) -> Result<()> {
        tokio::fs::create_dir_all(&self.root)
            .await
            .with_context(|| format!("create cache dir {}", self.root.display()))?;
        let p = self.blob_path(repo_url);
        let s = serde_json::to_vec(&blob).context("serialize cache blob")?;
        write_bytes_atomically(p, s).await?;
        Ok(())
    }

    fn cache_root_path(&self) -> Option<&Path> {
        Some(&self.root)
    }
}

async fn write_bytes_atomically(path: PathBuf, bytes: Vec<u8>) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let mut file = AtomicWriteFile::options()
            .open(&path)
            .with_context(|| format!("open atomic writer {}", path.display()))?;
        file.write_all(&bytes)
            .with_context(|| format!("write atomic file {}", path.display()))?;
        file.commit()
            .with_context(|| format!("commit atomic file {}", path.display()))?;
        Ok(())
    })
    .await
    .context("atomic file write task join")?
}

fn mod_srf_url(repo_json_url: &str, mod_name: &str) -> Result<String> {
    let base = url::Url::parse(repo_json_url).context("parse repo url")?;
    let rel = format!("{mod_name}/mod.srf");
    let srf = base.join(&rel).context("join mod.srf url")?;
    debug!(
        repo_url = repo_json_url,
        mod_name,
        mod_rel = rel.as_str(),
        mod_url = srf.as_str(),
        "resolved mod.srf URL"
    );
    Ok(srf.to_string())
}

#[derive(Debug)]
pub struct PendingRepo {
    cache: RepoCacheBlob,
    changed: bool,
}

impl PendingRepo {
    pub fn cache(&self) -> &RepoCacheBlob {
        &self.cache
    }

    /// Publish repository metadata only once its files and inventory are ready.
    pub async fn commit(self, store: &dyn RepoCacheStore) -> Result<RepoCacheBlob> {
        if self.changed {
            store
                .save_repo_cache(&self.cache.repo_url, &self.cache)
                .await
                .context("save installed repository")?;
        }
        Ok(self.cache)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoFreshness {
    Unknown,
    UpToDate,
    UpdateAvailable,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoProbeResult {
    pub local_revision: Option<String>,
    pub remote_revision: Option<String>,
    pub freshness: RepoFreshness,
}

pub fn repo_blob_revision(cache: &RepoCacheBlob) -> Option<String> {
    if let Some(revision) = cache
        .repo_json_checksum
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(revision.to_string());
    }

    let checksum = cache.repo.checksum.trim();
    if !checksum.is_empty() {
        return Some(checksum.to_string());
    }

    None
}

pub fn enabled_mods(
    repo: &swifty_artifacts::RepoSpec,
) -> impl Iterator<Item = &swifty_artifacts::RepoMod> {
    repo.required_mods
        .iter()
        .chain(&repo.optional_mods)
        .filter(|m| m.enabled)
}

pub fn collect_enabled_mod_names(repo: &swifty_artifacts::RepoSpec) -> Vec<String> {
    let mut names: Vec<String> = enabled_mods(repo).map(|m| m.mod_name.clone()).collect();
    names.sort();
    names
}

pub async fn fetch_repo_metadata(
    repo_url: &str,
    store: &dyn RepoCacheStore,
    downloads: &DownloadService,
) -> Result<PendingRepo> {
    debug!(repo_url, "swifty sync start");

    let cache_opt = match store.load_repo_cache(repo_url).await {
        Ok(cache) => cache,
        Err(error) if error.downcast_ref::<serde_json::Error>().is_some() => {
            debug!(repo_url, %error, "ignoring invalid cached repository and its HTTP validators");
            None
        }
        Err(error) => return Err(error),
    };
    let repo_headers =
        build_conditional_headers(cache_opt.as_ref().and_then(|c| c.repo_http.as_ref()));
    let repo_id = repo_manifest_id(repo_url);
    let repo_fetch = downloads
        .download_one(repo_id.as_str(), repo_url, repo_headers)
        .await
        .with_context(|| format!("download repo manifest {repo_url}"))?;

    // Step B: fetch repo.json via conditional GET
    let (mut cache, remote_repo, mut cache_dirty) = match (cache_opt, repo_fetch) {
        (Some(cache), DownloadResult::NotModified) => {
            debug!(repo_url, "repo.json not modified; using cache");
            let repo = cache.repo.clone();
            (cache, repo, false)
        }
        (Some(mut cache), DownloadResult::Downloaded(outcome)) => {
            let bytes = outcome.bytes;
            let etag = outcome.etag;
            let last_modified = outcome.last_modified;
            let repo = swifty_artifacts::read_repo_json(&bytes).context("parse repo.json")?;
            let remote_checksum = fleet_domain::hash::sha1_hex(&bytes);
            let prior_checksum = cache.repo_json_checksum.clone();
            let mut cache_dirty = false;

            if prior_checksum.as_deref() != Some(remote_checksum.as_str()) {
                cache.repo_json_checksum = Some(remote_checksum);
                cache_dirty = true;
            }

            let repo_http = HttpCacheHints {
                etag,
                last_modified,
            };
            if cache.repo_http.as_ref() != Some(&repo_http) {
                cache.repo_http = Some(repo_http);
                cache_dirty = true;
            }

            (cache, repo, cache_dirty)
        }
        (None, DownloadResult::NotModified) => {
            anyhow::bail!("received 304 for repo.json but no cache exists");
        }
        (None, DownloadResult::Downloaded(outcome)) => {
            let bytes = outcome.bytes;
            let etag = outcome.etag;
            let last_modified = outcome.last_modified;
            let repo = swifty_artifacts::read_repo_json(&bytes).context("parse repo.json")?;

            let cache = RepoCacheBlob {
                schema_version: 1,
                repo_url: repo_url.to_string(),
                repo: repo.clone(),
                mods: BTreeMap::new(),
                repo_http: Some(HttpCacheHints {
                    etag,
                    last_modified,
                }),
                icon_image_checksum: None,
                repo_json_checksum: Some(fleet_domain::hash::sha1_hex(&bytes)),
            };

            (cache, repo, true)
        }
    };

    if let Some(cache_root) = store.cache_root_path() {
        cache_dirty |=
            sync_repo_icon(repo_url, &remote_repo, &mut cache, cache_root, downloads).await;
    }

    // Step C: build remote mod checksum view
    let remote_mods: BTreeMap<_, _> = enabled_mods(&remote_repo)
        .map(|m| (m.mod_name.to_ascii_lowercase(), m))
        .collect();
    debug!(
        repo_url,
        required = remote_repo.required_mods.len(),
        optional = remote_repo.optional_mods.len(),
        total = remote_mods.len(),
        "swifty repo mod counts"
    );

    // Step D: plan which mods to fetch
    let mut mods_to_fetch: Vec<String> = Vec::new();
    for (k, desired) in &remote_mods {
        if !cache.mods.get(k).is_some_and(|existing| {
            existing.checksum == desired.checksum
                && validate_mod_manifest(k, desired.checksum, &existing.manifest)
                    .inspect_err(
                        |error| debug!(mod_name = k, %error, "ignoring invalid cached mod"),
                    )
                    .is_ok()
        }) {
            mods_to_fetch.push(k.clone());
        }
    }

    // Optionally prune cached mods not in remote anymore
    let stale_keys: Vec<String> = cache
        .mods
        .keys()
        .filter(|k| !remote_mods.contains_key(*k))
        .cloned()
        .collect();
    if !stale_keys.is_empty() {
        cache_dirty = true;
    }
    for k in stale_keys {
        cache.mods.remove(&k);
    }

    debug!(
        repo_url,
        fetch_count = mods_to_fetch.len(),
        "swifty repo mod fetch plan"
    );

    // Step E: download needed mods concurrently (bounded by DownloadServiceConfig.parallel_requests)
    if !mods_to_fetch.is_empty() {
        cache_dirty = true;
        let mut specs = Vec::with_capacity(mods_to_fetch.len());
        for k in &mods_to_fetch {
            let name = &remote_mods[k].mod_name;
            let url = mod_srf_url(repo_url, name)
                .with_context(|| format!("resolve URL for mod {name}"))?;

            specs.push(DownloadSpec {
                id: format!("mod:{k}"),
                url,
            });
        }

        let mut outcomes = std::pin::pin!(downloads.download_many(specs));
        let mut parsers = tokio::task::JoinSet::new();
        let mut downloads_finished = false;
        let max_pending_parses = downloads.parallel_requests();

        while !downloads_finished || !parsers.is_empty() {
            tokio::select! {
                outcome = outcomes.next(), if !downloads_finished && parsers.len() < max_pending_parses => {
                    match outcome {
                        Some(outcome) => {
                            let out = outcome.context("download mod.srf batch")?;
                            let expected_name = out
                                .id
                                .strip_prefix("mod:")
                                .context("unexpected mod.srf download identifier")?
                                .to_string();
                            let checksum = remote_mods.get(&expected_name).context("missing expected mod")?.checksum;
                            parsers.spawn_blocking(move || {
                                let parsed = swifty_artifacts::read_mod_srf(&out.bytes)
                                    .with_context(|| format!("parse mod.srf {expected_name}"))?;
                                validate_mod_manifest(&expected_name, checksum, &parsed)?;
                                debug!(
                                    mod_name = parsed.name.as_str(),
                                    mod_checksum = ?checksum,
                                    bytes = out.bytes.len(),
                                    "parsed mod.srf"
                                );
                                Ok::<_, anyhow::Error>((expected_name, CachedModSrf { checksum, manifest: parsed }))
                            });
                        }
                        None => downloads_finished = true,
                    }
                }
                parsed = parsers.join_next(), if !parsers.is_empty() => {
                    let (name, cached) = parsed
                        .expect("parser task exists")
                        .context("join mod.srf parser")??;
                    cache.mods.insert(name, cached);
                }
            }
        }
    }

    cache.repo = remote_repo;
    Ok(PendingRepo {
        cache,
        changed: cache_dirty,
    })
}

pub fn validate_mod_manifest(
    expected_name: &str,
    expected_checksum: swifty_artifacts::Md5Digest,
    manifest: &swifty_artifacts::SrfMod,
) -> Result<()> {
    anyhow::ensure!(
        manifest.name.eq_ignore_ascii_case(expected_name),
        "mod.srf name {} does not match requested mod {expected_name}",
        manifest.name,
    );
    anyhow::ensure!(
        manifest.checksum == expected_checksum,
        "checksum mismatch for mod {expected_name}"
    );
    for file in &manifest.files {
        validate_file(manifest, file)?;
    }
    Ok(())
}

fn validate_file(
    manifest: &swifty_artifacts::SrfMod,
    file: &swifty_artifacts::SrfFile,
) -> Result<()> {
    let name = &manifest.name;
    let path = &file.path;
    if file.length > 0 {
        swifty_artifacts::validate_parts_swifty_strict(path, file.length, &file.parts)
            .with_context(|| format!("invalid swifty parts: mod={name} path={path}"))?;
        let derived = swifty_artifacts::file_md5_from_parts(&file.parts);
        anyhow::ensure!(
            derived == file.checksum,
            "invalid swifty file checksum: mod={name} path={path} expected={} derived={}",
            file.checksum.to_hex_upper(),
            derived.to_hex_upper(),
        );
    } else {
        anyhow::ensure!(
            !file.parts.iter().any(|part| part.length > 0),
            "invalid swifty parts for empty file: mod={name} path={path}"
        );
    }
    Ok(())
}

pub async fn probe_repo_freshness(
    repo_url: &str,
    store: &dyn RepoCacheStore,
    downloads: &DownloadService,
) -> Result<RepoProbeResult> {
    let cache_opt = store.load_repo_cache(repo_url).await?;
    let local_revision = cache_opt.as_ref().and_then(repo_blob_revision);
    probe_from_revision(
        repo_url,
        local_revision,
        cache_opt
            .as_ref()
            .and_then(|cache| cache.repo_http.as_ref()),
        downloads,
    )
    .await
}

pub async fn probe_from_revision(
    repo_url: &str,
    local_revision: Option<String>,
    hints: Option<&HttpCacheHints>,
    downloads: &DownloadService,
) -> Result<RepoProbeResult> {
    let repo_headers = build_conditional_headers(hints);
    let repo_id = repo_manifest_id(repo_url);
    let repo_fetch = downloads
        .download_one(repo_id.as_str(), repo_url, repo_headers)
        .await;
    let (remote_revision, freshness) = match repo_fetch {
        Err(_) => (None, RepoFreshness::Error),
        Ok(DownloadResult::NotModified) => {
            if local_revision.is_none() {
                anyhow::bail!("received 304 for repo.json without an installed revision");
            }
            (local_revision.clone(), RepoFreshness::UpToDate)
        }
        Ok(DownloadResult::Downloaded(outcome)) => {
            let revision = fleet_domain::hash::sha1_hex(&outcome.bytes);
            match local_revision.as_deref() {
                Some(local) if local == revision => (Some(revision), RepoFreshness::UpToDate),
                _ if swifty_artifacts::read_repo_json(&outcome.bytes).is_err() => {
                    (None, RepoFreshness::Error)
                }
                Some(_) => (Some(revision), RepoFreshness::UpdateAvailable),
                None => (Some(revision), RepoFreshness::Unknown),
            }
        }
    };
    Ok(RepoProbeResult {
        local_revision,
        remote_revision,
        freshness,
    })
}

async fn sync_repo_icon(
    repo_url: &str,
    repo: &swifty_artifacts::RepoSpec,
    cache: &mut RepoCacheBlob,
    cache_root: &Path,
    downloads: &DownloadService,
) -> bool {
    let Ok(base_url) = url::Url::parse(repo_url).and_then(|u| u.join("./")) else {
        return false;
    };
    let Some(path) = repo
        .icon_image_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return false;
    };
    let Ok(url) = base_url.join(path) else {
        return false;
    };
    let dest_path = repo_icon_cache_path(cache_root, repo_url);
    if !should_download_asset(
        repo.icon_image_checksum.as_deref(),
        cache.icon_image_checksum.as_deref(),
        &dest_path,
    ) {
        return false;
    }
    let Some(file_name) = dest_path.file_name().map(PathBuf::from) else {
        return false;
    };
    if let Err(error) = downloads
        .download_one_to_file("repo-asset:icon", url.as_str(), cache_root, &file_name)
        .await
    {
        debug!(url = url.as_str(), error = %error, "failed to download swifty repo icon");
        return false;
    }
    let Some(checksum) = repo.icon_image_checksum.as_deref() else {
        return false;
    };
    if cache.icon_image_checksum.as_deref() == Some(checksum) {
        return false;
    }
    cache.icon_image_checksum = Some(checksum.to_string());
    true
}

fn should_download_asset(
    repo_checksum: Option<&str>,
    cached_checksum: Option<&str>,
    dest_path: &Path,
) -> bool {
    if !dest_path.exists() {
        return true;
    }
    match (repo_checksum, cached_checksum) {
        (Some(repo), Some(cached)) => repo != cached,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

fn repo_manifest_id(repo_url: &str) -> String {
    let Ok(u) = url::Url::parse(repo_url) else {
        return "swifty.repo".to_string();
    };

    let Some(seg) = u
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
    else {
        return "swifty.repo".to_string();
    };

    seg.to_string()
}

fn build_conditional_headers(hints: Option<&HttpCacheHints>) -> Option<HeaderMap> {
    let hints = hints?;
    let mut cond = HeaderMap::new();
    for (name, value) in [
        (IF_NONE_MATCH, &hints.etag),
        (IF_MODIFIED_SINCE, &hints.last_modified),
    ] {
        if let Some(value) = value {
            let Ok(header) = HeaderValue::from_str(value) else {
                debug!(%name, "ignoring invalid cached HTTP validators");
                return None;
            };
            cond.insert(name, header);
        }
    }
    (!cond.is_empty()).then_some(cond)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use async_trait::async_trait;
    use axum::extract::State;
    use axum::http::header::{CONTENT_TYPE, ETAG, IF_NONE_MATCH, LAST_MODIFIED};
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::response::Response;
    use axum::routing::get;
    use axum::Router;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    const LAST_MODIFIED_VALUE: &str = "Fri, 23 Jan 2026 22:12:11 GMT";

    #[derive(Clone, Default)]
    struct MockStore {
        inner: Arc<Mutex<MockStoreState>>,
    }

    #[derive(Default)]
    struct MockStoreState {
        cache: Option<RepoCacheBlob>,
        save_calls: usize,
    }

    impl MockStore {
        fn with_cache(cache: RepoCacheBlob) -> Self {
            Self {
                inner: Arc::new(Mutex::new(MockStoreState {
                    cache: Some(cache),
                    save_calls: 0,
                })),
            }
        }

        fn empty() -> Self {
            Self {
                inner: Arc::new(Mutex::new(MockStoreState::default())),
            }
        }

        fn save_calls(&self) -> usize {
            self.inner.lock().expect("lock store").save_calls
        }
    }

    #[async_trait]
    impl RepoCacheStore for MockStore {
        async fn load_repo_cache(&self, _repo_url: &str) -> Result<Option<RepoCacheBlob>> {
            Ok(self.inner.lock().expect("lock store").cache.clone())
        }

        async fn save_repo_cache(&self, _repo_url: &str, blob: &RepoCacheBlob) -> Result<()> {
            let mut state = self.inner.lock().expect("lock store");
            state.cache = Some(blob.clone());
            state.save_calls += 1;
            Ok(())
        }
    }

    #[derive(Clone)]
    struct RepoServerState {
        body: Arc<String>,
        etag: String,
        conditional_304: bool,
    }

    fn md5(hex: &str) -> swifty_artifacts::Md5Digest {
        swifty_artifacts::Md5Digest::parse_hex(hex).expect("valid md5")
    }

    fn empty_repo_spec(repo_checksum: &str) -> swifty_artifacts::RepoSpec {
        swifty_artifacts::RepoSpec {
            repo_name: "test-pack".to_string(),
            checksum: repo_checksum.to_string(),
            required_mods: vec![],
            optional_mods: vec![],
            icon_image_path: None,
            icon_image_checksum: None,
            repo_image_path: None,
            repo_image_checksum: None,
            required_dlcs: vec![],
            client_parameters: String::new(),
            repo_basic_authentication: None,
            version: String::new(),
            servers: vec![],
        }
    }

    fn repo_with_required_mod(
        repo_checksum: &str,
        mod_name: &str,
        mod_checksum: &str,
    ) -> swifty_artifacts::RepoSpec {
        swifty_artifacts::RepoSpec {
            repo_name: "test-pack".to_string(),
            checksum: repo_checksum.to_string(),
            required_mods: vec![swifty_artifacts::RepoMod {
                mod_name: mod_name.to_string(),
                checksum: md5(mod_checksum),
                enabled: true,
            }],
            optional_mods: vec![],
            icon_image_path: None,
            icon_image_checksum: None,
            repo_image_path: None,
            repo_image_checksum: None,
            required_dlcs: vec![],
            client_parameters: String::new(),
            repo_basic_authentication: None,
            version: String::new(),
            servers: vec![],
        }
    }

    fn empty_mod_manifest(mod_name: &str, mod_checksum: &str) -> swifty_artifacts::SrfMod {
        swifty_artifacts::SrfMod {
            name: mod_name.to_string(),
            checksum: md5(mod_checksum),
            files: vec![],
        }
    }

    fn make_cache_blob(
        repo_url: &str,
        repo: swifty_artifacts::RepoSpec,
        repo_json_checksum: Option<String>,
        etag: Option<&str>,
        mods: BTreeMap<String, CachedModSrf>,
    ) -> RepoCacheBlob {
        RepoCacheBlob {
            schema_version: 1,
            repo_url: repo_url.to_string(),
            repo,
            mods,
            repo_http: etag.map(|value| HttpCacheHints {
                etag: Some(value.to_string()),
                last_modified: Some(LAST_MODIFIED_VALUE.to_string()),
            }),
            icon_image_checksum: None,
            repo_json_checksum,
        }
    }

    async fn repo_json_handler(
        State(state): State<RepoServerState>,
        headers: HeaderMap,
    ) -> Response {
        let conditional_match = headers
            .get(IF_NONE_MATCH)
            .and_then(|h| h.to_str().ok())
            .is_some_and(|value| value == state.etag.as_str());

        if state.conditional_304 && conditional_match {
            return response_with_headers(StatusCode::NOT_MODIFIED, String::new(), &state.etag);
        }

        response_with_headers(StatusCode::OK, state.body.as_str().to_string(), &state.etag)
    }

    fn response_with_headers(status: StatusCode, body: String, etag: &str) -> Response {
        let mut response = Response::new(axum::body::Body::from(body));
        *response.status_mut() = status;
        let headers = response.headers_mut();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if !etag.is_empty() {
            headers.insert(ETAG, HeaderValue::from_str(etag).expect("valid etag"));
            headers.insert(LAST_MODIFIED, HeaderValue::from_static(LAST_MODIFIED_VALUE));
        }
        response
    }

    async fn spawn_repo_server(
        repo: &swifty_artifacts::RepoSpec,
        etag: &str,
        conditional_304: bool,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let body = serde_json::to_string(repo).expect("serialize repo");
        spawn_repo_body(body, etag, conditional_304).await
    }

    async fn spawn_repo_body(
        body: String,
        etag: &str,
        conditional_304: bool,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let state = RepoServerState {
            body: Arc::new(body),
            etag: etag.to_string(),
            conditional_304,
        };
        let app = Router::new()
            .route("/repo.json", get(repo_json_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        (format!("http://{addr}/repo.json"), task)
    }

    async fn sync_repo_metadata(
        repo_url: &str,
        store: &dyn RepoCacheStore,
        downloads: &DownloadService,
    ) -> Result<RepoCacheBlob> {
        fetch_repo_metadata(repo_url, store, downloads)
            .await?
            .commit(store)
            .await
    }

    #[tokio::test]
    async fn fresh_response_without_validators_discards_cached_http_hints() {
        let repo = empty_repo_spec("current");
        let (repo_url, server) = spawn_repo_server(&repo, "", false).await;
        let temp = tempfile::tempdir().unwrap();
        let store = FsRepoCacheStore::new(temp.path().to_path_buf());
        store
            .save_repo_cache(
                &repo_url,
                &make_cache_blob(&repo_url, repo, None, Some("old-etag"), BTreeMap::new()),
            )
            .await
            .unwrap();
        let downloads = DownloadService::new_default();
        // Repeating the request must not reintroduce validators from the old body.
        for _ in 0..2 {
            sync_repo_metadata(&repo_url, &store, &downloads)
                .await
                .unwrap();
            let cached = store.load_repo_cache(&repo_url).await.unwrap().unwrap();
            assert_eq!(
                cached.repo_http,
                Some(HttpCacheHints {
                    etag: None,
                    last_modified: None
                })
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn sync_repo_metadata_returns_up_to_date_and_skips_save_on_304() {
        let repo = empty_repo_spec("0000000000000000000000000000000000000000");
        let (repo_url, server) = spawn_repo_server(&repo, "\"etag-v1\"", true).await;
        let checksum = fleet_domain::hash::sha1_hex(
            serde_json::to_string(&repo).expect("serialize").as_bytes(),
        );
        let store = MockStore::with_cache(make_cache_blob(
            &repo_url,
            repo,
            Some(checksum.clone()),
            Some("\"etag-v1\""),
            BTreeMap::new(),
        ));

        let result = sync_repo_metadata(&repo_url, &store, &DownloadService::new_default())
            .await
            .expect("sync metadata");

        assert_eq!(
            repo_blob_revision(&result).as_deref(),
            Some(checksum.as_str())
        );
        assert_eq!(store.save_calls(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn sync_repo_metadata_returns_update_available_when_repo_checksum_changes() {
        let old_repo = empty_repo_spec("0000000000000000000000000000000000000000");
        let new_repo = empty_repo_spec("1111111111111111111111111111111111111111");
        let (repo_url, server) = spawn_repo_server(&new_repo, "\"etag-v2\"", false).await;
        let old_checksum = fleet_domain::hash::sha1_hex(
            serde_json::to_string(&old_repo)
                .expect("serialize old repo")
                .as_bytes(),
        );
        let store = MockStore::with_cache(make_cache_blob(
            &repo_url,
            old_repo,
            Some(old_checksum),
            None,
            BTreeMap::new(),
        ));

        let pending = fetch_repo_metadata(&repo_url, &store, &DownloadService::new_default())
            .await
            .expect("sync metadata");

        assert_eq!(pending.cache().repo.checksum, new_repo.checksum);
        assert_eq!(store.save_calls(), 0);
        assert_ne!(
            store
                .load_repo_cache(&repo_url)
                .await
                .unwrap()
                .unwrap()
                .repo
                .checksum,
            new_repo.checksum
        );
        let result = pending.commit(&store).await.unwrap();
        assert_eq!(result.repo.checksum, new_repo.checksum);
        assert_eq!(store.save_calls(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn sync_repo_metadata_returns_unknown_without_prior_repo_checksum() {
        let repo = empty_repo_spec("0000000000000000000000000000000000000000");
        let (repo_url, server) = spawn_repo_server(&repo, "\"etag-v1\"", false).await;
        let store = MockStore::with_cache(make_cache_blob(
            &repo_url,
            repo.clone(),
            None,
            None,
            BTreeMap::new(),
        ));

        let result = sync_repo_metadata(&repo_url, &store, &DownloadService::new_default())
            .await
            .expect("sync metadata");

        assert_eq!(result.repo.checksum, repo.checksum);
        assert_eq!(store.save_calls(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn sync_repo_metadata_reuses_cached_mods_when_checksums_match() {
        let mod_name = "ace";
        let mod_checksum = "00000000000000000000000000000000";
        let repo = repo_with_required_mod(
            "0000000000000000000000000000000000000000",
            mod_name,
            mod_checksum,
        );
        let (repo_url, server) = spawn_repo_server(&repo, "\"etag-v1\"", true).await;
        let checksum = fleet_domain::hash::sha1_hex(
            serde_json::to_string(&repo).expect("serialize").as_bytes(),
        );
        let cache_mod = CachedModSrf {
            checksum: md5(mod_checksum),
            manifest: empty_mod_manifest(mod_name, mod_checksum),
        };
        let store = MockStore::with_cache(make_cache_blob(
            &repo_url,
            repo,
            Some(checksum),
            Some("\"etag-v1\""),
            BTreeMap::from([(mod_name.to_string(), cache_mod)]),
        ));

        let result = sync_repo_metadata(&repo_url, &store, &DownloadService::new_default())
            .await
            .expect("sync metadata");

        assert!(result.mods.contains_key(mod_name));
        assert_eq!(store.save_calls(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn sync_repo_metadata_returns_unknown_for_initial_cache_creation() {
        let repo = empty_repo_spec("0000000000000000000000000000000000000000");
        let (repo_url, server) = spawn_repo_server(&repo, "\"etag-v1\"", false).await;
        let store = MockStore::empty();

        let result = sync_repo_metadata(&repo_url, &store, &DownloadService::new_default())
            .await
            .expect("sync metadata");

        assert_eq!(result.repo.checksum, repo.checksum);
        assert_eq!(store.save_calls(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn refetches_truncated_repository_cache_without_validators() {
        let repo = empty_repo_spec("installed");
        let body = serde_json::to_string(&repo).unwrap();
        let app = Router::new().route(
            "/repo.json",
            get(move |headers: HeaderMap| async move {
                assert!(!headers.contains_key(IF_NONE_MATCH));
                assert!(!headers.contains_key(IF_MODIFIED_SINCE));
                response_with_headers(StatusCode::OK, body, "\"fixed\"")
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/repo.json", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temporary = tempfile::tempdir().unwrap();
        let store = FsRepoCacheStore::new(temporary.path());
        let path = repo_cache_blob_path(temporary.path(), &url);
        std::fs::write(&path, br#"{"repo_http":{"etag":"stale"}"#).unwrap();
        let unrelated = repo_cache_blob_path(temporary.path(), "https://example.com/repo.json");
        std::fs::write(&unrelated, b"other repository").unwrap();
        let mut installed = sync_repo_metadata(&url, &store, &DownloadService::new_default())
            .await
            .unwrap();
        assert_eq!(installed.repo.checksum, repo.checksum);
        assert_eq!(
            installed.repo_http.as_ref().unwrap().etag.as_deref(),
            Some("\"fixed\"")
        );
        assert_eq!(std::fs::read(unrelated).unwrap(), b"other repository");
        installed.repo_http.as_mut().unwrap().etag = Some("bad\nvalidator".into());
        store.save_repo_cache(&url, &installed).await.unwrap();
        sync_repo_metadata(&url, &store, &DownloadService::new_default())
            .await
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn refetches_only_the_invalid_mod_even_when_its_declared_checksum_is_unchanged() {
        let checksum = "11111111111111111111111111111111";
        let mut repo = repo_with_required_mod("installed", "Fix", checksum);
        repo.required_mods.push(swifty_artifacts::RepoMod {
            mod_name: "other".into(),
            checksum: md5(checksum),
            enabled: true,
        });
        let (digest, parts) = swifty_artifacts::swifty_file_info_from_bytes("file.txt", b"bytes");
        let mut broken = empty_mod_manifest("Fix", checksum);
        broken.files.push(swifty_artifacts::SrfFile {
            path: "file.txt".into(),
            length: 5,
            checksum: md5(checksum),
            r#type: None,
            parts,
        });
        let body = Arc::new(Mutex::new(serde_json::to_string(&broken).unwrap()));
        let app = Router::new()
            .route(
                "/Fix/mod.srf",
                get({
                    let body = body.clone();
                    move || async move { body.lock().unwrap().clone() }
                }),
            )
            .route("/repo.json", get(repo_json_handler))
            .with_state(RepoServerState {
                body: Arc::new(serde_json::to_string(&repo).unwrap()),
                etag: "\"unchanged\"".into(),
                conditional_304: true,
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/repo.json", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let prior = make_cache_blob(
            &url,
            repo.clone(),
            Some(manifest_revision(&repo)),
            Some("\"unchanged\""),
            BTreeMap::from([
                (
                    "fix".into(),
                    CachedModSrf {
                        checksum: md5(checksum),
                        manifest: broken.clone(),
                    },
                ),
                (
                    "other".into(),
                    CachedModSrf {
                        checksum: md5(checksum),
                        manifest: empty_mod_manifest("other", checksum),
                    },
                ),
            ]),
        );
        let store = MockStore::with_cache(prior);
        let downloads = DownloadService::new_default();
        assert!(fetch_repo_metadata(&url, &store, &downloads).await.is_err());
        assert_eq!(store.save_calls(), 0);
        broken.files[0].checksum = digest;
        *body.lock().unwrap() = serde_json::to_string(&broken).unwrap();
        let installed = sync_repo_metadata(&url, &store, &downloads).await.unwrap();
        assert_eq!(store.save_calls(), 1);
        assert_eq!(installed.mods["fix"].manifest.files[0].checksum, digest);
        assert!(installed.mods.contains_key("other"));
        server.abort();
    }

    #[tokio::test]
    async fn failed_mod_download_does_not_publish_partial_cache() {
        let repo = repo_with_required_mod(
            "0000000000000000000000000000000000000000",
            "ace",
            "00000000000000000000000000000000",
        );
        let (repo_url, server) = spawn_repo_server(&repo, "\"etag-v1\"", false).await;
        let store = MockStore::empty();

        let result = sync_repo_metadata(&repo_url, &store, &DownloadService::new_default()).await;

        assert!(result.is_err());
        assert_eq!(store.save_calls(), 0);
        server.abort();
    }

    fn manifest_revision(repo: &swifty_artifacts::RepoSpec) -> String {
        fleet_domain::hash::sha1_hex(&serde_json::to_vec(repo).unwrap())
    }

    #[tokio::test]
    async fn probe_repo_freshness_is_read_only_for_not_modified_repo() {
        let repo = empty_repo_spec("0000000000000000000000000000000000000000");
        let (repo_url, server) = spawn_repo_server(&repo, "\"etag-v1\"", true).await;
        let checksum = manifest_revision(&repo);
        let store = MockStore::with_cache(make_cache_blob(
            &repo_url,
            repo,
            Some(checksum.clone()),
            Some("\"etag-v1\""),
            BTreeMap::new(),
        ));

        let result = probe_repo_freshness(&repo_url, &store, &DownloadService::new_default())
            .await
            .expect("probe freshness");

        assert_eq!(result.local_revision.as_deref(), Some(checksum.as_str()));
        assert_eq!(result.remote_revision.as_deref(), Some(checksum.as_str()));
        assert_eq!(result.freshness, RepoFreshness::UpToDate);
        assert_eq!(store.save_calls(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn probe_repo_freshness_rejects_invalid_200_without_publishing_a_revision() {
        let downloads = DownloadService::new_default();
        for body in ["<html>Sign in</html>", r#"{"error":"unavailable"}"#] {
            let (repo_url, server) = spawn_repo_body(body.to_string(), "", false).await;
            let cached = empty_repo_spec("previous");
            let revision = manifest_revision(&cached);
            let store = MockStore::with_cache(make_cache_blob(
                &repo_url,
                cached,
                Some(revision.clone()),
                None,
                BTreeMap::new(),
            ));
            for (store, local_revision) in [(store, Some(revision)), (MockStore::empty(), None)] {
                let result = probe_repo_freshness(&repo_url, &store, &downloads)
                    .await
                    .unwrap();
                assert_eq!(result.freshness, RepoFreshness::Error);
                assert_eq!(result.local_revision, local_revision);
                assert_eq!(result.remote_revision, None);
                assert_eq!(store.save_calls(), 0);
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn probe_repo_freshness_detects_update_without_writing_cache() {
        let old_repo = empty_repo_spec("0000000000000000000000000000000000000000");
        let new_repo = repo_with_required_mod(
            "1111111111111111111111111111111111111111",
            "ace",
            "11111111111111111111111111111111",
        );
        let (repo_url, server) = spawn_repo_server(&new_repo, "\"etag-v2\"", false).await;
        let downloads = DownloadService::new_default();
        let remote_revision = manifest_revision(&new_repo);
        for (cached, freshness) in [
            (Some(old_repo), RepoFreshness::UpdateAvailable),
            (Some(new_repo), RepoFreshness::UpToDate),
            (None, RepoFreshness::Unknown),
        ] {
            let local_revision = cached.as_ref().map(manifest_revision);
            let store = match cached {
                Some(repo) => MockStore::with_cache(make_cache_blob(
                    &repo_url,
                    repo,
                    local_revision.clone(),
                    None,
                    BTreeMap::new(),
                )),
                None => MockStore::empty(),
            };
            let result = probe_repo_freshness(&repo_url, &store, &downloads)
                .await
                .unwrap();
            assert_eq!(result.local_revision, local_revision);
            assert_eq!(result.remote_revision.as_ref(), Some(&remote_revision));
            assert_eq!(result.freshness, freshness);
            assert_eq!(store.save_calls(), 0);
        }
        server.abort();
    }
}
