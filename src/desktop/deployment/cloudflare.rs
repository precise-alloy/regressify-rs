use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use futures::{StreamExt, TryStreamExt, stream};
use reqwest::{
    Client, RequestBuilder, Response, Url,
    header::{AUTHORIZATION, HeaderValue},
    multipart,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use super::optimization::{self, PreparedReport};

const MAX_FILES: usize = 100_000;
const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_BUCKET_BYTES: u64 = 50 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 32 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const UPLOAD_MEMORY_BYTES: usize = 50 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct CloudflareTarget {
    pub account_id: String,
    pub worker_name: String,
    pub workers_dev: Option<bool>,
    pub html_handling: String,
    pub not_found_handling: String,
    pub compatibility_date: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

impl Default for CloudflareTarget {
    fn default() -> Self {
        Self {
            account_id: String::new(),
            worker_name: String::new(),
            workers_dev: Some(true),
            html_handling: "auto-trailing-slash".into(),
            not_found_handling: "none".into(),
            compatibility_date: "2026-09-25".into(),
            exclude: Vec::new(),
        }
    }
}

impl CloudflareTarget {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.account_id.len() == 32
                && self.account_id.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Enter a valid Cloudflare Account ID (32 hexadecimal characters)"
        );
        validate_worker_name(&self.worker_name)?;
        if self.workers_dev == Some(true) {
            validate_public_worker_name(&self.worker_name)?;
        }
        ensure!(
            [
                "auto-trailing-slash",
                "force-trailing-slash",
                "drop-trailing-slash",
                "none"
            ]
            .contains(&self.html_handling.as_str()),
            "Invalid Cloudflare HTML handling setting"
        );
        ensure!(
            ["none", "404-page", "single-page-application"]
                .contains(&self.not_found_handling.as_str()),
            "Invalid Cloudflare not-found handling setting"
        );
        ensure!(
            self.compatibility_date.len() == 10
                && chrono::NaiveDate::parse_from_str(&self.compatibility_date, "%Y-%m-%d").is_ok(),
            "Cloudflare compatibility date must be a valid YYYY-MM-DD date"
        );
        for pattern in &self.exclude {
            compile_exclusion(pattern)?;
        }
        Ok(())
    }
}

fn validate_worker_name(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 63
            && !value.starts_with('-')
            && value.bytes().all(|byte| byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'_' | b'-')),
        "Worker name must contain 1-63 lowercase letters, digits, underscores, or hyphens and cannot start with a hyphen"
    );
    Ok(())
}

fn validate_public_worker_name(value: &str) -> Result<()> {
    validate_worker_name(value)?;
    ensure!(
        !value.ends_with('-'),
        "Worker names ending in a hyphen cannot use workers.dev; rename the Worker or disable its public route"
    );
    Ok(())
}

fn validate_dns_label(value: &str, label: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 63
            && !value.starts_with('-')
            && !value.ends_with('-')
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "Cloudflare {label} must contain 1-63 letters, digits, or hyphens and cannot start or end with a hyphen"
    );
    Ok(())
}

pub(super) fn validate_token(token: &str) -> Result<()> {
    ensure!(
        !token.is_empty()
            && token.len() <= 1024
            && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "Enter a valid Cloudflare API token"
    );
    Ok(())
}

pub struct CloudflareClient {
    client: Client,
    endpoint: Url,
    authorization: HeaderValue,
    backoff: Duration,
    read_timeout: Duration,
    deadline: Duration,
    verify_interval: Duration,
    verify_attempts: usize,
    /// Image optimization results this client's deployments share with each other and with
    /// later deployments, so the same images are not recompressed or reduced again.
    optimization_cache: std::sync::Arc<optimization::OptimizationCache>,
    #[cfg(test)]
    verification_url: Option<Url>,
    /// A smaller storage budget, so tests can exceed it with small sites.
    #[cfg(test)]
    content_budget: Option<u64>,
}

#[derive(Deserialize)]
struct ApiEnvelope<Value> {
    success: bool,
    result: Option<Value>,
    errors: Option<Vec<ApiError>>,
}

#[derive(Deserialize)]
struct ApiError {
    code: u64,
    #[serde(default)]
    message: String,
    /// Nested causes, kept as unparsed text: `serde_json::Value` rejects nesting past 128 levels,
    /// which would otherwise discard the whole envelope and the confirmed top-level rejection.
    #[serde(default)]
    error_chain: Option<Box<serde_json::value::RawValue>>,
}

impl ApiError {
    /// Best-effort nested causes. An unexpected shape drops only the part that cannot be read.
    fn causes(&self) -> Vec<(Option<u64>, String)> {
        let Some(chain) = &self.error_chain else {
            return Vec::new();
        };
        let Ok(items) = serde_json::from_str::<Vec<Box<serde_json::value::RawValue>>>(chain.get())
        else {
            return Vec::new();
        };
        items
            .iter()
            .take(4)
            .map(|item| {
                let cause = serde_json::from_str::<serde_json::Value>(item.get())
                    .unwrap_or(serde_json::Value::Null);
                (
                    cause["code"].as_u64(),
                    cause["message"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }
}

#[derive(Deserialize)]
struct AccountSubdomain {
    subdomain: String,
}

#[derive(Deserialize)]
struct WorkerDetails {
    name: String,
    subdomain: WorkerSubdomain,
}

#[derive(Deserialize)]
struct WorkerSubdomain {
    url: Option<String>,
}

impl WorkerDetails {
    fn public_url(&self, worker: &str) -> Result<Url> {
        ensure!(
            self.name == worker,
            "Cloudflare returned a different Worker"
        );
        let url = self.subdomain.url.as_deref().context(
            "Cloudflare returned no workers.dev URL; check the account subdomain in Cloudflare",
        )?;
        // Extract only the account label. Never fetch an arbitrary URL from Worker metadata.
        let label = url
            .strip_suffix('/')
            .unwrap_or(url)
            .strip_prefix(&format!("https://{worker}."))
            .and_then(|host| host.strip_suffix(".workers.dev"))
            .context("Cloudflare returned an invalid workers.dev URL for the selected Worker")?;
        worker_url(worker, label)
    }
}

#[derive(Deserialize, Serialize)]
struct WorkerRoute {
    enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previews_enabled: Option<bool>,
}

#[derive(Deserialize)]
struct UploadSession {
    jwt: String,
    buckets: Vec<Vec<String>>,
}

#[derive(Deserialize)]
struct UploadResult {
    jwt: Option<String>,
}

#[derive(Deserialize)]
struct PublishedWorker {
    id: String,
    has_assets: bool,
}

#[derive(Debug)]
struct ApiFailure {
    message: String,
    retryable: bool,
    retry_after: Option<Duration>,
    not_found: bool,
    authentication_error: bool,
    rejected: bool,
}

impl std::fmt::Display for ApiFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ApiFailure {}

impl ApiFailure {
    fn new(message: impl Into<String>, retryable: bool) -> Self {
        Self {
            message: message.into(),
            retryable,
            retry_after: None,
            not_found: false,
            authentication_error: false,
            rejected: false,
        }
    }
}

impl CloudflareClient {
    pub fn new(token: &str) -> Result<Self> {
        validate_token(token)?;
        Ok(Self {
            client: Client::builder()
                .user_agent(concat!("Regressify-Desktop/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::none())
                .https_only(!cfg!(test))
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(180))
                .build()?,
            endpoint: Url::parse("https://api.cloudflare.com/client/v4/")?,
            authorization: bearer(token)?,
            backoff: Duration::from_secs(1),
            read_timeout: Duration::from_secs(30),
            // Leave time before Cloudflare's one-hour upload/completion tokens expire.
            deadline: Duration::from_secs(55 * 60),
            verify_interval: Duration::from_secs(2),
            verify_attempts: 30,
            // Unit tests keep results in a temporary directory, not the user's cache.
            optimization_cache: std::sync::Arc::new(if cfg!(test) {
                optimization::OptimizationCache::default()
            } else {
                optimization::OptimizationCache::persistent()
            }),
            #[cfg(test)]
            verification_url: None,
            #[cfg(test)]
            content_budget: None,
        })
    }

    /// The total size deployments must fit. Cloudflare documents no limit on a Worker's assets,
    /// only per-file sizes and per-version file counts, and live deployments up to 10 GB were
    /// accepted (2026-11-13), so there is none: sites upload unoptimized and updates keep their
    /// other suites by hash at any size. The budgeted path, kept for a future limit, is
    /// exercised by tests through `content_budget`.
    fn content_budget(&self) -> Option<u64> {
        #[cfg(test)]
        if let Some(budget) = self.content_budget {
            return Some(budget);
        }
        None
    }

    async fn request<Value: DeserializeOwned>(
        &self,
        build: impl Fn() -> Result<RequestBuilder>,
        retry: bool,
    ) -> Result<Value> {
        self.request_protected(build, retry, &[]).await
    }

    async fn request_protected<Value: DeserializeOwned>(
        &self,
        build: impl Fn() -> Result<RequestBuilder>,
        retry: bool,
        secrets: &[&str],
    ) -> Result<Value> {
        let attempts = if retry { 6 } else { 1 };
        for attempt in 0..attempts {
            let endpoint = crate::diagnostics::record::SafeValue::Upload;
            super::diagnostics::request_started(
                super::DeploymentProvider::CloudflareWorkers,
                endpoint,
                attempt + 1,
            );
            let started = Instant::now();
            let request = build()?
                .build()
                .map_err(|_| anyhow!("Cannot construct Cloudflare request"))?;
            let authorization = request
                .headers()
                .get(AUTHORIZATION)
                .cloned()
                .unwrap_or_else(|| self.authorization.clone());
            let result = match self.client.execute(request).await {
                Ok(response) => {
                    super::diagnostics::response_received(
                        super::DeploymentProvider::CloudflareWorkers,
                        endpoint,
                        attempt + 1,
                        Some(response.status().as_u16()),
                        started.elapsed(),
                    );
                    api_response(response, &[&self.authorization, &authorization], secrets).await
                }
                Err(error) => {
                    super::diagnostics::response_received(
                        super::DeploymentProvider::CloudflareWorkers,
                        endpoint,
                        attempt + 1,
                        None,
                        started.elapsed(),
                    );
                    Err(network_failure(error))
                }
            };
            match result {
                Ok(value) => return Ok(value),
                Err(error) if error.retryable && attempt + 1 < attempts => {
                    let delay = error
                        .retry_after
                        .unwrap_or_else(|| jittered_backoff(self.backoff, attempt));
                    super::diagnostics::retry(
                        super::DeploymentProvider::CloudflareWorkers,
                        endpoint,
                        attempt + 2,
                        delay,
                    );
                    super::phase(&format!(
                        "Cloudflare retry {}/{} in {:.1}s",
                        attempt + 2,
                        attempts,
                        delay.as_secs_f64()
                    ));
                    tokio::time::sleep(delay).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
        bail!("Cloudflare request retry budget exhausted")
    }

    async fn get<Value: DeserializeOwned>(&self, path: &str) -> Result<Value> {
        let url = self.endpoint.join(path)?;
        self.request(
            || {
                Ok(self
                    .client
                    .get(url.clone())
                    .header(AUTHORIZATION, self.authorization.clone())
                    .timeout(self.read_timeout))
            },
            true,
        )
        .await
    }

    pub async fn deploy(&self, root: &Path, target: &CloudflareTarget) -> Result<Option<String>> {
        self.deploy_with_stats(
            root,
            target,
            super::Keeping::files(&super::KeptFiles::new()),
            &mut super::DeploymentStats::default(),
        )
        .await
    }

    /// Publishes `root` plus the kept assets the Worker already serves, which are listed in
    /// the manifest by hash without being uploaded.
    pub(super) async fn deploy_with_stats(
        &self,
        root: &Path,
        target: &CloudflareTarget,
        keeping: super::Keeping<'_>,
        stats: &mut super::DeploymentStats,
    ) -> Result<Option<String>> {
        target.validate()?;
        let result = tokio::time::timeout(
            self.deadline,
            self.deploy_inner(root, target, keeping, stats),
        )
            .await
            .map_err(|_| anyhow!("Cloudflare deployment exceeded its deadline; check the Worker's deployment history before retrying"))?;
        if let Ok(url) = &result {
            super::diagnostics::published(
                super::DeploymentProvider::CloudflareWorkers,
                url.as_deref(),
            );
        }
        result
    }

    async fn deploy_inner(
        &self,
        root: &Path,
        target: &CloudflareTarget,
        keeping: super::Keeping<'_>,
        stats: &mut super::DeploymentStats,
    ) -> Result<Option<String>> {
        super::validate_static_configuration(root, super::DeploymentProvider::CloudflareWorkers)
            .map_err(|error| {
                if error.downcast_ref::<std::io::Error>().is_some() {
                    error.context(format!(
                        "Cannot prepare local Cloudflare deployment files in '{}'",
                        root.display()
                    ))
                } else {
                    error
                }
            })?;
        let deadline = Instant::now() + self.deadline;
        let account = format!("accounts/{}", target.account_id);
        let worker = format!("{account}/workers/scripts/{}", target.worker_name);
        super::phase("Hashing selected report files for Cloudflare");
        let directory = root.to_path_buf();
        let exclude = target.exclude.clone();
        let html_handling = target.html_handling.clone();
        let kept = keeping.files.clone();
        let reduce_quality = keeping.reduce_quality;
        let budget = self.content_budget();
        let optimization_cache = self.optimization_cache.clone();
        let diagnostic_context = crate::diagnostics::runtime::current();
        // Keep optimized files alive until asset uploads and public verification have finished.
        let (manifest, headers, redirects, prepared) = super::with_heartbeat(
            "Preparing Cloudflare deployment files",
            tokio::task::spawn_blocking(move || {
                crate::diagnostics::runtime::in_scope(diagnostic_context, || {
                    let (manifest, prepared) = Manifest::prepare(
                        &directory,
                        deadline,
                        budget,
                        &exclude,
                        super::Keeping {
                            files: &kept,
                            reduce_quality,
                        },
                        Some(&optimization_cache),
                    )?;
                    let directory = directory.canonicalize()?;
                    let patterns = exclude
                        .iter()
                        .map(|pattern| compile_exclusion(pattern))
                        .collect::<Result<Vec<_>>>()?;
                    let policy = |name: &str| {
                        if patterns
                            .iter()
                            .any(|pattern| pattern.matches_path(Path::new(name)))
                        {
                            Ok(String::new())
                        } else {
                            hosting_policy(&directory, name)
                        }
                    };
                    let headers = policy("_headers")?;
                    let redirects = cloudflare_redirects(&policy("_redirects")?, &html_handling);
                    Ok::<_, anyhow::Error>((manifest, headers, redirects, prepared))
                })
            }),
        )
        .await
        .context("Cloudflare file preparation task failed")?
        .with_context(|| {
            format!(
                "Cannot prepare local Cloudflare deployment files in '{}'",
                root.display()
            )
        })?;
        *stats = manifest.stats(prepared.original_bytes(), root);
        let body = serde_json::to_vec(&serde_json::json!({"manifest": &manifest.files}))?;
        ensure!(
            body.len() <= MAX_MANIFEST_BYTES,
            "Cloudflare asset manifest exceeds 32 MiB"
        );
        super::phase("Validating Cloudflare deployment target");
        let (route_config, update_route) = self
            .route_configuration(&worker, target.workers_dev)
            .await?;
        let public_url = if route_config.enabled {
            Some(
                self.public_worker_url(&account, &target.worker_name)
                    .await?,
            )
        } else {
            None
        };
        super::phase(&format!(
            "Creating Cloudflare upload session for {} files ({:.2} MiB)",
            manifest.files.len(),
            manifest.bytes as f64 / (1024.0 * 1024.0)
        ));
        let session_url = self
            .endpoint
            .join(&format!("{worker}/assets-upload-session"))?;
        let session: UploadSession = self
            .request(
                || {
                    Ok(self
                        .client
                        .post(session_url.clone())
                        .header(AUTHORIZATION, self.authorization.clone())
                        .header("Content-Type", "application/json")
                        .timeout(self.read_timeout)
                        .body(body.clone()))
                },
                true,
            )
            .await
            .context("Cannot create the Cloudflare asset upload session")?;
        let upload_token = zeroize::Zeroizing::new(session.jwt);
        let upload_authorization = bearer(&upload_token)?;
        let manifest = Arc::new(manifest);
        let completion = if session.buckets.is_empty() {
            super::phase("Cloudflare already has all report assets; no uploads required");
            upload_token
        } else {
            self.upload_assets(
                manifest.clone(),
                session.buckets,
                &account,
                upload_authorization,
            )
            .await?
        };
        let metadata = zeroize::Zeroizing::new(serde_json::to_string(&serde_json::json!({
            "compatibility_date": target.compatibility_date,
            "assets": {
                "jwt": completion.as_str(),
                "config": {
                    "_headers": headers,
                    "_redirects": redirects,
                    "html_handling": target.html_handling,
                    "not_found_handling": target.not_found_handling
                }
            }
        }))?);
        let publish_url = self.endpoint.join(&worker)?;
        super::phase("Publishing Cloudflare report assets");
        // Publication is not retried: a lost response must not overwrite a later deployment.
        let published: PublishedWorker = self
            .request_protected(
                || {
                    Ok(self
                        .client
                        .put(publish_url.clone())
                        .header(AUTHORIZATION, self.authorization.clone())
                        .timeout(self.read_timeout)
                        .multipart(
                            multipart::Form::new().part(
                                "metadata",
                                multipart::Part::text(metadata.to_string())
                                    .mime_str("application/json")?,
                            ),
                        ))
                },
                false,
                &[completion.as_str()],
            )
            .await
            .map_err(publication_error)?;
        ensure!(
            published.id == target.worker_name && published.has_assets,
            "Cloudflare returned a different Worker or no deployed assets"
        );
        let route = if update_route {
            super::phase("Configuring the published Worker's workers.dev route");
            let route_url = self.endpoint.join(&format!("{worker}/subdomain"))?;
            let route: WorkerRoute = self
                .request(
                    || {
                        Ok(self
                            .client
                            .post(route_url.clone())
                            .header(AUTHORIZATION, self.authorization.clone())
                            .timeout(self.read_timeout)
                            .json(&route_config))
                    },
                    true,
                )
                .await
                .context(
                    "Worker was published, but its workers.dev route could not be configured",
                )?;
            ensure!(
                route.enabled == route_config.enabled
                    && route_config
                        .previews_enabled
                        .is_none_or(|expected| route.previews_enabled == Some(expected)),
                "Worker was published, but Cloudflare did not confirm its workers.dev route"
            );
            route
        } else {
            // Preserve dashboard changes made while the upload was in progress.
            match self
                .get::<WorkerRoute>(&format!("{worker}/subdomain"))
                .await
            {
                Ok(route) => route,
                Err(error) => {
                    super::phase(&format!(
                        "Worker '{}' was published, but its current routing could not be verified: {error:#}. Inspect routing in Cloudflare; no public URL is reported",
                        target.worker_name
                    ));
                    return Ok(None);
                }
            }
        };
        if !route.enabled {
            super::phase(&format!(
                "Deployed Worker '{}' without a public workers.dev route",
                target.worker_name
            ));
            return Ok(None);
        }
        let public_url = match public_url {
            Some(url) => url,
            None => match self.public_worker_url(&account, &target.worker_name).await {
                Ok(url) => url,
                Err(error) => {
                    super::phase(&format!(
                        "Worker '{}' was published, but its current public URL could not be verified: {error:#}. Inspect routing in Cloudflare",
                        target.worker_name
                    ));
                    return Ok(None);
                }
            },
        };
        super::phase("Verifying published Cloudflare report");
        self.verify_publication(&public_url, manifest, &target.html_handling)
            .await?;
        super::phase(&format!("Deployed: {public_url}"));
        Ok(Some(public_url.to_string()))
    }

    async fn public_worker_url(&self, account: &str, worker: &str) -> Result<Url> {
        validate_public_worker_name(worker)?;
        let url = match self
            .get::<AccountSubdomain>(&format!("{account}/workers/subdomain"))
            .await
        {
            Ok(account) => worker_url(worker, &account.subdomain)?,
            Err(error) => {
                let failure = error.downcast_ref::<ApiFailure>();
                if failure.is_some_and(|failure| failure.not_found) {
                    return Err(error.context(
                        "Cannot read workers.dev subdomain; register one in Cloudflare to use a public workers.dev route",
                    ));
                }
                if !failure.is_some_and(|failure| failure.authentication_error) {
                    return Err(error.context("Cannot read the account's workers.dev subdomain"));
                }
                // An individual Worker token can read its Worker but not the account subdomain.
                let details: WorkerDetails = self
                    .get(&format!("{account}/workers/workers/{worker}"))
                    .await
                    .with_context(|| {
                        format!("Cannot read the Worker's URL after account subdomain lookup failed ({error:#})")
                    })?;
                details.public_url(worker)?
            }
        };
        #[cfg(test)]
        let url = self.verification_url.clone().unwrap_or(url);
        Ok(url)
    }

    async fn route_configuration(
        &self,
        worker: &str,
        requested: Option<bool>,
    ) -> Result<(WorkerRoute, bool)> {
        if let Some(enabled) = requested {
            return Ok((
                WorkerRoute {
                    enabled,
                    previews_enabled: (!enabled).then_some(false),
                },
                true,
            ));
        }
        match self.get::<WorkerRoute>(&format!("{worker}/subdomain")).await {
            Ok(route) => {
                ensure!(route.previews_enabled.is_some(), "Cloudflare returned no preview routing state");
                Ok((route, false))
            }
            Err(error) if error.downcast_ref::<ApiFailure>().is_some_and(|failure| failure.not_found) => {
                Ok((WorkerRoute { enabled: false, previews_enabled: Some(false) }, true))
            }
            Err(error) => Err(error.context("Cannot preserve existing workers.dev routing; choose an explicit routing setting only to intentionally override it")),
        }
    }

    async fn upload_assets(
        &self,
        manifest: Arc<Manifest>,
        buckets: Vec<Vec<String>>,
        account: &str,
        authorization: HeaderValue,
    ) -> Result<zeroize::Zeroizing<String>> {
        let token = authorization.to_str()?.trim_start_matches("Bearer ");
        let concurrency = upload_concurrency(token);
        self.upload_assets_bounded(
            manifest,
            buckets,
            account,
            authorization,
            concurrency,
            UPLOAD_MEMORY_BYTES,
        )
        .await
    }

    async fn upload_assets_bounded(
        &self,
        manifest: Arc<Manifest>,
        buckets: Vec<Vec<String>>,
        account: &str,
        authorization: HeaderValue,
        concurrency: usize,
        byte_budget: usize,
    ) -> Result<zeroize::Zeroizing<String>> {
        let single = single_asset_upload(authorization.to_str()?.trim_start_matches("Bearer "));
        ensure!(
            buckets.iter().all(|bucket| !bucket.is_empty()),
            "Cloudflare returned an empty upload bucket"
        );
        let buckets = if single {
            buckets
                .into_iter()
                .flatten()
                .map(|hash| vec![hash])
                .collect()
        } else {
            buckets
        };
        let sizes = manifest.validate_buckets(&buckets)?;
        ensure!(
            concurrency > 0
                && byte_budget > 0
                && byte_budget <= u32::MAX as usize
                && sizes.iter().all(|size| *size <= byte_budget as u64),
            "Cloudflare upload limits cannot accommodate a server bucket"
        );
        let memory = Arc::new(tokio::sync::Semaphore::new(byte_budget));
        let completed = Arc::new(AtomicUsize::new(0));
        let total = buckets.len();
        let completion = stream::iter(buckets.into_iter().zip(sizes))
            .map(|(hashes, size)| {
                let manifest = manifest.clone();
                let memory = memory.clone();
                let completed = completed.clone();
                let authorization = authorization.clone();
                async move {
                    let permit = memory.acquire_many_owned(size.max(1) as u32).await?;
                    // Retain the budget during disk reads, request copies, retries, and cancellation.
                    let (assets, _permit) = tokio::task::spawn_blocking(move || {
                        let assets = hashes
                            .into_iter()
                            .map(|hash| {
                                let (path, bytes) = manifest.read_asset(&hash)?;
                                let content = if single {
                                    bytes
                                } else {
                                    STANDARD.encode(bytes).into_bytes()
                                };
                                Ok::<_, anyhow::Error>((hash, content, mime_type(&path)))
                            })
                            .collect::<Result<Vec<_>>>()?;
                        Ok::<_, anyhow::Error>((assets, permit))
                    })
                    .await??;
                    let path = if single {
                        format!("{account}/workers/assets/upload/{}", assets[0].0)
                    } else {
                        format!("{account}/workers/assets/upload?base64=true")
                    };
                    let url = self.endpoint.join(&path)?;
                    let bytes = assets
                        .iter()
                        .map(|(_, content, _)| content.len() as u64)
                        .sum();
                    // Retries resend these bounded, verified bytes, never a changed file on disk.
                    let result: UploadResult = self
                        .request(
                            || {
                                let request = self
                                    .client
                                    .post(url.clone())
                                    .header(AUTHORIZATION, authorization.clone())
                                    .timeout(upload_timeout(bytes));
                                if single {
                                    return Ok(request
                                        .header("Content-Type", assets[0].2)
                                        .body(assets[0].1.clone()));
                                }
                                let mut form = multipart::Form::new();
                                for (hash, content, mime) in &assets {
                                    form = form.part(
                                        hash.clone(),
                                        multipart::Part::bytes(content.clone())
                                            .file_name(hash.clone())
                                            .mime_str(mime)?,
                                    );
                                }
                                Ok(request.multipart(form))
                            },
                            true,
                        )
                        .await?;
                    // Uploads finish out of order, so count completions rather than start order.
                    let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                    if reports_upload_progress(single, done, total) {
                        super::phase(&format!("Cloudflare accepted asset batch {done}/{total}"));
                    }
                    Ok::<_, anyhow::Error>(result.jwt.map(zeroize::Zeroizing::new))
                }
            })
            .buffer_unordered(concurrency)
            .try_fold(
                None,
                |previous, current| async move { Ok(current.or(previous)) },
            )
            .await?;
        let token = completion.context("Cloudflare did not return an asset completion token")?;
        bearer(&token)?;
        Ok(token)
    }

    async fn verify_publication(
        &self,
        base: &Url,
        manifest: Arc<Manifest>,
        html_handling: &str,
    ) -> Result<()> {
        let samples = tokio::task::spawn_blocking(move || {
            let mut paths = vec!["/index.html".to_string()];
            // Kept assets have no local bytes to compare against.
            if let Some(path) = manifest
                .files
                .iter()
                .find(|(path, asset)| {
                    !path.ends_with(".html") && manifest.contents.contains_key(&asset.hash)
                })
                .map(|(path, _)| path)
            {
                paths.push(path.clone());
            }
            paths
                .into_iter()
                .map(|path| {
                    let (_, bytes) = manifest.read_asset(&manifest.files[&path].hash)?;
                    Ok::<_, anyhow::Error>((path, bytes))
                })
                .collect::<Result<Vec<_>>>()
        })
        .await??;
        for attempt in 0..self.verify_attempts {
            let mut verified = true;
            for (path, expected) in &samples {
                let mut url = base.clone();
                url.set_path(if path == "/index.html" && html_handling != "none" {
                    "/"
                } else {
                    path
                });
                url.query_pairs_mut()
                    .append_pair("regressify-verify", &uuid::Uuid::new_v4().to_string());
                let response = self.client.get(url).timeout(self.read_timeout).send().await;
                match response {
                    Ok(response) if response.status().is_success() => {
                        let content_type = response
                            .headers()
                            .get("Content-Type")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default();
                        let expected_type = match mime_type(path) {
                            "application/null" => "",
                            mime => mime.split(';').next().unwrap_or_default(),
                        };
                        if content_type.split(';').next() != Some(expected_type)
                            || !response_bytes(response, MAX_FILE_BYTES as usize)
                                .await
                                .is_ok_and(|bytes| bytes.as_slice() == expected.as_slice())
                        {
                            verified = false;
                        }
                    }
                    _ => verified = false,
                }
            }
            if verified {
                return Ok(());
            }
            if attempt + 1 < self.verify_attempts {
                tokio::time::sleep(self.verify_interval).await;
            }
        }
        bail!(
            "Cloudflare accepted the deployment, but the public report could not be verified; check its workers.dev route, Access policy, and deployment history before retrying"
        )
    }
}

fn single_asset_upload(token: &str) -> bool {
    token_payload(token).is_some_and(|value| value["wrangler_single_asset_uploads"] == true)
}

fn upload_concurrency(token: &str) -> usize {
    if !single_asset_upload(token) {
        return 3;
    }
    token_payload(token)
        .and_then(|value| value["edge_kv_upload_concurrency"].as_u64())
        .filter(|value| *value > 0)
        .unwrap_or(8)
        .min(8) as usize
}

fn token_payload(token: &str) -> Option<serde_json::Value> {
    // These unverified claims select upload transport and bounded concurrency, not authorization.
    token
        .split('.')
        .nth(1)
        .and_then(|payload| URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn upload_timeout(bytes: u64) -> Duration {
    Duration::from_secs(
        180_u64
            .saturating_add(bytes.div_ceil(64 * 1024))
            .min(30 * 60),
    )
}

/// Whether to report the `done`th of `total` completed uploads. Per-asset uploads can number in
/// the thousands, and every report is a diagnostic record and progress event, so those are
/// reported only occasionally; the few multipart batches are always reported.
fn reports_upload_progress(single: bool, done: usize, total: usize) -> bool {
    !single || total <= 8 || done == 1 || done == total || done.is_multiple_of(25)
}

/// Exponential backoff plus up to 25% jitter, so concurrent uploads that failed together
/// do not retry together. A base too short to jitter (as in tests) is returned unchanged.
fn jittered_backoff(base: Duration, attempt: u64) -> Duration {
    let scaled = base.saturating_mul(1_u32 << attempt.min(10));
    let max_jitter_ms = u64::try_from(scaled.as_millis() / 4).unwrap_or(u64::MAX);
    if max_jitter_ms == 0 {
        return scaled;
    }
    let random = uuid::Uuid::new_v4().as_u64_pair().0;
    scaled.saturating_add(Duration::from_millis(
        random % max_jitter_ms.saturating_add(1),
    ))
}

fn publication_error(error: anyhow::Error) -> anyhow::Error {
    let rejected = error
        .downcast_ref::<ApiFailure>()
        .is_some_and(|failure| failure.rejected);
    error.context(if rejected {
        "Cloudflare rejected publication; the Worker was not updated"
    } else {
        "Cloudflare publication outcome is uncertain; check the Worker's deployment history before retrying"
    })
}

fn network_failure(error: reqwest::Error) -> ApiFailure {
    let kind = if error.is_timeout() {
        "request timed out"
    } else if error.is_connect() {
        "connection failed (check DNS, TLS certificates, and proxy settings)"
    } else if error.is_body() || error.is_decode() {
        "response body was interrupted or invalid"
    } else {
        "request transport failed"
    };
    // Raw error sources can include URLs with proxy credentials; only report structured I/O kinds.
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
    let mut detail = String::new();
    while let Some(current) = source {
        if let Some(error) = current.downcast_ref::<std::io::Error>() {
            detail = format!(": {:?}", error.kind());
        }
        source = current.source();
    }
    ApiFailure::new(format!("Cloudflare {kind}{detail}"), !error.is_builder())
}

fn bearer(token: &str) -> Result<HeaderValue> {
    ensure!(
        !token.is_empty()
            && token.len() <= 32 * 1024
            && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "Cloudflare returned an invalid authorization token"
    );
    let value = zeroize::Zeroizing::new(format!("Bearer {token}"));
    let mut header = HeaderValue::from_str(&value)
        .map_err(|_| anyhow!("Invalid Cloudflare authorization token"))?;
    header.set_sensitive(true);
    Ok(header)
}

fn worker_url(worker: &str, subdomain: &str) -> Result<Url> {
    validate_public_worker_name(worker)?;
    validate_dns_label(subdomain, "account subdomain")?;
    Url::parse(&format!("https://{worker}.{subdomain}.workers.dev/"))
        .context("Invalid Cloudflare public URL")
}

fn hosting_policy(root: &Path, name: &str) -> Result<String> {
    let Some(path) = super::artifact_source(root, Path::new(name), true)? else {
        return Ok(String::new());
    };
    let bytes = super::bounded_read(
        std::fs::File::open(path)?,
        256 * 1024,
        "Cloudflare hosting policy",
    )?;
    String::from_utf8(bytes).context("Cloudflare hosting policies must be UTF-8")
}

fn cloudflare_redirects(policy: &str, html_handling: &str) -> String {
    if html_handling == "none" {
        return policy.to_owned();
    }
    policy
        .lines()
        .map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            // Workers rejects index.html proxies as redirect loops; use its canonical root instead.
            match fields.as_slice() {
                [source, "/index.html", "200"] => format!("{source} / 200"),
                _ => line.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn mime_type(path: &str) -> &'static str {
    match Path::new(path)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "jsonld" => "application/ld+json",
        "md" => "text/markdown; charset=utf-8",
        "vtt" => "text/vtt; charset=utf-8",
        "ics" => "text/calendar; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "xhtml" => "application/xhtml+xml",
        "rss" => "application/rss+xml",
        "atom" => "application/atom+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "apng" => "image/apng",
        "jxl" => "image/jxl",
        "tif" | "tiff" => "image/tiff",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "xml" | "xsl" => "application/xml",
        "txt" | "sh" | "ps1" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "m3u8" => "application/vnd.apple.mpegurl",
        "mpd" => "application/dash+xml",
        "glb" => "model/gltf-binary",
        "gltf" => "model/gltf+json",
        "bin" => "application/octet-stream",
        _ => "application/null",
    }
}

async fn response_bytes(
    response: Response,
    limit: usize,
) -> std::result::Result<Vec<u8>, ApiFailure> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(ApiFailure::new(
            "Cloudflare response exceeds its size limit",
            false,
        ));
    }
    let mut bytes = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(network_failure)?;
        if bytes.len() + chunk.len() > limit {
            return Err(ApiFailure::new(
                "Cloudflare response exceeds its size limit",
                false,
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn api_response<Value: DeserializeOwned>(
    response: Response,
    authorizations: &[&HeaderValue],
    secrets: &[&str],
) -> std::result::Result<Value, ApiFailure> {
    let status = response.status();
    let retry_after = response
        .headers()
        .get("Retry-After")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .map(|seconds| Duration::from_secs(seconds.min(60)));
    let ray = response
        .headers()
        .get("cf-ray")
        .and_then(|value| value.to_str().ok())
        .filter(|value| {
            value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .unwrap_or_default()
        .to_string();
    let bytes = zeroize::Zeroizing::new(response_bytes(response, MAX_RESPONSE_BYTES).await?);
    let envelope: ApiEnvelope<serde_json::Value> =
        serde_json::from_slice(&bytes).map_err(|_| {
            ApiFailure::new(
                format!(
                    "Cloudflare returned an invalid API response (HTTP {})",
                    status.as_u16()
                ),
                status.is_server_error() || matches!(status.as_u16(), 408 | 429),
            )
        })?;
    if status.is_success() && envelope.success {
        let result = envelope
            .result
            .ok_or_else(|| ApiFailure::new("Cloudflare returned no API result", false))?;
        return serde_json::from_value(result)
            .map_err(|_| ApiFailure::new("Cloudflare returned a malformed API result", false));
    }
    let errors = envelope.errors.unwrap_or_default();
    // Cloudflare nests the specific cause (for example, which part of a token is invalid)
    // under a generic top-level code in `error_chain`. Causes follow every top-level message so
    // a long cause cannot push a later top-level error out of the bounded detail.
    let taken = errors.iter().take(8);
    let reasons = taken
        .clone()
        .map(|error| (Some(error.code), error.message.clone()))
        .chain(taken.flat_map(ApiError::causes))
        .collect::<Vec<_>>();
    let codes = reasons
        .iter()
        .filter_map(|(code, _)| code.map(|code| code.to_string()))
        .collect::<Vec<_>>()
        .join(", ");
    // Redact every credential used by this request, including the completion JWT in publication metadata.
    let redact = |message: &str| {
        let mut message = message.to_owned();
        for secret in secrets.iter().copied().filter(|secret| !secret.is_empty()) {
            message = message.replace(secret, "[redacted]");
        }
        for authorization in authorizations {
            if let Some(token) = authorization
                .to_str()
                .ok()
                .and_then(|value| value.strip_prefix("Bearer "))
            {
                message = message.replace(token, "[redacted]");
            }
        }
        // Trim only after redaction so a credential ending in a period cannot be left partly visible.
        message
            .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
            .to_owned()
    };
    let mut detail = reasons
        .iter()
        .map(|(_, message)| redact(message))
        .filter(|message| !message.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    if let Some(authorization) = authorizations.first() {
        detail = super::diagnostics::sanitize(&detail, authorization);
    }
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    let hint = match status.as_u16() {
        401 | 403 => {
            "Check the API token's access to the selected account and Worker. Creating a Worker requires product-level Workers Admin"
        }
        404 => "Check the Account ID and Worker name",
        413 => "Check the 25 MiB per-file and account file-count limits",
        429 => "Cloudflare rate limit reached",
        _ => "Check the Worker's deployment history and Cloudflare account limits",
    };
    // Truncated details already end in an ellipsis.
    let stop = if detail.ends_with('.') { "" } else { "." };
    let single_code = match errors.as_slice() {
        [error] if !envelope.success => Some(error.code),
        _ => None,
    };
    Err(ApiFailure {
        message: format!(
            "Cloudflare request failed (HTTP {}; codes: {codes}; request ID: {ray}){detail}{stop} {hint}",
            status.as_u16()
        ),
        retryable: status.is_server_error() || matches!(status.as_u16(), 408 | 429),
        retry_after,
        not_found: status.as_u16() == 404 && single_code == Some(10007),
        authentication_error: status.as_u16() == 403 && single_code == Some(10000),
        rejected: status.is_client_error()
            && status.as_u16() != 408
            && !envelope.success
            && !errors.is_empty(),
    })
}

#[derive(Clone, Debug, Serialize)]
struct Asset {
    hash: String,
    size: u64,
}

struct Manifest {
    root: PathBuf,
    files: BTreeMap<String, Asset>,
    contents: BTreeMap<String, String>,
    /// Bytes of every listed asset, kept ones included (the Worker's budget covers them).
    bytes: u64,
    /// Hashes of assets kept on the Worker without local content.
    kept: BTreeSet<String>,
    /// Paths and sizes of kept assets, which `files` and `bytes` include but `contents` does not.
    kept_files: usize,
    kept_bytes: u64,
}

impl Manifest {
    /// Rewrites the site state of this optimized manifest (rooted at the optimized copy) to
    /// describe what the Worker receives. Optimization changes image bytes and cache versions,
    /// so the staged hashes and summaries name assets that are never uploaded, and a later
    /// update keeping them would serve missing files. The rewritten state also overwrites the
    /// copy in `staged_root`, deliberately: the deployment reads it back from there to record
    /// what the site serves. A state that cannot be rewritten is left out of the upload
    /// instead, as a site without one: the next update rebuilds from local results. Entries of
    /// `kept_suites`, whose files were not optimized, stay as they are.
    fn rewrite_optimized_state(
        &mut self,
        staged_root: &Path,
        kept_suites: &BTreeSet<String>,
    ) -> Result<()> {
        let key = format!("/{}", super::site_state::STATE_PATH);
        let Some(old) = self.files.remove(&key) else {
            return Ok(());
        };
        if self.files.values().all(|asset| asset.hash != old.hash) {
            self.contents.remove(&old.hash);
        }
        self.bytes -= old.size;
        let bytes = match optimized_state(&self.root, &self.files, kept_suites) {
            Ok(bytes) => bytes,
            Err(error) => {
                super::phase(&format!(
                    "Optimized reports are published without incremental site state: {error:#}"
                ));
                return Ok(());
            }
        };
        super::phase("Updating the site state for optimized reports");
        for root in [self.root.as_path(), staged_root] {
            crate::helpers::write_file_atomically(
                &root.join(super::site_state::STATE_PATH),
                &bytes,
            )
            .context("Cannot write the optimized site state")?;
        }
        let hash = asset_hash(&bytes, super::site_state::STATE_PATH);
        self.contents
            .entry(hash.clone())
            .or_insert_with(|| super::site_state::STATE_PATH.to_owned());
        self.bytes = self
            .bytes
            .checked_add(bytes.len() as u64)
            .context("Cloudflare content size overflow")?;
        self.files.insert(
            key,
            Asset {
                hash,
                size: bytes.len() as u64,
            },
        );
        Ok(())
    }

    /// [`Self::prepare`] within `byte_limit`, recompressing beside kept assets losslessly and
    /// caching nothing.
    #[cfg(test)]
    fn prepare_within(
        root: &Path,
        deadline: Instant,
        byte_limit: u64,
        excludes: &[String],
        kept: &super::KeptFiles,
    ) -> Result<(Self, PreparedReport)> {
        Self::prepare(
            root,
            deadline,
            Some(byte_limit),
            excludes,
            super::Keeping::files(kept),
            None,
        )
    }

    /// Validates the staged assets and lists the kept ones. With a `byte_limit`, the staged
    /// assets are optimized into what kept assets leave of it, reduced in quality beside kept
    /// assets only as `keeping` allows, and `cache` reuses optimization results across
    /// attempts. Without one, nothing is optimized.
    fn prepare(
        root: &Path,
        deadline: Instant,
        byte_limit: Option<u64>,
        excludes: &[String],
        keeping: super::Keeping,
        cache: Option<&optimization::OptimizationCache>,
    ) -> Result<(Self, PreparedReport)> {
        let super::Keeping {
            files: kept,
            reduce_quality,
        } = keeping;
        // Kept files the staged site also holds (capture-log chunks shared with a regenerated
        // suite) are uploaded from staging and count once; `keep` checks their content.
        let kept_only = kept
            .iter()
            .filter(|(path, _)| !root.join(path.as_str()).is_file())
            .collect::<Vec<_>>();
        let kept_bytes = kept_only
            .iter()
            .try_fold(0_u64, |total, (_, file)| total.checked_add(file.size))
            .context("Kept Cloudflare asset size overflow")?;
        let file_limit = MAX_FILES
            .checked_sub(kept_only.len())
            .context("Cloudflare deployment exceeds its file limit")?;
        // Validate and select assets before optimization; only the total-byte limit is deferred.
        let manifest = Self::create_bounded(
            root,
            deadline,
            file_limit,
            u64::MAX,
            MAX_FILE_BYTES,
            excludes,
        )?;
        let Some(byte_limit) = byte_limit else {
            let prepared = PreparedReport::unchanged(&manifest.root, manifest.bytes);
            let mut manifest = manifest;
            manifest.keep(kept, excludes)?;
            super::phase(&format!(
                "Cloudflare manifest ready: {}",
                manifest.counts().describe("assets", "hash")
            ));
            return Ok((manifest, prepared));
        };
        let overflow = manifest
            .bytes
            .saturating_add(kept_bytes)
            .saturating_sub(byte_limit);
        let staged_png = manifest
            .files
            .iter()
            .filter(|(path, _)| path.ends_with(".png"))
            .fold(0_u64, |total, (_, asset)| total.saturating_add(asset.size));
        let local_limit =
            byte_limit
                .checked_sub(kept_bytes)
                .ok_or(super::KeptSuitesOverBudget {
                    remaining: overflow,
                    staged_png,
                })?;
        // Kept suites keep their files on the site, so only the staged suites are optimized,
        // into the budget the kept ones leave. Every suite's files include its report data
        // (`artifact_inventory` checks the path), which names the kept suites.
        let kept_suites = kept_only
            .iter()
            .filter_map(|(path, _)| {
                path.strip_prefix("_snapshot/data/suites/")?
                    .strip_suffix(".json")
            })
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        // Beside kept suites, the staged suites are only recompressed losslessly: squeezing
        // the whole excess into them would be slow and degrade them alone. When that falls
        // short, the report deployment brings back kept suites to optimize too, and allows
        // quality reduction (`Keeping::reduce_quality`) only once none of them is expected to help, down
        // to `SPREAD_QUALITY` while suites stay kept; a full deployment's floors apply once
        // every suite is local.
        let prepared = match optimization::prepare_files(
            &manifest.root,
            manifest.files.keys().map(|path| PathBuf::from(&path[1..])),
            optimization::Request {
                limit: local_limit,
                deadline,
                kept: &kept_suites,
                quality_floor: if kept_only.is_empty() {
                    Some(optimization::LOWEST_QUALITY)
                } else if reduce_quality {
                    Some(optimization::SPREAD_QUALITY)
                } else {
                    None
                },
                cache,
            },
        ) {
            Ok(prepared) => prepared,
            Err(error) if !kept_only.is_empty() => {
                let Some(short) = error.downcast_ref::<optimization::DoesNotFit>() else {
                    return Err(error);
                };
                super::phase(&format!(
                    "The site exceeds the Cloudflare storage budget by {:.2} MiB after recompressing the staged suites losslessly",
                    short.remaining as f64 / (1024.0 * 1024.0)
                ));
                return Err(super::KeptSuitesOverBudget {
                    remaining: short.remaining,
                    staged_png,
                }
                .into());
            }
            Err(error) => return Err(error),
        };
        let mut manifest = if prepared.path() == manifest.root {
            manifest
        } else {
            super::phase("Rehashing optimized report files for Cloudflare");
            let mut optimized = Self::create_bounded(
                prepared.path(),
                deadline,
                file_limit,
                local_limit,
                MAX_FILE_BYTES,
                excludes,
            )?;
            optimized.rewrite_optimized_state(root, &kept_suites)?;
            optimized
        };
        manifest.keep(kept, excludes)?;
        within_budget(
            manifest.bytes,
            byte_limit,
            !kept_only.is_empty(),
            staged_png,
        )?;
        super::phase(&format!(
            "Cloudflare manifest ready: {}",
            manifest.counts().describe("assets", "hash")
        ));
        Ok((manifest, prepared))
    }

    #[cfg(test)]
    fn create(root: &Path, deadline: Instant) -> Result<Self> {
        Self::create_bounded(root, deadline, MAX_FILES, u64::MAX, MAX_FILE_BYTES, &[])
    }

    fn create_bounded(
        root: &Path,
        deadline: Instant,
        file_limit: usize,
        byte_limit: u64,
        file_byte_limit: u64,
        excludes: &[String],
    ) -> Result<Self> {
        let metadata = std::fs::symlink_metadata(root)?;
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "Cloudflare staging root must be a regular directory"
        );
        let mut manifest = Self {
            root: root.canonicalize()?,
            kept: BTreeSet::new(),
            kept_files: 0,
            kept_bytes: 0,
            files: BTreeMap::new(),
            contents: BTreeMap::new(),
            bytes: 0,
        };
        ensure!(
            super::artifact_source(&manifest.root, Path::new(".assetsignore"), true)?.is_none(),
            ".assetsignore is not supported; use the target's Cloudflare exclusion patterns"
        );
        let patterns = excludes
            .iter()
            .map(|pattern| compile_exclusion(pattern))
            .collect::<Result<Vec<_>>>()?;
        let mut last_update = Instant::now();
        for entry in walkdir::WalkDir::new(&manifest.root)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let name = entry
                    .file_name()
                    .to_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let private = matches!(
                    name.as_str(),
                    ".git" | ".wrangler" | "node_modules" | ".env" | ".dev.vars"
                ) || name.starts_with(".env.")
                    || name.starts_with(".dev.vars.");
                let relative = entry
                    .path()
                    .strip_prefix(&manifest.root)
                    .unwrap_or(entry.path());
                !private
                    && !patterns
                        .iter()
                        .any(|pattern| pattern.matches_path(relative))
            })
        {
            ensure!(
                Instant::now() < deadline,
                "Cloudflare hashing exceeded the deployment deadline"
            );
            let entry = entry?;
            let relative = entry.path().strip_prefix(&manifest.root)?;
            ensure!(
                relative
                    .components()
                    .next()
                    .is_none_or(|part| !part.as_os_str().eq_ignore_ascii_case("_worker.js")),
                "Pages server code cannot be deployed as public assets; exclude _worker.js in the target"
            );
            ensure!(
                !entry.file_type().is_symlink(),
                "Cloudflare deployment cannot contain symlinks"
            );
            if entry.file_type().is_dir() {
                continue;
            }
            ensure!(
                entry.file_type().is_file(),
                "Cloudflare deployment requires regular files"
            );
            let path = relative
                .components()
                .map(|component| {
                    component
                        .as_os_str()
                        .to_str()
                        .context("Deployment paths must be UTF-8")
                })
                .collect::<Result<Vec<_>>>()?
                .join("/");
            ensure!(
                !path.contains(['#', '?', '\\']) && !path.chars().any(char::is_control),
                "Cloudflare deployment path contains unsupported characters"
            );
            if matches!(
                path.as_str(),
                "_headers" | "_redirects" | "staticwebapp.config.json" | ".gitignore"
            ) {
                continue;
            }
            ensure!(
                manifest.files.len() < file_limit,
                "Cloudflare deployment exceeds the {file_limit}-file client limit"
            );
            let source = super::artifact_source(&manifest.root, relative, false)?
                .context("Cloudflare deployment file is unavailable")?;
            let size = std::fs::metadata(&source)?.len();
            ensure!(
                size <= file_byte_limit,
                "Cloudflare asset '{path}' exceeds the {} MiB per-file limit",
                file_byte_limit as f64 / (1024.0 * 1024.0)
            );
            manifest.bytes = manifest
                .bytes
                .checked_add(size)
                .context("Cloudflare content size overflow")?;
            ensure!(
                manifest.bytes <= byte_limit,
                "Cloudflare deployment exceeds its {} MiB client content limit",
                byte_limit as f64 / (1024.0 * 1024.0)
            );
            let bytes = read_file(&source, size)?;
            let hash = asset_hash(&bytes, &path);
            manifest
                .contents
                .entry(hash.clone())
                .or_insert_with(|| path.clone());
            manifest
                .files
                .insert(format!("/{path}"), Asset { hash, size });
            if manifest.files.len() == 1
                || manifest.files.len().is_multiple_of(50)
                || last_update.elapsed().as_secs() >= 1
            {
                super::phase(&format!(
                    "Hashed {} Cloudflare report files ({:.2} MiB)",
                    manifest.files.len(),
                    manifest.bytes as f64 / (1024.0 * 1024.0)
                ));
                last_update = Instant::now();
            }
        }
        ensure!(
            manifest.files.contains_key("/index.html"),
            "Deployment requires index.html"
        );
        Ok(manifest)
    }

    fn read_asset(&self, hash: &str) -> Result<(String, Vec<u8>)> {
        let path = self
            .contents
            .get(hash)
            .context("Cloudflare requested content outside the deployment manifest")?;
        let asset = &self.files[&format!("/{path}")];
        let source = super::artifact_source(&self.root, Path::new(path), false)?
            .context("Cloudflare deployment file is unavailable")?;
        let bytes = read_file(&source, asset.size)?;
        ensure!(
            asset_hash(&bytes, path) == hash,
            "Cloudflare deployment file changed after hashing"
        );
        Ok((path.clone(), bytes))
    }

    /// Lists assets the Worker already serves by hash. They are untrusted state from the site,
    /// so they follow local path rules, cannot be excluded or shadow staged files, and count
    /// against the content limit.
    fn keep(&mut self, kept: &super::KeptFiles, excludes: &[String]) -> Result<()> {
        let patterns = excludes
            .iter()
            .map(|pattern| compile_exclusion(pattern))
            .collect::<Result<Vec<_>>>()?;
        for (path, file) in kept {
            ensure!(
                !excluded_path(&patterns, path),
                "The target's exclusions now cover files of a suite kept on this site ({path}); replace the whole site"
            );
            ensure!(
                super::site_state::valid_site_path(path)
                    && super::is_lower_hex(&file.hash, 32)
                    && file.size <= MAX_FILE_BYTES,
                "Invalid kept Cloudflare asset '{path}'"
            );
            let key = format!("/{path}");
            // A capture-log chunk shared with a regenerated suite is staged already: identical
            // content is listed once, different content at one path fails.
            if let Some(staged) = self.files.get(&key) {
                ensure!(
                    staged.hash == file.hash,
                    "A kept suite file differs from the staged file at {path}"
                );
                continue;
            }
            self.files.insert(
                key,
                Asset {
                    hash: file.hash.clone(),
                    size: file.size,
                },
            );
            self.bytes = self
                .bytes
                .checked_add(file.size)
                .context("Cloudflare content size overflow")?;
            self.kept.insert(file.hash.clone());
            self.kept_files += 1;
            self.kept_bytes = self
                .kept_bytes
                .checked_add(file.size)
                .context("Kept Cloudflare content size overflow")?;
        }
        Ok(())
    }

    /// Analytics and staging facts for this final manifest; `original_local` is the local
    /// content size before optimization.
    fn stats(&self, original_local: u64, root: &Path) -> super::DeploymentStats {
        let state = format!("/{}", super::site_state::STATE_PATH);
        super::DeploymentStats {
            file_count: self.files.len() as u64,
            // Kept assets count in both, as they do in the published site; optimization only
            // ever reduces the local part.
            original_bytes: original_local.saturating_add(self.kept_bytes),
            total_bytes: self.bytes,
            state_dropped: root.join(super::site_state::STATE_PATH).is_file()
                && !self.files.contains_key(&state),
        }
    }

    fn counts(&self) -> super::ManifestCounts {
        super::ManifestCounts {
            staged_files: self.files.len() - self.kept_files,
            staged_bytes: self.bytes - self.kept_bytes,
            unique: self.contents.len(),
            kept_files: self.kept_files,
            kept_bytes: self.kept_bytes,
        }
    }

    fn validate_buckets(&self, buckets: &[Vec<String>]) -> Result<Vec<u64>> {
        let mut seen = BTreeSet::new();
        let mut sizes = Vec::with_capacity(buckets.len());
        for bucket in buckets {
            ensure!(
                !bucket.is_empty(),
                "Cloudflare returned an empty upload bucket"
            );
            let mut bytes = 0_u64;
            for hash in bucket {
                ensure!(
                    hash.len() == 32 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
                    "Cloudflare returned an invalid asset hash"
                );
                // Kept content the Worker no longer stores cannot be uploaded from here; failing
                // before any upload or publication leaves the site untouched.
                ensure!(
                    self.contents.contains_key(hash) || !self.kept.contains(hash),
                    "Cloudflare no longer has the content of a suite kept on this site; replace the whole site"
                );
                let path = self
                    .contents
                    .get(hash)
                    .context("Cloudflare requested content outside the deployment manifest")?;
                ensure!(
                    seen.insert(hash),
                    "Cloudflare requested duplicate upload content"
                );
                bytes = bytes
                    .checked_add(self.files[&format!("/{path}")].size)
                    .context("Cloudflare bucket size overflow")?;
                ensure!(
                    bytes <= MAX_BUCKET_BYTES,
                    "Cloudflare upload bucket exceeds its memory limit"
                );
            }
            sizes.push(bytes);
        }
        Ok(sizes)
    }
}

fn read_file(path: &Path, expected: u64) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path).with_context(|| {
        format!(
            "Cannot open Cloudflare deployment file '{}'",
            path.display()
        )
    })?;
    ensure!(
        file.metadata()
            .with_context(|| format!(
                "Cannot inspect Cloudflare deployment file '{}'",
                path.display()
            ))?
            .is_file(),
        "Cloudflare deployment requires regular files"
    );
    let mut bytes = Vec::with_capacity(usize::try_from(expected).unwrap_or(0));
    file.take(expected + 1)
        .read_to_end(&mut bytes)
        .with_context(|| {
            format!(
                "Cannot read Cloudflare deployment file '{}'",
                path.display()
            )
        })?;
    ensure!(
        bytes.len() as u64 == expected,
        "Cloudflare deployment file changed after hashing"
    );
    Ok(bytes)
}

/// Compiles an exclusion glob against the staged tree's `/`-separated relative paths. A leading
/// `./` or `/` and a trailing `/` (as in `private/`) would otherwise compile but never match, so
/// the files meant to stay private would be published; they are stripped, and forms that can
/// never match (backslashes, empty, `.` or `..` segments, a drive-qualified first segment such
/// as `C:/report/private`) are rejected instead.
pub(super) fn compile_exclusion(pattern: &str) -> Result<glob::Pattern> {
    let mut normalized = pattern;
    while let Some(rest) = normalized
        .strip_prefix("./")
        .or_else(|| normalized.strip_prefix('/'))
    {
        normalized = rest;
    }
    normalized = normalized.trim_end_matches('/');
    let drive = normalized.split('/').next().is_some_and(
        |first| matches!(first.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic()),
    );
    ensure!(
        !drive,
        "Invalid Cloudflare exclusion glob {pattern:?}; use '/'-separated paths relative to the report root, not drive-qualified paths"
    );
    ensure!(
        !normalized.contains('\\')
            && !normalized
                .split('/')
                .any(|segment| matches!(segment, "" | "." | "..")),
        "Invalid Cloudflare exclusion glob {pattern:?}; use '/'-separated paths relative to the report root"
    );
    glob::Pattern::new(normalized)
        .with_context(|| format!("Invalid Cloudflare exclusion glob {pattern:?}"))
}

/// Whether `path` or any directory above it matches an exclusion; staging prunes excluded
/// directories, so none of their files is uploaded.
pub(super) fn excluded_path(patterns: &[glob::Pattern], path: &str) -> bool {
    let mut prefix = String::new();
    path.split('/').any(|segment| {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(segment);
        patterns
            .iter()
            .any(|pattern| pattern.matches_path(Path::new(&prefix)))
    })
}

/// The site state in an optimized `root`, with each suite's summary from the refreshed
/// manifest and each file's hash and size from the optimized `files`. `kept_suites` were not
/// optimized and keep their entries.
/// Refuses `bytes` above `byte_limit`. Rewriting the state for optimized files can grow it past
/// what the optimizer fitted (`sourceBytes`); beside `kept` assets, the refusal is typed so a
/// report deployment brings back kept suites to optimize instead of failing.
fn within_budget(bytes: u64, byte_limit: u64, kept: bool, staged_png: u64) -> Result<()> {
    if bytes <= byte_limit {
        return Ok(());
    }
    if kept {
        return Err(super::KeptSuitesOverBudget {
            remaining: bytes - byte_limit,
            staged_png,
        }
        .into());
    }
    bail!(
        "Cloudflare deployment exceeds its {} MiB client content limit",
        byte_limit as f64 / (1024.0 * 1024.0)
    )
}

fn optimized_state(
    root: &Path,
    files: &BTreeMap<String, Asset>,
    kept_suites: &BTreeSet<String>,
) -> Result<Vec<u8>> {
    let mut state = super::site_state::SiteState::parse(
        &std::fs::read(root.join(super::site_state::STATE_PATH))
            .context("Cannot read the staged site state")?,
    )?;
    let summaries = crate::snapshot::suite_summaries(root)?
        .into_iter()
        .map(|summary| (summary.id.clone(), summary))
        .collect::<BTreeMap<_, _>>();
    let total = |suite: &super::site_state::SuiteState| {
        suite
            .files
            .values()
            .fold(0_u64, |total, file| total.saturating_add(file.size))
    };
    for (id, suite) in &mut state.suites {
        if kept_suites.contains(id) {
            continue;
        }
        suite.summary = summaries
            .get(id)
            .cloned()
            .with_context(|| format!("The optimized site has no suite '{id}'"))?;
        let source = total(suite);
        for (path, file) in &mut suite.files {
            let asset = files
                .get(&format!("/{path}"))
                .with_context(|| format!("The optimized site has no file '{path}'"))?;
            file.hash = asset.hash.clone();
            file.size = asset.size;
        }
        // Regenerating the suite restores its staged size, which later updates account for.
        suite.source_bytes = (total(suite) < source).then_some(source);
    }
    state.to_bytes()
}

pub(super) fn asset_hash(bytes: &[u8], path: &str) -> String {
    hash_with_content_type(bytes, path, mime_type(path))
}

fn hash_with_content_type(bytes: &[u8], path: &str, mime: &str) -> String {
    let extension = Path::new(path)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    // MIME changes must invalidate cached response headers even when file bytes are unchanged.
    let mut digest = Sha256::new();
    // 3072 is a multiple of 3, so chunks encode without padding and the digest matches the
    // whole-file Base64 without allocating it (a 25 MiB asset would need 33 MiB per hash).
    let mut encoded = String::with_capacity(4096);
    for chunk in bytes.chunks(3072) {
        encoded.clear();
        STANDARD.encode_string(chunk, &mut encoded);
        digest.update(encoded.as_bytes());
    }
    digest.update(extension);
    digest.update(b"\0");
    digest.update(mime);
    format!("{:x}", digest.finalize())[..32].to_string()
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn cloudflare_retry_then_success_records_attempts() -> Result<()> {
        let sessions = Arc::new(AtomicUsize::new(0));
        let attempts = sessions.clone();
        let site = crate::test::browser_tests::Site::new(move |mut request| {
            let path = request.url().to_owned();
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let value = if path.ends_with("/settings") {
                json!({})
            } else if path.ends_with("/workers/subdomain") {
                json!({"subdomain":"account"})
            } else if path.ends_with("/subdomain") {
                json!({"enabled":true})
            } else if path.ends_with("/assets-upload-session") {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    let _ = request.respond(
                        tiny_http::Response::from_string(
                            json!({"success":false,"errors":[{"code":1000,"message":"temporary"}]})
                                .to_string(),
                        )
                        .with_status_code(503),
                    );
                    return;
                }
                json!({"jwt":"synthetic-completion-jwt", "buckets":[]})
            } else if request.method().as_str() == "PUT" {
                json!({"id":"report-worker","has_assets":true})
            } else {
                let _ = request.respond(
                    tiny_http::Response::from_string("report").with_header(
                        tiny_http::Header::from_bytes("Content-Type", "text/html; charset=utf-8")
                            .unwrap(),
                    ),
                );
                return;
            };
            let _ = request.respond(tiny_http::Response::from_string(
                json!({"success":true,"result":value}).to_string(),
            ));
        })?;
        let root = tempfile::tempdir()?;
        let logs = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        super::super::with_deployment_journal(
            logs.path(),
            client(&site.origin).deploy(root.path(), &target()),
        )
        .await?;
        assert_eq!(sessions.load(Ordering::SeqCst), 2);
        super::super::diagnostics::assert_retry_journal(
            logs.path(),
            super::super::DeploymentProvider::CloudflareWorkers,
            &[TOKEN, "synthetic-completion-jwt"],
        )
    }

    use super::*;
    use serde_json::json;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    const TOKEN: &str = "synthetic-cloudflare-token";

    fn client(origin: &str) -> CloudflareClient {
        let mut client = CloudflareClient::new(TOKEN).unwrap();
        client.endpoint = Url::parse(&format!("{origin}/api/")).unwrap();
        client.backoff = Duration::from_millis(1);
        client.verify_interval = Duration::from_millis(1);
        client.verify_attempts = 2;
        client.verification_url = Some(Url::parse(&format!("{origin}/")).unwrap());
        client
    }

    #[tokio::test]
    async fn local_preparation_errors_identify_the_directory_before_network_access() -> Result<()> {
        let requests = Arc::new(AtomicUsize::new(0));
        let captured = requests.clone();
        let site = crate::test::browser_tests::Site::new(move |request| {
            captured.fetch_add(1, Ordering::SeqCst);
            let _ = request.respond(tiny_http::Response::empty(500));
        })?;
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("missing-report");
        let error = client(&site.origin)
            .deploy(&root, &target())
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("Cannot prepare local Cloudflare deployment files"),
            "{message}"
        );
        assert!(message.contains(&root.display().to_string()), "{message}");
        assert!(!message.contains(TOKEN), "{message}");
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        assert!(!root.exists());
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn local_preparation_errors_identify_locked_files_before_network_access() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;

        let requests = Arc::new(AtomicUsize::new(0));
        let captured = requests.clone();
        let site = crate::test::browser_tests::Site::new(move |request| {
            captured.fetch_add(1, Ordering::SeqCst);
            let _ = request.respond(tiny_http::Response::empty(500));
        })?;
        let root = tempfile::tempdir()?;
        let path = root.path().join("index.html");
        std::fs::write(&path, "report")?;
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)?;
        let result = client(&site.origin).deploy(root.path(), &target()).await;
        drop(locked);

        let message = format!("{:#}", result.unwrap_err());
        assert!(
            message.contains("Cannot prepare local Cloudflare deployment files"),
            "{message}"
        );
        assert!(message.contains("index.html"), "{message}");
        assert!(!message.contains(TOKEN), "{message}");
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        assert_eq!(std::fs::read(&path)?, b"report");
        Ok(())
    }

    #[tokio::test]
    async fn private_and_preserved_routes_never_publish_unrequested_public_access() -> Result<()> {
        for (requested, exists, initially_enabled) in [
            (Some(false), false, false),
            (None, false, false),
            (None, true, false),
            (None, true, true),
        ] {
            let root = tempfile::tempdir()?;
            std::fs::write(root.path().join("index.html"), "report")?;
            let reads = Arc::new(AtomicUsize::new(0));
            let writes = Arc::new(AtomicUsize::new(0));
            let publications = Arc::new(AtomicUsize::new(0));
            let captured_reads = reads.clone();
            let captured_writes = writes.clone();
            let captured_publications = publications.clone();
            let site = crate::test::browser_tests::Site::new(move |mut request| {
                let path = request.url().to_owned();
                let method = request.method().as_str().to_owned();
                let result = if path.ends_with("/workers/subdomain") {
                    json!({"subdomain":"account"})
                } else if path.ends_with("/subdomain") && method == "GET" {
                    let initial = captured_reads.fetch_add(1, Ordering::SeqCst) == 0;
                    if !exists {
                        let _ = request.respond(
                            tiny_http::Response::from_string(
                                json!({"success":false,"errors":[{"code":10007}]}).to_string(),
                            )
                            .with_status_code(404),
                        );
                        return;
                    }
                    json!({"enabled":initial && initially_enabled,"previews_enabled":true})
                } else if path.ends_with("/subdomain") && method == "POST" {
                    assert_eq!(captured_publications.load(Ordering::SeqCst), 1);
                    let body: serde_json::Value =
                        serde_json::from_reader(request.as_reader()).unwrap();
                    assert_eq!(body, json!({"enabled":false,"previews_enabled":false}));
                    captured_writes.fetch_add(1, Ordering::SeqCst);
                    body
                } else if path.ends_with("/assets-upload-session") {
                    json!({"jwt":"cached","buckets":[]})
                } else {
                    assert_eq!(method, "PUT");
                    assert!(path.ends_with("/workers/scripts/report-worker"));
                    captured_publications.fetch_add(1, Ordering::SeqCst);
                    json!({"id":"report-worker","has_assets":true})
                };
                let _ = request.respond(tiny_http::Response::from_string(
                    json!({"success":true,"result":result}).to_string(),
                ));
            })?;
            let settings = CloudflareTarget {
                workers_dev: requested,
                ..target()
            };
            assert!(
                client(&site.origin)
                    .deploy(root.path(), &settings)
                    .await?
                    .is_none()
            );
            assert_eq!(publications.load(Ordering::SeqCst), 1);
            assert_eq!(
                writes.load(Ordering::SeqCst),
                usize::from(requested.is_some() || !exists)
            );
            assert_eq!(
                reads.load(Ordering::SeqCst),
                if requested.is_some() {
                    0
                } else if exists {
                    2
                } else {
                    1
                }
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn worker_scoped_token_publishes_and_verifies_without_changing_routes() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        for initially_public in [true, false] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let captured = requests.clone();
            let site = crate::test::browser_tests::Site::new(move |request| {
                let path = request.url().to_owned();
                let method = request.method().as_str().to_owned();
                if path.starts_with("/?regressify-verify=") {
                    assert!(
                        !request
                            .headers()
                            .iter()
                            .any(|h| h.field.equiv("Authorization"))
                    );
                    let _ =
                        request.respond(tiny_http::Response::from_string("report").with_header(
                            tiny_http::Header::from_bytes("Content-Type", "text/html").unwrap(),
                        ));
                    return;
                }
                let endpoint = path
                    .strip_prefix("/api/accounts/0123456789abcdef0123456789abcdef/workers/")
                    .unwrap();
                let mut calls = captured.lock().unwrap();
                calls.push(format!("{method} {endpoint}"));
                let result = match endpoint {
                    "scripts/report-worker/subdomain" => {
                        let enabled =
                            initially_public || calls.iter().any(|call| call.starts_with("PUT "));
                        json!({"enabled":enabled,"previews_enabled":false})
                    }
                    "subdomain" => {
                        let denied = json!({
                            "success":false,
                            "errors":[{"code":10000,"message":"Authentication error"}]
                        });
                        let _ = request.respond(
                            tiny_http::Response::from_string(denied.to_string())
                                .with_status_code(403),
                        );
                        return;
                    }
                    "workers/report-worker" => json!({
                        "name":"report-worker",
                        "subdomain":{"url":"https://report-worker.account.workers.dev","enabled":true}
                    }),
                    "scripts/report-worker/assets-upload-session" => {
                        json!({"jwt":"cached","buckets":[]})
                    }
                    "scripts/report-worker" => json!({"id":"report-worker","has_assets":true}),
                    _ => panic!("unexpected endpoint: {endpoint}"),
                };
                let _ = request.respond(tiny_http::Response::from_string(
                    json!({"success":true,"result":result}).to_string(),
                ));
            })?;
            let settings = CloudflareTarget {
                workers_dev: None,
                ..target()
            };
            assert_eq!(
                client(&site.origin).deploy(root.path(), &settings).await?,
                Some(format!("{}/", site.origin))
            );
            let mut expected = vec![
                "GET scripts/report-worker/subdomain",
                "POST scripts/report-worker/assets-upload-session",
                "PUT scripts/report-worker",
                "GET scripts/report-worker/subdomain",
            ];
            let lookup = if initially_public { 1 } else { expected.len() };
            expected.splice(
                lookup..lookup,
                ["GET subdomain", "GET workers/report-worker"],
            );
            assert_eq!(*requests.lock().unwrap(), expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn worker_scoped_lookup_only_follows_account_authentication_errors() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        for (status, errors, expected_requests) in [
            (401, json!([{"code":10000}]), 1),
            (404, json!([{"code":10007}]), 1),
            (403, json!([{"code":10007}]), 1),
            (403, json!([{"code":10000},{"code":10007}]), 1),
            (403, json!([{"code":10000}]), 2),
        ] {
            let requests = Arc::new(AtomicUsize::new(0));
            let captured = requests.clone();
            let site = crate::test::browser_tests::Site::new(move |request| {
                assert_eq!(request.method().as_str(), "GET");
                let endpoint = match captured.fetch_add(1, Ordering::SeqCst) {
                    0 => "/workers/subdomain",
                    1 => "/workers/workers/report-worker",
                    _ => panic!("unexpected extra lookup"),
                };
                assert!(request.url().ends_with(endpoint));
                let _ = request.respond(
                    tiny_http::Response::from_string(
                        json!({"success":false,"errors":errors}).to_string(),
                    )
                    .with_status_code(status),
                );
            })?;
            let error = client(&site.origin)
                .deploy(root.path(), &target())
                .await
                .unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(&format!("HTTP {status}")));
            assert_eq!(
                message.contains("register one in Cloudflare"),
                status == 404
            );
            assert_eq!(requests.load(Ordering::SeqCst), expected_requests);
        }
        Ok(())
    }

    #[test]
    fn worker_scoped_url_requires_the_selected_workers_exact_https_origin() -> Result<()> {
        let details = |name: &str, url: Option<&str>| WorkerDetails {
            name: name.into(),
            subdomain: WorkerSubdomain {
                url: url.map(String::from),
            },
        };
        let valid = "https://report.account.workers.dev/";
        assert_eq!(
            details("report", Some(valid))
                .public_url("report")?
                .as_str(),
            valid
        );
        assert!(details("other", Some(valid)).public_url("report").is_err());
        assert!(details("report", None).public_url("report").is_err());
        for url in [
            "http://report.account.workers.dev",
            "https://other.account.workers.dev",
            "https://report.account.workers.dev.example.org",
            "https://report.account.extra.workers.dev",
            "https://report.account@other.workers.dev",
            "https://report.account.workers.dev:8443/",
            "https://report.account.workers.dev/path",
            "https://report.account.workers.dev/?credential=secret",
        ] {
            let error = details("report", Some(url))
                .public_url("report")
                .unwrap_err();
            assert!(!format!("{error:#}").contains(url));
        }
        Ok(())
    }

    #[tokio::test]
    async fn preserve_routing_rejects_permission_and_malformed_responses_without_writes()
    -> Result<()> {
        for (status, response) in [
            (403, json!({"success":false,"errors":[{"code":10000}]})),
            (403, json!({"success":false,"errors":[{"code":10007}]})),
            (404, json!({"success":false,"errors":[{"code":10000}]})),
            (
                404,
                json!({"success":false,"errors":[{"code":10007},{"code":10000}]}),
            ),
            (200, json!({"success":true,"result":{"enabled":false}})),
            (
                200,
                json!({"success":true,"result":{"enabled":"false","previews_enabled":false}}),
            ),
        ] {
            let site = crate::test::browser_tests::Site::new(move |request| {
                assert_eq!(request.method().as_str(), "GET");
                assert!(request.url().ends_with("/scripts/report-worker/subdomain"));
                let _ = request.respond(
                    tiny_http::Response::from_string(response.to_string()).with_status_code(status),
                );
            })?;
            let root = tempfile::tempdir()?;
            std::fs::write(root.path().join("index.html"), "report")?;
            assert!(
                client(&site.origin)
                    .deploy(
                        root.path(),
                        &CloudflareTarget {
                            workers_dev: None,
                            ..target()
                        }
                    )
                    .await
                    .is_err()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn publication_and_route_identity_failures_are_not_reported_as_success() -> Result<()> {
        for mode in ["wrong-worker", "no-assets", "route-disabled", "route-error"] {
            let root = tempfile::tempdir()?;
            std::fs::write(root.path().join("index.html"), "report")?;
            let publications = Arc::new(AtomicUsize::new(0));
            let captured = publications.clone();
            let site = crate::test::browser_tests::Site::new(move |request| {
                let path = request.url();
                let result = if path.ends_with("/workers/subdomain") {
                    json!({"subdomain":"account"})
                } else if path.ends_with("/assets-upload-session") {
                    json!({"jwt":"cached","buckets":[]})
                } else if request.method().as_str() == "PUT" {
                    captured.fetch_add(1, Ordering::SeqCst);
                    json!({"id":if mode == "wrong-worker" { "other" } else { "report-worker" },"has_assets":mode != "no-assets"})
                } else {
                    assert!(path.ends_with("/subdomain"));
                    assert!(mode.starts_with("route-"));
                    if mode == "route-error" {
                        let _ = request.respond(
                            tiny_http::Response::from_string(
                                json!({"success":false,"errors":[{"code":10000}]}).to_string(),
                            )
                            .with_status_code(403),
                        );
                        return;
                    }
                    json!({"enabled":false,"previews_enabled":false})
                };
                let _ = request.respond(tiny_http::Response::from_string(
                    json!({"success":true,"result":result}).to_string(),
                ));
            })?;
            assert!(
                client(&site.origin)
                    .deploy(root.path(), &target())
                    .await
                    .is_err()
            );
            assert_eq!(publications.load(Ordering::SeqCst), 1);
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "creates, updates, and deletes a unique temporary Worker; requires explicit REGRESSIFY_ALLOW_CLOUDFLARE_TEMP=1 plus Cloudflare API token and Account ID"]
    async fn live_create_update_and_delete_temporary_worker() -> Result<()> {
        ensure!(
            std::env::var("REGRESSIFY_ALLOW_CLOUDFLARE_TEMP").as_deref() == Ok("1"),
            "Explicit temporary Worker test authorization is required"
        );
        let token = zeroize::Zeroizing::new(
            std::env::var("CLOUDFLARE_API_TOKEN").context("Set CLOUDFLARE_API_TOKEN")?,
        );
        let target = CloudflareTarget {
            account_id: std::env::var("CLOUDFLARE_ACCOUNT_ID")
                .context("Set CLOUDFLARE_ACCOUNT_ID")?,
            worker_name: format!("regressify-verify-{}", uuid::Uuid::new_v4().simple()),
            ..CloudflareTarget::default()
        };
        target.validate()?;
        let client = CloudflareClient::new(&token)?;
        let worker = format!(
            "accounts/{}/workers/scripts/{}",
            target.account_id, target.worker_name
        );
        let absent = client
            .get::<WorkerRoute>(&format!("{worker}/subdomain"))
            .await
            .err()
            .is_some_and(|error| {
                error
                    .downcast_ref::<ApiFailure>()
                    .is_some_and(|failure| failure.not_found)
            });
        ensure!(
            absent,
            "Could not confirm that the temporary Worker is absent; no publication attempted"
        );
        let verification = async {
            let root = tempfile::tempdir()?;
            std::fs::write(
                root.path().join("index.html"),
                "<!doctype html><title>Worker check</title><h1>Initial deployment</h1>",
            )?;
            std::fs::write(
                root.path().join("captions.vtt"),
                "WEBVTT\n\n00:00.000 --> 00:01.000\nVerified\n",
            )?;
            std::fs::write(root.path().join("data.json"), "{\"verified\":true}")?;
            std::fs::write(root.path().join("opaque.unknown"), "opaque bytes")?;
            let mut published = None;
            for attempt in 0..3 {
                if attempt == 1 {
                    std::fs::write(
                        root.path().join("index.html"),
                        "<!doctype html><title>Worker check</title><h1>Updated deployment</h1>",
                    )?;
                }
                let url = client
                    .deploy(root.path(), &target)
                    .await?
                    .context("Expected production publication URL")?;
                if let Some(previous) = &published {
                    ensure!(previous == &url, "Worker URL changed between deployments");
                }
                published = Some(url.clone());
                let route: WorkerRoute = client.get(&format!("{worker}/subdomain")).await?;
                ensure!(
                    route.enabled,
                    "Production workers.dev route was not enabled"
                );
                let manifest = Manifest::create(root.path(), deadline())?;
                for path in manifest.files.keys() {
                    let mut asset_url = Url::parse(&url)?;
                    asset_url.set_path(if path == "/index.html" { "/" } else { path });
                    asset_url
                        .query_pairs_mut()
                        .append_pair("verify", &uuid::Uuid::new_v4().to_string());
                    let response = client
                        .client
                        .get(asset_url)
                        .send()
                        .await
                        .map_err(network_failure)?;
                    ensure!(
                        response.status().is_success(),
                        "Published test asset is unavailable"
                    );
                    let expected_type = mime_type(path);
                    if expected_type == "application/null" {
                        ensure!(
                            response.headers().get("Content-Type").is_none(),
                            "Unknown asset MIME omission was not preserved"
                        );
                    } else {
                        ensure!(
                            response
                                .headers()
                                .get("Content-Type")
                                .and_then(|value| value.to_str().ok())
                                .and_then(|value| value.split(';').next())
                                == expected_type.split(';').next(),
                            "Published test asset has the wrong MIME type"
                        );
                    }
                    let expected = manifest.read_asset(&manifest.files[path].hash)?.1;
                    ensure!(
                        response_bytes(response, MAX_FILE_BYTES as usize).await? == expected,
                        "Published test asset differs from its source"
                    );
                }
                println!("Temporary Worker deployment {}/3 verified", attempt + 1);
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let delete_url = client.endpoint.join(&worker)?;
        let deletion = client
            .request::<serde_json::Value>(
                || {
                    Ok(client
                        .client
                        .delete(delete_url.clone())
                        .header(AUTHORIZATION, client.authorization.clone())
                        .timeout(client.read_timeout))
                },
                true,
            )
            .await;
        let removed = client
            .get::<WorkerRoute>(&format!("{worker}/subdomain"))
            .await
            .err()
            .is_some_and(|error| {
                error
                    .downcast_ref::<ApiFailure>()
                    .is_some_and(|failure| failure.not_found)
            });
        if !removed {
            if let Err(error) = &verification {
                eprintln!("Temporary Worker verification failed: {error:#}");
            }
            deletion.context("Temporary Worker cleanup failed")?;
            bail!(
                "Temporary Worker removal could not be confirmed: {}",
                target.worker_name
            );
        }
        println!("Temporary Worker cleanup confirmed");
        verification
    }

    #[tokio::test]
    async fn publication_diagnostics_distinguish_rejection_from_uncertain_outcomes() -> Result<()> {
        for (status, valid, rejected) in [
            (400, true, true),
            (403, true, true),
            (429, true, true),
            (408, true, false),
            (503, true, false),
            (200, false, false),
            (400, false, false),
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let captured = count.clone();
            let site = crate::test::browser_tests::Site::new(move |request| {
                captured.fetch_add(1, Ordering::SeqCst);
                let body = if valid {
                    json!({"success":false,"errors":[{"code":10016,"message":"Invalid Worker"}]})
                        .to_string()
                } else {
                    "<html>proxy error</html>".into()
                };
                let _ = request
                    .respond(tiny_http::Response::from_string(body).with_status_code(status));
            })?;
            let client = client(&site.origin);
            let error = client
                .request::<serde_json::Value>(
                    || Ok(client.client.put(client.endpoint.clone())),
                    false,
                )
                .await
                .err()
                .context("Expected publication failure")?;
            let error = publication_error(error).to_string();
            assert_eq!(error.contains("rejected publication"), rejected, "{error}");
            assert_eq!(error.contains("uncertain"), !rejected, "{error}");
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
        Ok(())
    }

    #[test]
    fn asset_hashes_invalidate_mime_changes_and_cover_static_web_formats() {
        assert_eq!(asset_hash(b"", "empty"), "3a198499e4549a4ccc0f62676814bb26");
        assert_ne!(
            asset_hash(b"WEBVTT\n", "captions.vtt"),
            hash_with_content_type(b"WEBVTT\n", "captions.vtt", "application/octet-stream")
        );
        for (extension, expected) in [
            ("htm", "text/html; charset=utf-8"),
            ("CJS", "text/javascript; charset=utf-8"),
            ("map", "application/json"),
            ("webmanifest", "application/manifest+json"),
            ("jsonld", "application/ld+json"),
            ("vtt", "text/vtt; charset=utf-8"),
            ("avif", "image/avif"),
            ("wasm", "application/wasm"),
            ("pdf", "application/pdf"),
            ("opus", "audio/ogg"),
            ("mov", "video/quicktime"),
            ("m3u8", "application/vnd.apple.mpegurl"),
            ("gltf", "model/gltf+json"),
            ("bin", "application/octet-stream"),
            ("unknown", "application/null"),
        ] {
            assert_eq!(mime_type(&format!("asset.{extension}")), expected);
        }
    }

    #[test]
    fn chunked_base64_hashes_match_whole_buffer_encoding_at_chunk_boundaries() {
        let mime = mime_type("bundle.js");
        for length in [0, 1, 2, 3, 4, 3070, 3071, 3072, 3073, 3074, 6144, 6145] {
            let bytes = (0..length)
                .map(|index| (index * 37 % 251) as u8)
                .collect::<Vec<_>>();
            let mut expected = Sha256::new();
            expected.update(STANDARD.encode(&bytes));
            expected.update(b"js\0");
            expected.update(mime);
            assert_eq!(
                asset_hash(&bytes, "bundle.js"),
                format!("{:x}", expected.finalize())[..32],
                "length {length}"
            );
        }
    }

    #[tokio::test]
    async fn single_asset_uploads_use_raw_bytes_and_keep_earlier_completion_tokens() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        std::fs::write(root.path().join("style.css"), "body {}")?;
        let manifest = Arc::new(Manifest::create(
            root.path(),
            Instant::now() + Duration::from_secs(30),
        )?);
        let expected = manifest.clone();
        let count = Arc::new(AtomicUsize::new(0));
        let captured = count.clone();
        let token = format!(
            "header.{}.signature",
            URL_SAFE_NO_PAD.encode(
                br#"{"wrangler_single_asset_uploads":true,"edge_kv_upload_concurrency":1}"#
            )
        );
        let expected_token = token.clone();
        let site = crate::test::browser_tests::Site::new(move |mut request| {
            assert_eq!(request.method().as_str(), "POST");
            let hash = request
                .url()
                .strip_prefix("/api/account/workers/assets/upload/")
                .unwrap();
            let (path, bytes) = expected.read_asset(hash).unwrap();
            assert!(request.headers().iter().any(|header| {
                header.field.equiv("Content-Type") && header.value.as_str() == mime_type(&path)
            }));
            assert!(request.headers().iter().any(|header| {
                header.field.equiv("Authorization")
                    && header.value.as_str() == format!("Bearer {expected_token}")
            }));
            let mut body = Vec::new();
            request.as_reader().read_to_end(&mut body).unwrap();
            assert_eq!(body, bytes);
            let result = if captured.fetch_add(1, Ordering::SeqCst) == 0 {
                json!({"jwt":"raw-completion"})
            } else {
                json!({})
            };
            let _ = request.respond(tiny_http::Response::from_string(
                json!({"success":true,"result":result}).to_string(),
            ));
        })?;
        let buckets = vec![manifest.contents.keys().cloned().collect()];
        let completion = client(&site.origin)
            .upload_assets_bounded(manifest, buckets, "account", bearer(&token)?, 1, 7)
            .await?;
        assert_eq!(completion.as_str(), "raw-completion");
        assert_eq!(count.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[test]
    fn upload_mode_concurrency_and_timeouts_are_bounded() {
        for token in [
            "",
            "opaque-token",
            "header.invalid.signature",
            "header.e30.signature",
        ] {
            assert!(!single_asset_upload(token));
            assert_eq!(upload_concurrency(token), 3);
        }
        for claim in [json!(true), json!(false), json!("true"), json!(null)] {
            for (hint, expected) in [
                (json!(null), 8),
                (json!(0), 8),
                (json!(1), 1),
                (json!(4), 4),
                (json!(99), 8),
                (json!(-1), 8),
            ] {
                let token = format!(
                    "header.{}.signature",
                    URL_SAFE_NO_PAD.encode(
                        serde_json::to_vec(&json!({
                            "wrangler_single_asset_uploads":claim,
                            "edge_kv_upload_concurrency":hint,
                        }))
                        .unwrap()
                    )
                );
                assert_eq!(single_asset_upload(&token), claim == true);
                assert_eq!(
                    upload_concurrency(&token),
                    if claim == true { expected } else { 3 }
                );
            }
        }
        assert_eq!(upload_timeout(0), Duration::from_secs(180));
        assert_eq!(upload_timeout(64 * 1024), Duration::from_secs(181));
        assert_eq!(upload_timeout(u64::MAX), Duration::from_secs(1800));
    }

    #[test]
    fn retry_backoff_jitters_within_its_window_and_stays_exact_when_too_short() {
        assert_eq!(jittered_backoff(Duration::ZERO, 3), Duration::ZERO);
        assert_eq!(
            jittered_backoff(Duration::from_millis(1), 1),
            Duration::from_millis(2)
        );
        for attempt in 0..5 {
            let minimum = Duration::from_secs(1) * (1 << attempt);
            let maximum = minimum + minimum / 4;
            let delays = (0..32)
                .map(|_| jittered_backoff(Duration::from_secs(1), attempt))
                .collect::<Vec<_>>();
            assert!(
                delays
                    .iter()
                    .all(|delay| (minimum..=maximum).contains(delay))
            );
            assert!(delays.iter().any(|delay| *delay != delays[0]), "{delays:?}");
        }
        assert_eq!(
            jittered_backoff(Duration::MAX, 10),
            Duration::MAX,
            "a huge delay saturates instead of overflowing"
        );
    }

    #[test]
    fn upload_progress_is_always_reported_for_batches_and_sparse_for_single_assets() {
        assert!((1..=40).all(|done| reports_upload_progress(false, done, 40)));
        assert!((1..=8).all(|done| reports_upload_progress(true, done, 8)));
        let reported = (1..=120)
            .filter(|done| reports_upload_progress(true, *done, 120))
            .collect::<Vec<_>>();
        assert_eq!(reported, [1, 25, 50, 75, 100, 120]);
    }

    #[tokio::test]
    async fn upload_progress_counts_completions_when_batches_finish_out_of_order() -> Result<()> {
        use crate::diagnostics::{
            journal::JournalReader,
            record::{Field, FieldValue, OperationKind, Outcome},
            runtime,
        };
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        std::fs::write(root.path().join("style.css"), "body {}")?;
        std::fs::write(root.path().join("app.js"), "run()")?;
        let manifest = Arc::new(Manifest::create(
            root.path(),
            Instant::now() + Duration::from_secs(30),
        )?);
        let hashes = manifest.contents.keys().cloned().collect::<Vec<_>>();
        assert_eq!(hashes.len(), 3);
        let buckets = hashes.iter().map(|hash| vec![hash.clone()]).collect();
        let token = format!(
            "header.{}.signature",
            URL_SAFE_NO_PAD.encode(
                br#"{"wrangler_single_asset_uploads":true,"edge_kv_upload_concurrency":2}"#
            )
        );
        // Two uploads run at once and the first one's response is held. The client creates the
        // third upload only after the second has finished and been counted, so the third request
        // is the client's own signal to release the first: the second always completes first,
        // with no sleeping, and a start-order count would report it as 2/3.
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new(Some(gate));
        let released = Arc::new(AtomicBool::new(false));
        let signaled = released.clone();
        let (first, last) = (hashes[0].clone(), hashes[2].clone());
        let site = crate::test::browser_tests::Site::new(move |request| {
            let url = request.url().to_owned();
            if url.ends_with(&first) {
                // Handlers run serially, so the held response is sent from its own thread.
                let gate = gate.lock().unwrap().take().unwrap();
                let signaled = signaled.clone();
                std::thread::spawn(move || {
                    let released = gate.recv_timeout(Duration::from_secs(30)).is_ok();
                    signaled.store(released, Ordering::SeqCst);
                    let body = json!({"success":true,"result":{"jwt":"completion"}}).to_string();
                    let _ = request.respond(tiny_http::Response::from_string(body));
                });
            } else {
                let body = json!({"success":true,"result":{}}).to_string();
                let _ = request.respond(tiny_http::Response::from_string(body));
                if url.ends_with(&last) {
                    let _ = release.send(());
                }
            }
        })?;
        let workspace = tempfile::tempdir()?;
        let operation = runtime::Operation::start(
            workspace.path(),
            OperationKind::Deployment,
            None,
            None,
            None,
        );
        let upload = runtime::scope(Some(operation.context()), async {
            client(&site.origin)
                .upload_assets_bounded(manifest, buckets, "account", bearer(&token)?, 2, 1024)
                .await
        })
        .await;
        let reference = operation.finish(Outcome::Success).await;
        assert_eq!(upload?.as_str(), "completion");
        assert!(
            released.load(Ordering::SeqCst),
            "the third upload never started while the first response was still held"
        );
        let mut progress = Vec::new();
        JournalReader::open(workspace.path(), &reference.operation_id)?.visit(|record| {
            if let Some(FieldValue::Identity(identity)) = record.fields.get(&Field::Artifact)
                && identity
                    .as_str()
                    .starts_with("Cloudflare accepted asset batch")
            {
                progress.push(identity.as_str().to_owned());
            }
        })?;
        assert_eq!(
            progress,
            [
                "Cloudflare accepted asset batch 1/3",
                "Cloudflare accepted asset batch 2/3",
                "Cloudflare accepted asset batch 3/3"
            ],
            "progress must count completions, not the position of the bucket that finished"
        );
        Ok(())
    }

    #[tokio::test]
    async fn missing_worker_is_created_and_its_public_route_is_enabled() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        let published = Arc::new(AtomicUsize::new(0));
        let routed = Arc::new(AtomicUsize::new(0));
        let captured_published = published.clone();
        let captured_routed = routed.clone();
        let site = crate::test::browser_tests::Site::new(move |mut request| {
            let path = request.url().to_owned();
            let method = request.method().as_str().to_owned();
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let value = if path.ends_with("/workers/subdomain") {
                json!({"subdomain":"account"})
            } else if path.ends_with("/settings")
                || (path.ends_with("/subdomain") && method == "GET")
            {
                let _ = request.respond(
                    tiny_http::Response::from_string(
                        json!({"success":false,"errors":[{"code":10007,"message":"Worker not found"}]}).to_string(),
                    )
                    .with_status_code(404),
                );
                return;
            } else if path.ends_with("/assets-upload-session") {
                json!({"jwt":"cached-completion-token","buckets":[]})
            } else if method == "PUT" {
                assert!(path.ends_with("/workers/scripts/report-worker"));
                assert!(body.contains("cached-completion-token"));
                captured_published.fetch_add(1, Ordering::SeqCst);
                json!({"id":"report-worker","has_assets":true})
            } else if path.ends_with("/subdomain") && method == "POST" {
                assert_eq!(captured_published.load(Ordering::SeqCst), 1);
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&body).unwrap(),
                    json!({"enabled":true})
                );
                captured_routed.fetch_add(1, Ordering::SeqCst);
                json!({"enabled":true,"previews_enabled":false})
            } else {
                assert!(path.starts_with("/?regressify-verify="));
                assert_eq!(captured_routed.load(Ordering::SeqCst), 1);
                let _ = request.respond(
                    tiny_http::Response::from_string("report").with_header(
                        tiny_http::Header::from_bytes("Content-Type", "text/html; charset=utf-8")
                            .unwrap(),
                    ),
                );
                return;
            };
            let _ = request.respond(tiny_http::Response::from_string(
                json!({"success":true,"result":value}).to_string(),
            ));
        })?;
        assert_eq!(
            client(&site.origin).deploy(root.path(), &target()).await?,
            Some(format!("{}/", site.origin))
        );
        assert_eq!(published.load(Ordering::SeqCst), 1);
        assert_eq!(routed.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn cached_deployment_publishes_metadata_without_uploading_assets() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        std::fs::write(root.path().join("_headers"), "/*\n  X-Robots-Tag: noindex")?;
        std::fs::write(root.path().join("_redirects"), "/suites/* /index.html 200")?;
        let methods = Arc::new(Mutex::new(Vec::new()));
        let captured = methods.clone();
        let site = crate::test::browser_tests::Site::new(move |mut request| {
            let path = request.url().to_owned();
            let method = request.method().as_str().to_owned();
            captured
                .lock()
                .unwrap()
                .push((method.clone(), path.clone()));
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let value = if path.ends_with("/settings") {
                json!({})
            } else if path.ends_with("/workers/subdomain") {
                json!({"subdomain":"account"})
            } else if path.ends_with("/subdomain") {
                json!({"enabled":true})
            } else if path.ends_with("/assets-upload-session") {
                let manifest: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(manifest["manifest"].as_object().unwrap().len(), 1);
                assert_eq!(manifest["manifest"]["/index.html"]["size"], 6);
                json!({"jwt":"cached-completion-token","buckets":[]})
            } else if method == "PUT" {
                assert!(body.contains("cached-completion-token"));
                assert!(body.contains("X-Robots-Tag: noindex"));
                assert!(body.contains("/suites/* / 200"));
                assert!(body.contains("\"not_found_handling\":\"none\""));
                assert!(!body.contains("main_module"));
                json!({"id":"report-worker","has_assets":true})
            } else {
                assert!(path.starts_with("/?regressify-verify="));
                assert!(
                    !request
                        .headers()
                        .iter()
                        .any(|header| header.field.equiv("Authorization"))
                );
                let _ = request.respond(
                    tiny_http::Response::from_string("report").with_header(
                        tiny_http::Header::from_bytes("Content-Type", "text/html; charset=utf-8")
                            .unwrap(),
                    ),
                );
                return;
            };
            let _ = request.respond(tiny_http::Response::from_string(
                json!({"success":true,"result":value}).to_string(),
            ));
        })?;
        let mut stats = super::super::DeploymentStats::default();
        assert_eq!(
            client(&site.origin)
                .deploy_with_stats(
                    root.path(),
                    &target(),
                    super::super::Keeping::files(&super::super::KeptFiles::new()),
                    &mut stats,
                )
                .await?,
            Some(format!("{}/", site.origin))
        );
        assert_eq!(stats.file_count, 1);
        assert_eq!(stats.original_bytes, 6);
        assert_eq!(stats.total_bytes, 6);
        let methods = methods.lock().unwrap();
        assert_eq!(
            methods
                .iter()
                .filter(|(method, _)| method == "POST")
                .count(),
            2
        );
        assert_eq!(
            methods.iter().filter(|(method, _)| method == "PUT").count(),
            1
        );
        assert_eq!(methods.len(), 5);
        Ok(())
    }

    #[tokio::test]
    async fn azure_access_policies_are_rejected_before_api_requests() -> Result<()> {
        let requests = Arc::new(AtomicUsize::new(0));
        let captured = requests.clone();
        let site = crate::test::browser_tests::Site::new(move |request| {
            captured.fetch_add(1, Ordering::SeqCst);
            let _ = request.respond(
                tiny_http::Response::from_string(
                    json!({"success":false,"errors":[{"code":10000}]}).to_string(),
                )
                .with_status_code(403),
            );
        })?;
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        for policy in [
            json!({"auth":{}}),
            json!({"networking":{}}),
            json!({"routes":[{"route":"/*","allowedRoles":["authenticated"]}]}),
        ] {
            std::fs::write(
                root.path().join("staticwebapp.config.json"),
                serde_json::to_vec(&policy)?,
            )?;
            let error = client(&site.origin)
                .deploy(root.path(), &target())
                .await
                .err()
                .context("Expected restriction rejection")?;
            assert!(
                error.to_string().contains("Azure access restrictions"),
                "{error}"
            );
            assert_eq!(requests.load(Ordering::SeqCst), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn invalid_routes_and_unknown_hashes_fail_before_publication() -> Result<()> {
        for mode in ["unsafe-subdomain", "unknown-hash"] {
            let root = tempfile::tempdir()?;
            std::fs::write(root.path().join("index.html"), "report")?;
            let writes = Arc::new(AtomicUsize::new(0));
            let captured = writes.clone();
            let site = crate::test::browser_tests::Site::new(move |request| {
                let path = request.url();
                if request.method().as_str() == "PUT" || path.contains("assets/upload?") {
                    captured.fetch_add(1, Ordering::SeqCst);
                }
                let value = if path.ends_with("/settings") {
                    json!({})
                } else if path.ends_with("/workers/subdomain") {
                    json!({"subdomain":if mode == "unsafe-subdomain" { "attacker.invalid/" } else { "account" }})
                } else if path.ends_with("/subdomain") {
                    json!({"enabled":mode != "disabled"})
                } else {
                    json!({"jwt":"session-token","buckets":[["0".repeat(32)]]})
                };
                let _ = request.respond(tiny_http::Response::from_string(
                    json!({"success":true,"result":value}).to_string(),
                ));
            })?;
            assert!(
                client(&site.origin)
                    .deploy(root.path(), &target())
                    .await
                    .is_err()
            );
            assert_eq!(writes.load(Ordering::SeqCst), 0);
        }
        Ok(())
    }

    // Different paths can still serve the previous Worker after the sampled files have
    // converged. Retry only the stale read, never publication or a failed header assertion.
    async fn live_report_headers(
        client: &CloudflareClient,
        url: Url,
        expected: Option<(&str, &Asset)>,
    ) -> Result<reqwest::header::HeaderMap> {
        for attempt in 0..client.verify_attempts {
            let response = client
                .client
                .get(url.clone())
                .timeout(Duration::from_secs(120))
                .send()
                .await
                .map_err(network_failure)?;
            let status = response.status();
            let headers = response.headers().clone();
            if status == reqwest::StatusCode::NOT_FOUND {
                if expected.is_none() {
                    return Ok(headers);
                }
            } else {
                ensure!(
                    status.is_success(),
                    "Unexpected Cloudflare report status: {status}"
                );
                if let Some((path, asset)) = expected {
                    let bytes = response_bytes(response, MAX_FILE_BYTES as usize).await?;
                    if bytes.len() as u64 == asset.size && asset_hash(&bytes, path) == asset.hash {
                        return Ok(headers);
                    }
                }
            }
            if attempt + 1 < client.verify_attempts {
                tokio::time::sleep(client.verify_interval).await;
            }
        }
        if expected.is_some() {
            bail!("Published asset or deep link did not match the staged report");
        }
        bail!("Missing assets or hosting policies must return 404")
    }

    #[tokio::test]
    async fn live_report_checks_wait_for_fresh_bytes_but_reject_persistent_mismatches() -> Result<()>
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let captured = calls.clone();
        let site = crate::test::browser_tests::Site::new(move |request| {
            let response = match captured.fetch_add(1, Ordering::SeqCst) {
                1 => tiny_http::Response::from_string("report").with_header(
                    tiny_http::Header::from_bytes("X-Content-Type-Options", "nosniff").unwrap(),
                ),
                3 => tiny_http::Response::from_string("").with_status_code(404),
                _ => tiny_http::Response::from_string("stale!"),
            };
            let _ = request.respond(response);
        })?;
        let client = client(&site.origin);
        let asset = Asset {
            hash: asset_hash(b"report", "/index.html"),
            size: 6,
        };
        let expected = Some(("/index.html", &asset));
        let url = Url::parse(&site.origin)?;
        let headers = live_report_headers(&client, url.clone(), expected).await?;
        assert_eq!(headers["X-Content-Type-Options"], "nosniff");
        live_report_headers(&client, url.join("missing")?, None).await?;
        assert!(live_report_headers(&client, url, expected).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "publishes CLOUDFLARE_REPORT_ROOT twice; requires API token, Account ID, Worker name, suite IDs and expected URL; replaces Worker assets"]
    async fn live_publish_cloudflare_reports() -> Result<()> {
        let token = zeroize::Zeroizing::new(
            std::env::var("CLOUDFLARE_API_TOKEN").context("Set CLOUDFLARE_API_TOKEN")?,
        );
        let target = CloudflareTarget {
            account_id: std::env::var("CLOUDFLARE_ACCOUNT_ID")
                .context("Set CLOUDFLARE_ACCOUNT_ID")?,
            worker_name: std::env::var("CLOUDFLARE_WORKER_NAME")
                .context("Set CLOUDFLARE_WORKER_NAME")?,
            workers_dev: None,
            ..CloudflareTarget::default()
        };
        target.validate()?;
        let expected_url = std::env::var("CLOUDFLARE_EXPECTED_URL")
            .context("Set CLOUDFLARE_EXPECTED_URL to authorize the destination")?;
        let output = PathBuf::from(
            std::env::var_os("CLOUDFLARE_REPORT_ROOT").context("Set CLOUDFLARE_REPORT_ROOT")?,
        );
        let suites = std::env::var("CLOUDFLARE_SUITE_IDS")
            .context("Set CLOUDFLARE_SUITE_IDS to comma-separated selected suite IDs")?
            .split(',')
            .map(|value| value.trim().to_string())
            .collect::<Vec<_>>();
        for suite in &suites {
            super::super::validate_suite_id(suite)?;
        }
        let client = CloudflareClient::new(&token)?;
        let account = format!("accounts/{}", target.account_id);
        let worker = format!("{account}/workers/scripts/{}", target.worker_name);
        let (route, _) = client
            .route_configuration(&worker, target.workers_dev)
            .await?;
        ensure!(route.enabled, "Expected an existing public Worker");
        let url = client
            .public_worker_url(&account, &target.worker_name)
            .await?;
        ensure!(
            url.as_str() == expected_url,
            "Cloudflare target does not match the explicitly authorized public URL"
        );
        let workspace =
            crate::config::load_workspace_config(Path::new(env!("CARGO_MANIFEST_DIR")))?;
        crate::snapshot::generate_site(
            &output,
            &suites,
            &crate::cli::args::SnapshotArgs {
                test_suite: suites.clone(),
                title: None,
                heading: None,
                subheading: None,
            },
            &workspace,
        )?;
        let directory = tempfile::tempdir()?;
        let staging = directory.path().join("report");
        super::super::stage_reports(&output, &suites, &staging)?;
        let manifest = Manifest::create(&staging, deadline())?;
        let mut published = String::new();
        for attempt in 1..=2 {
            published = client
                .deploy(&staging, &target)
                .await?
                .context("Expected a public Cloudflare deployment URL")?;
            ensure!(
                published == expected_url,
                "Published URL differs from the authorized destination"
            );
            println!("Live Cloudflare deployment {attempt}/2 verified: {published}");
        }
        let base = Url::parse(&published)?;
        stream::iter(manifest.files.iter())
            .map(|(path, asset)| {
                let client = &client;
                let mut url = base.clone();
                async move {
                    url.set_path(if path == "/index.html" { "/" } else { path });
                    let headers = live_report_headers(client, url, Some((path, asset))).await?;
                    ensure!(
                        headers
                            .get("X-Content-Type-Options")
                            .and_then(|value| value.to_str().ok())
                            == Some("nosniff"),
                        "Published security headers are missing"
                    );
                    // Only content-versioned directories are immutable; the entry page, status,
                    // and deployment state revalidate whatever their extension.
                    let versioned = [
                        "/_snapshot/assets/",
                        "/_snapshot/data/",
                        "/_snapshot/images/",
                    ]
                    .iter()
                    .any(|directory| path.starts_with(directory));
                    ensure!(
                        headers
                            .get("Cache-Control")
                            .and_then(|value| value.to_str().ok())
                            .is_some_and(|value| value.contains("immutable") == versioned),
                        "Published cache policy does not match the file's role"
                    );
                    Ok::<_, anyhow::Error>(())
                }
            })
            .buffer_unordered(4)
            .try_collect::<Vec<_>>()
            .await?;
        // Capture routes end with the image filename but serve the entry page, which must
        // revalidate so a later deployment is visible without a forced reload.
        for suite in &suites {
            for route in [
                vec!["suites", suite.as_str()],
                vec!["suites", suite.as_str(), "images", "page_desktop.png"],
            ] {
                let mut url = base.clone();
                url.path_segments_mut()
                    .map_err(|_| anyhow!("Invalid public URL"))?
                    .extend(route);
                let headers = live_report_headers(
                    &client,
                    url,
                    Some(("index.html", &manifest.files["/index.html"])),
                )
                .await?;
                ensure!(
                    headers
                        .get("Cache-Control")
                        .and_then(|value| value.to_str().ok())
                        == Some("no-cache"),
                    "Suite deep links must revalidate the report application"
                );
            }
        }
        for path in [
            "_snapshot/data/missing.json",
            "_snapshot/images/missing.png",
            "_headers",
            "_redirects",
        ] {
            live_report_headers(&client, base.join(path)?, None).await?;
        }
        println!(
            "Verified {} public report assets, suite deep links, security/cache headers, and missing-file 404s",
            manifest.files.len()
        );
        Ok(())
    }

    #[tokio::test]
    async fn upload_batches_use_session_authorization_and_verified_base64() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        let manifest = Arc::new(Manifest::create(root.path(), deadline())?);
        let hash = manifest.files["/index.html"].hash.clone();
        let expected_hash = hash.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let captured = calls.clone();
        let site = crate::test::browser_tests::Site::new(move |mut request| {
            assert_eq!(
                request.url(),
                "/api/accounts/test/workers/assets/upload?base64=true"
            );
            assert_eq!(request.method().as_str(), "POST");
            assert!(
                request
                    .headers()
                    .iter()
                    .any(|header| header.field.equiv("Authorization")
                        && header.value.as_str() == "Bearer upload-session-token")
            );
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            assert!(body.contains(&expected_hash));
            assert!(body.contains("cmVwb3J0"));
            assert!(body.contains("text/html; charset=utf-8"));
            let attempt = captured.fetch_add(1, Ordering::SeqCst);
            let response = if attempt == 0 {
                tiny_http::Response::from_string(
                    json!({"success":false,"errors":[{"code":10000,"message":TOKEN}]}).to_string(),
                )
                .with_status_code(503)
            } else {
                tiny_http::Response::from_string(
                    json!({"success":true,"result":{"jwt":"completion-token"}}).to_string(),
                )
                .with_status_code(201)
            };
            let _ = request.respond(response);
        })?;
        let token = client(&site.origin)
            .upload_assets(
                manifest,
                vec![vec![hash]],
                "accounts/test",
                bearer("upload-session-token")?,
            )
            .await?;
        assert_eq!(token.as_str(), "completion-token");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn api_retries_are_bounded_and_failures_do_not_echo_secrets() -> Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let captured = calls.clone();
        let site = crate::test::browser_tests::Site::new(move |request| {
            captured.fetch_add(1, Ordering::SeqCst);
            let _ = request.respond(tiny_http::Response::from_string(json!({"success":false,"errors":[{"code":10000,"message":format!("{TOKEN} upload-session-token completion-token https://private.invalid/?secret=hidden")}]}).to_string()).with_status_code(503));
        })?;
        let client = client(&site.origin);
        let url = client.endpoint.join("test")?;
        let error = client
            .request_protected::<WorkerRoute>(
                || {
                    Ok(client
                        .client
                        .get(url.clone())
                        .header(AUTHORIZATION, client.authorization.clone()))
                },
                true,
                &["upload-session-token", "completion-token"],
            )
            .await
            .err()
            .context("Expected failure")?;
        let message = format!("{error:#}");
        assert!(message.contains("10000"));
        for secret in [TOKEN, "upload-session-token", "completion-token", "hidden"] {
            assert!(!message.contains(secret));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        let url = client.endpoint.join("publish")?;
        assert!(
            client
                .request::<WorkerRoute>(|| Ok(client.client.put(url.clone())), false)
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 7);
        Ok(())
    }

    #[tokio::test]
    async fn permanent_failures_and_oversized_bodies_are_not_retried() -> Result<()> {
        for mode in ["authentication", "redirect", "malformed", "oversized"] {
            let requests = Arc::new(AtomicUsize::new(0));
            let captured = requests.clone();
            let site = crate::test::browser_tests::Site::new(move |request| {
                captured.fetch_add(1, Ordering::SeqCst);
                let (status, body) = match mode {
                    "authentication" => (
                        403,
                        json!({"success":false,"errors":[{"code":10000,"message":TOKEN}]})
                            .to_string(),
                    ),
                    "redirect" => (302, String::new()),
                    "malformed" => (200, TOKEN.to_string()),
                    _ => (200, "x".repeat(MAX_RESPONSE_BYTES + 1)),
                };
                let _ = request.respond(
                    tiny_http::Response::from_string(body)
                        .with_status_code(status)
                        .with_header(
                            tiny_http::Header::from_bytes("Location", "https://untrusted.invalid/")
                                .unwrap(),
                        ),
                );
            })?;
            let error = client(&site.origin)
                .get::<WorkerRoute>("test")
                .await
                .err()
                .context("Expected failure")?;
            assert!(!format!("{error:#}").contains(TOKEN));
            assert_eq!(requests.load(Ordering::SeqCst), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn upload_credentials_are_redacted_before_diagnostic_truncation() -> Result<()> {
        let secret = "sensitive-upload-secret".repeat(10);
        let echoed = secret.clone();
        let site = crate::test::browser_tests::Site::new(move |request| {
            let body = json!({"success":false,"errors":[{"code":10000,"message":format!("{}{echoed}", "x".repeat(2020))}]}).to_string();
            let _ = request.respond(tiny_http::Response::from_string(body).with_status_code(403));
        })?;
        let client = client(&site.origin);
        let url = client.endpoint.join("test")?;
        let authorization = bearer(&secret)?;
        let error = client
            .request::<WorkerRoute>(
                || {
                    Ok(client
                        .client
                        .get(url.clone())
                        .header(AUTHORIZATION, authorization.clone()))
                },
                false,
            )
            .await
            .err()
            .context("Expected failure")?;
        assert!(!error.to_string().contains("sensitive-upload"));
        Ok(())
    }

    #[tokio::test]
    async fn api_errors_report_redacted_nested_causes_without_doubled_punctuation() -> Result<()> {
        let secret = "nested-cause-secret-token";
        for (chain, expected) in [
            (
                json!([
                    {"code":9109,"message":format!("Invalid token {secret}.")},
                    {"code":null,"message":"Second cause"},
                    "not an object",
                ]),
                "codes: 10000, 9109; request ID: ray-1): Generic failure; Invalid token [redacted]; Second cause. Check the API",
            ),
            (
                json!("unexpected shape"),
                "codes: 10000; request ID: ray-1): Generic failure. Check the API",
            ),
            (
                json!(null),
                "codes: 10000; request ID: ray-1): Generic failure. Check the API",
            ),
        ] {
            let body = json!({
                "success":false,
                "errors":[{"code":10000,"message":"Generic failure.","error_chain":chain}],
            })
            .to_string();
            let message = forbidden_error(body, secret).await?.to_string();
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains(secret), "{message}");
            assert!(!message.contains(".."), "{message}");
        }
        Ok(())
    }

    /// Answers one request with a 403 carrying `body` and returns the client's error.
    async fn forbidden_error(body: String, secret: &str) -> Result<anyhow::Error> {
        let site = crate::test::browser_tests::Site::new(move |request| {
            let _ = request.respond(
                tiny_http::Response::from_string(body.clone())
                    .with_status_code(403)
                    .with_header(tiny_http::Header::from_bytes("cf-ray", "ray-1").unwrap()),
            );
        })?;
        let client = client(&site.origin);
        let url = client.endpoint.join("test")?;
        let authorization = bearer(secret)?;
        client
            .request::<WorkerRoute>(
                || {
                    Ok(client
                        .client
                        .get(url.clone())
                        .header(AUTHORIZATION, authorization.clone()))
                },
                false,
            )
            .await
            .err()
            .context("Expected failure")
    }

    #[tokio::test]
    async fn api_errors_stay_confirmed_rejections_when_the_error_chain_is_too_deep_to_parse()
    -> Result<()> {
        let deep = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        for (chain, expected) in [
            (
                deep(200),
                "codes: 10000; request ID: ray-1): Generic failure. Check the API",
            ),
            (
                // Far beyond serde_json's recursion limit, and must not overflow the stack.
                deep(100_000),
                "codes: 10000; request ID: ray-1): Generic failure. Check the API",
            ),
            (
                // Only the unparseable cause is dropped; its siblings still explain the failure.
                format!(
                    r#"[{{"code":9109,"message":"Invalid token"}},{},{{"code":9110,"message":"Third cause"}}]"#,
                    deep(200)
                ),
                "codes: 10000, 9109, 9110; request ID: ray-1): Generic failure; Invalid token; Third cause. Check the API",
            ),
        ] {
            let body = format!(
                r#"{{"success":false,"errors":[{{"code":10000,"message":"Generic failure.","error_chain":{chain}}}]}}"#
            );
            let error = forbidden_error(body, "deep-chain-secret").await?;
            let message = error.to_string();
            assert!(message.contains(expected), "{message}");
            assert!(
                error
                    .downcast_ref::<ApiFailure>()
                    .is_some_and(|failure| failure.rejected),
                "{message}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn long_causes_do_not_push_later_top_level_messages_out_of_the_detail_budget()
    -> Result<()> {
        let body = json!({
            "success":false,
            "errors":[
                {"code":10000,"message":"First failure","error_chain":[{"code":9109,"message":"c".repeat(3000)}]},
                {"code":10001,"message":"Second failure"},
            ],
        })
        .to_string();
        let message = forbidden_error(body, "budget-secret").await?.to_string();
        assert!(
            message.contains(
                "codes: 10000, 10001, 9109; request ID: ray-1): First failure; Second failure; ccc"
            ),
            "{message}"
        );
        assert!(message.contains("... Check the API"), "{message}");
        Ok(())
    }

    #[tokio::test]
    async fn deployment_deadline_stops_waiting_for_provider_headers() -> Result<()> {
        let requests = Arc::new(AtomicUsize::new(0));
        let captured = requests.clone();
        let site = crate::test::browser_tests::Site::new(move |request| {
            captured.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(1));
            let _ = request.respond(tiny_http::Response::empty(500));
        })?;
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        let mut client = client(&site.origin);
        client.deadline = Duration::from_millis(250);
        let error = tokio::time::timeout(
            Duration::from_secs(3),
            client.deploy(root.path(), &target()),
        )
        .await?
        .err()
        .context("Expected deadline")?;
        assert!(error.to_string().contains("exceeded its deadline"));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn publication_verifies_bytes_and_never_forwards_credentials() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        std::fs::write(root.path().join("site.css"), "body{}")?;
        let manifest = Arc::new(Manifest::create(root.path(), deadline())?);
        let paths = Arc::new(Mutex::new(Vec::new()));
        let captured = paths.clone();
        let site = crate::test::browser_tests::Site::new(move |request| {
            assert!(
                !request
                    .headers()
                    .iter()
                    .any(|header| header.field.equiv("Authorization"))
            );
            captured.lock().unwrap().push(request.url().to_owned());
            let css = request.url().starts_with("/site.css?");
            let response = tiny_http::Response::from_string(if css { "body{}" } else { "report" })
                .with_header(
                    tiny_http::Header::from_bytes(
                        "Content-Type",
                        if css {
                            "text/css; charset=utf-8"
                        } else {
                            "text/html; charset=utf-8"
                        },
                    )
                    .unwrap(),
                );
            let _ = request.respond(response);
        })?;
        client(&site.origin)
            .verify_publication(&Url::parse(&site.origin)?, manifest, "auto-trailing-slash")
            .await?;
        assert_eq!(paths.lock().unwrap().len(), 2);
        assert!(worker_url("worker", "bad.example").is_err());
        assert!(worker_url("worker", "user@attacker").is_err());
        assert_eq!(
            worker_url("report", "account")?.as_str(),
            "https://report.account.workers.dev/"
        );
        Ok(())
    }

    fn target() -> CloudflareTarget {
        CloudflareTarget {
            account_id: "0123456789abcdef0123456789abcdef".into(),
            worker_name: "report-worker".into(),
            ..CloudflareTarget::default()
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    #[test]
    fn suite_rewrites_use_cloudflare_canonical_html_without_a_catch_all() {
        assert_eq!(
            cloudflare_redirects(
                include_str!("../../snapshot/data/_redirects"),
                "auto-trailing-slash"
            ),
            "/suites/* / 200"
        );
        assert_eq!(
            cloudflare_redirects(
                "# comment\n/suites/* /index.html 200\n/old /new 301",
                "auto-trailing-slash"
            ),
            "# comment\n/suites/* / 200\n/old /new 301"
        );
        assert_eq!(cloudflare_redirects("", "auto-trailing-slash"), "");
        assert_eq!(
            cloudflare_redirects("/suites/* /index.html 200", "none"),
            "/suites/* /index.html 200"
        );
    }

    #[test]
    fn target_and_token_validation() -> Result<()> {
        target().validate()?;
        for invalid in [
            "",
            "account",
            "../0123456789abcdef0123456789ab",
            "0123456789abcdef0123456789abcdeg",
        ] {
            assert!(
                CloudflareTarget {
                    account_id: invalid.into(),
                    ..target()
                }
                .validate()
                .is_err()
            );
        }
        for invalid in [
            "",
            "../worker",
            "-worker",
            "worker-",
            "worker.name",
            "Worker",
            "worker name",
            &"a".repeat(64),
        ] {
            assert!(
                CloudflareTarget {
                    worker_name: invalid.into(),
                    ..target()
                }
                .validate()
                .is_err()
            );
        }
        validate_token("synthetic-cloudflare-token")?;
        for invalid in ["", "token with space", "token\n", &"a".repeat(1025)] {
            assert!(validate_token(invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn saved_cloudflare_options_default_to_production_and_validate() -> Result<()> {
        let saved: CloudflareTarget = serde_json::from_value(json!({
            "accountId":target().account_id,
            "workerName":"worker_name",
        }))?;
        saved.validate()?;
        assert_eq!(saved.workers_dev, Some(true));
        assert_eq!(saved.html_handling, "auto-trailing-slash");
        assert_eq!(saved.not_found_handling, "none");
        assert_eq!(saved.compatibility_date, "2026-09-25");
        for workers_dev in [None, Some(false), Some(true)] {
            let settings = CloudflareTarget {
                workers_dev,
                ..saved.clone()
            };
            assert_eq!(
                serde_json::from_value::<CloudflareTarget>(serde_json::to_value(&settings)?)?,
                settings
            );
        }
        let mut private = saved.clone();
        private.workers_dev = Some(false);
        private.worker_name = "worker-".into();
        private.validate()?;
        assert!(worker_url("worker-", "account").is_err());
        for (field, value) in [
            ("htmlHandling", json!("bad")),
            ("notFoundHandling", json!("bad")),
            ("compatibilityDate", json!("2026-02-30")),
            ("exclude", json!(["["])),
        ] {
            let mut invalid = serde_json::to_value(&saved)?;
            invalid[field] = value;
            assert!(
                serde_json::from_value::<CloudflareTarget>(invalid)?
                    .validate()
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn manifest_exclusions_prune_private_files_and_reject_pages_code() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        for name in [
            ".env",
            ".ENV.local",
            ".dev.vars",
            ".dev.vars.preview",
            "debug.map",
        ] {
            std::fs::write(root.path().join(name), "private")?;
        }
        for name in [
            ".git",
            ".wrangler",
            "node_modules",
            "private",
            ".well-known",
            "_worker.js",
        ] {
            std::fs::create_dir(root.path().join(name))?;
            std::fs::write(root.path().join(name).join("file.txt"), "content")?;
        }
        assert!(Manifest::create(root.path(), deadline()).is_err());
        let manifest = Manifest::create_bounded(
            root.path(),
            deadline(),
            MAX_FILES,
            u64::MAX,
            MAX_FILE_BYTES,
            &["private".into(), "*.map".into(), "_worker.js".into()],
        )?;
        assert_eq!(manifest.files.len(), 2);
        assert!(manifest.files.contains_key("/index.html"));
        assert!(manifest.files.contains_key("/.well-known/file.txt"));
        std::fs::write(root.path().join(".assetsignore"), "private")?;
        assert!(
            Manifest::create_bounded(
                root.path(),
                deadline(),
                MAX_FILES,
                u64::MAX,
                MAX_FILE_BYTES,
                &["_worker.js".into()]
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn manifest_deduplicates_content_and_excludes_hosting_policies() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("assets"))?;
        for path in [
            "index.html",
            "assets/copy.html",
            "assets/different.txt",
            "_headers",
            "_redirects",
            "staticwebapp.config.json",
            ".gitignore",
        ] {
            std::fs::write(root.path().join(path), "report")?;
        }
        let manifest = Manifest::create(root.path(), deadline())?;
        assert_eq!(manifest.files.len(), 3);
        assert_eq!(manifest.contents.len(), 2);
        assert_eq!(manifest.bytes, 18);
        assert_eq!(
            manifest.files["/index.html"].hash,
            manifest.files["/assets/copy.html"].hash
        );
        assert_ne!(
            manifest.files["/index.html"].hash,
            manifest.files["/assets/different.txt"].hash
        );
        assert_eq!(manifest.files["/index.html"].hash.len(), 32);
        let json = serde_json::to_value(&manifest.files)?;
        assert_eq!(json["/index.html"]["size"], 6);
        Ok(())
    }

    #[test]
    fn manifest_enforces_limits_and_rejects_changed_content() -> Result<()> {
        let root = tempfile::tempdir()?;
        assert!(Manifest::create(root.path(), deadline()).is_err());
        std::fs::write(root.path().join("index.html"), "report")?;
        assert!(Manifest::create_bounded(root.path(), deadline(), 0, 6, 6, &[]).is_err());
        assert!(Manifest::create_bounded(root.path(), deadline(), 1, 5, 6, &[]).is_err());
        assert!(Manifest::create_bounded(root.path(), deadline(), 1, 6, 5, &[]).is_err());
        assert!(Manifest::create(root.path(), Instant::now()).is_err());
        let manifest = Manifest::create_bounded(root.path(), deadline(), 1, 6, 6, &[])?;
        let hash = &manifest.files["/index.html"].hash;
        assert_eq!(manifest.read_asset(hash)?.1, b"report");
        for content in ["change", "short", "longer report"] {
            std::fs::write(root.path().join("index.html"), content)?;
            assert!(manifest.read_asset(hash).is_err());
        }
        Ok(())
    }

    #[test]
    fn exclusions_cover_files_below_excluded_directories() {
        let patterns = ["_snapshot/data/logs".to_string(), "*.map".into()]
            .iter()
            .map(|pattern| glob::Pattern::new(pattern).unwrap())
            .collect::<Vec<_>>();
        assert!(excluded_path(
            &patterns,
            "_snapshot/data/logs/op/chunk-000000.json"
        ));
        assert!(excluded_path(&patterns, "assets/app.js.map"));
        assert!(!excluded_path(&patterns, "_snapshot/data/suites/one.json"));
        assert!(!excluded_path(&patterns, "_snapshot/images/logs/a.png"));
    }

    #[test]
    fn exclusion_globs_are_normalized_or_rejected_instead_of_silently_matching_nothing()
    -> Result<()> {
        for pattern in [
            "private",
            "private/",
            "/private",
            "./private/",
            "//./private//",
        ] {
            let patterns = [compile_exclusion(pattern)?];
            assert!(excluded_path(&patterns, "private/key.json"), "{pattern}");
            assert!(excluded_path(&patterns, "private"), "{pattern}");
            assert!(!excluded_path(&patterns, "public/private.txt"), "{pattern}");
        }
        assert!(excluded_path(
            &[compile_exclusion("/secret.txt")?],
            "secret.txt"
        ));
        assert!(excluded_path(
            &[compile_exclusion("./*.map")?],
            "assets/app.js.map"
        ));
        for pattern in ["", "/", "./", ".", "..", "a//b", "a/../b", r"a\b", "["] {
            let error = format!("{:#}", compile_exclusion(pattern).unwrap_err());
            assert!(
                error.contains("Invalid Cloudflare exclusion glob"),
                "{pattern:?}: {error}"
            );
        }
        // A drive-qualified path can never match the staged tree's relative paths.
        for pattern in ["C:/report/private", "c:/x", "/C:/x", "./d:/x", "C:", "Z:/"] {
            let error = format!("{:#}", compile_exclusion(pattern).unwrap_err());
            assert!(
                error.contains("Invalid Cloudflare exclusion glob")
                    && error.contains("drive-qualified"),
                "{pattern:?}: {error}"
            );
        }
        // Only a lone drive designator as the first segment is rejected.
        for pattern in ["a/C:/x", "C:x", "CC:/x", "1:/x", "*:/x", "private/c:"] {
            compile_exclusion(pattern).with_context(|| pattern.to_owned())?;
        }

        let mut settings = CloudflareTarget {
            exclude: vec!["private/".into()],
            ..target()
        };
        settings.validate()?;
        settings.exclude = vec![r"private\key".into()];
        assert!(settings.validate().is_err());
        settings.exclude = vec!["C:/report/private".into()];
        assert!(settings.validate().is_err());

        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        std::fs::write(root.path().join("secret.txt"), "secret")?;
        std::fs::create_dir(root.path().join("private"))?;
        std::fs::write(root.path().join("private").join("key.json"), "secret")?;
        let manifest = Manifest::create_bounded(
            root.path(),
            deadline(),
            MAX_FILES,
            u64::MAX,
            MAX_FILE_BYTES,
            &["private/".into(), "/secret.txt".into()],
        )?;
        assert_eq!(
            manifest.files.keys().collect::<Vec<_>>(),
            ["/index.html"],
            "slash-decorated exclusions must still keep private files out of the upload"
        );
        assert!(
            Manifest::create_bounded(
                root.path(),
                deadline(),
                MAX_FILES,
                u64::MAX,
                MAX_FILE_BYTES,
                &[r"private\key.json".into()]
            )
            .is_err(),
            "an exclusion that cannot match must fail instead of publishing the file"
        );
        Ok(())
    }

    #[tokio::test]
    async fn sites_above_two_gibibytes_deploy_without_a_content_budget() -> Result<()> {
        // Cloudflare documents no total asset size limit, so a large site keeps its suites by
        // hash instead of being refused or optimized.
        const KEPT: u64 = 100;
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        let kept = (0..KEPT)
            .map(|index| {
                (
                    format!("_snapshot/images/kept/test/{index}.png"),
                    super::super::site_state::StateFile {
                        size: MAX_FILE_BYTES,
                        hash: format!("{index:032x}"),
                    },
                )
            })
            .collect::<super::super::KeptFiles>();
        let site = crate::test::browser_tests::Site::new(move |mut request| {
            let path = request.url().to_owned();
            let method = request.method().as_str().to_owned();
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let value = if path.ends_with("/settings") {
                json!({})
            } else if path.ends_with("/workers/subdomain") {
                json!({"subdomain":"account"})
            } else if path.ends_with("/subdomain") {
                json!({"enabled":true})
            } else if path.ends_with("/assets-upload-session") {
                let manifest: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(
                    manifest["manifest"].as_object().unwrap().len() as u64,
                    KEPT + 1
                );
                json!({"jwt":"completion-token","buckets":[]})
            } else if method == "PUT" {
                json!({"id":"report-worker","has_assets":true})
            } else {
                let _ = request.respond(
                    tiny_http::Response::from_string("report").with_header(
                        tiny_http::Header::from_bytes("Content-Type", "text/html; charset=utf-8")
                            .unwrap(),
                    ),
                );
                return;
            };
            let _ = request.respond(tiny_http::Response::from_string(
                json!({"success":true,"result":value}).to_string(),
            ));
        })?;
        let mut stats = super::super::DeploymentStats::default();
        client(&site.origin)
            .deploy_with_stats(
                root.path(),
                &target(),
                super::super::Keeping::files(&kept),
                &mut stats,
            )
            .await?;
        let total = 6 + KEPT * MAX_FILE_BYTES;
        assert!(total > 2 * 1024 * 1024 * 1024);
        assert_eq!(stats.total_bytes, total);
        // Nothing was optimized.
        assert_eq!(stats.original_bytes, total);
        Ok(())
    }

    #[test]
    fn state_rewrites_past_the_budget_beside_kept_assets_are_typed_refusals() {
        assert!(within_budget(10, 10, true, 5).is_ok());
        // Rewriting the state for optimized files can grow it past what the optimizer fitted.
        let error = within_budget(12, 10, true, 5).unwrap_err();
        let refusal = error
            .downcast_ref::<super::super::KeptSuitesOverBudget>()
            .expect("a typed refusal beside kept assets");
        assert_eq!((refusal.remaining, refusal.staged_png), (2, 5));
        // Without kept assets nothing could be brought back: a plain refusal.
        let error = within_budget(12, 10, false, 5).unwrap_err();
        assert!(
            error
                .downcast_ref::<super::super::KeptSuitesOverBudget>()
                .is_none()
        );
    }

    #[tokio::test]
    async fn budget_refusals_with_kept_assets_reach_the_deployment_typed() -> Result<()> {
        let site = crate::test::browser_tests::Site::new(|request| {
            let _ = request.respond(tiny_http::Response::empty(404));
        })?;
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        let kept = super::super::KeptFiles::from([(
            "_snapshot/images/kept/test/a.png".to_owned(),
            super::super::site_state::StateFile {
                size: 10,
                hash: "0123456789abcdef0123456789abcdef".into(),
            },
        )]);
        let mut client = client(&site.origin);
        // 6 staged bytes plus 10 kept bytes exceed a 10-byte budget.
        client.content_budget = Some(10);
        let error = client
            .deploy_with_stats(
                root.path(),
                &target(),
                super::super::Keeping::files(&kept),
                &mut super::super::DeploymentStats::default(),
            )
            .await
            .err()
            .context("an over-budget site with kept assets must be refused")?;
        let refusal = error
            .downcast_ref::<super::super::KeptSuitesOverBudget>()
            .with_context(|| format!("{error:#}"))?;
        // Six bytes over, and nothing staged the optimizer could recompress.
        assert_eq!((refusal.remaining, refusal.staged_png), (6, 0));
        Ok(())
    }

    #[test]
    fn kept_assets_shared_with_staged_files_count_once() -> Result<()> {
        let root = optimization::tests::report_fixture()?;
        let original = Manifest::create(root.path(), deadline())?;
        let index = &original.files["/index.html"];
        let shared = |hash: &str| {
            super::super::KeptFiles::from([(
                "index.html".to_owned(),
                super::super::site_state::StateFile {
                    size: index.size,
                    hash: hash.into(),
                },
            )])
        };
        // The shared file is staged already, so it neither shrinks the local budget (which
        // would force optimization a kept suite cannot take) nor counts twice.
        let (manifest, prepared) = Manifest::prepare_within(
            root.path(),
            deadline(),
            original.bytes,
            &[],
            &shared(&index.hash),
        )?;
        assert_eq!(prepared.path(), root.path().canonicalize()?);
        assert_eq!(manifest.bytes, original.bytes);
        assert_eq!(manifest.files.len(), original.files.len());
        assert_eq!(manifest.counts().kept_files, 0);
        let error = Manifest::prepare_within(
            root.path(),
            deadline(),
            original.bytes,
            &[],
            &shared(&"0".repeat(32)),
        )
        .err()
        .context("conflicting shared content must fail")?
        .to_string();
        assert!(error.contains("differs from the staged file"), "{error}");
        Ok(())
    }

    #[test]
    fn kept_assets_are_validated_and_leave_the_rest_of_the_budget() -> Result<()> {
        let kept = |path: &str, hash: &str, size: u64| {
            super::super::KeptFiles::from([(
                path.to_owned(),
                super::super::site_state::StateFile {
                    size,
                    hash: hash.into(),
                },
            )])
        };
        let good = "0123456789abcdef0123456789abcdef";
        let root = optimization::tests::report_fixture()?;
        std::fs::create_dir_all(root.path().join("_snapshot"))?;
        std::fs::write(root.path().join("_snapshot/deployment.json"), "{}")?;
        let original = Manifest::create(root.path(), deadline())?;
        // Kept assets join the manifest and its byte count without local content.
        let limit = original.bytes * 2;
        let (manifest, _) = Manifest::prepare_within(
            root.path(),
            deadline(),
            limit,
            &[],
            &kept("_snapshot/images/kept/test/a.png", good, 9),
        )?;
        assert_eq!(
            manifest.files["/_snapshot/images/kept/test/a.png"].hash,
            good
        );
        assert_eq!(manifest.bytes, original.bytes + 9);
        assert!(!manifest.contents.contains_key(good));
        // Logs keep staged and kept counts apart; the kept asset has no local content.
        let counts = manifest.counts();
        assert_eq!(
            (counts.staged_files, counts.staged_bytes),
            (original.files.len(), original.bytes)
        );
        assert_eq!((counts.kept_files, counts.kept_bytes), (1, 9));
        assert_eq!(counts.unique, original.contents.len());
        // Without optimization, analytics count kept assets in both sizes, so they agree.
        let stats = manifest.stats(original.bytes, root.path());
        assert_eq!(stats.file_count, original.files.len() as u64 + 1);
        assert_eq!(stats.original_bytes, stats.total_bytes);
        assert_eq!(stats.total_bytes, original.bytes + 9);
        // Untrusted kept entries: invalid hashes, excluded or unsafe paths, collisions.
        // Exclusions added after a publication call for a replacement, said plainly.
        let error = Manifest::prepare_within(
            root.path(),
            deadline(),
            limit,
            &["_snapshot/images/kept".to_string()],
            &kept("_snapshot/images/kept/test/a.png", good, 9),
        )
        .err()
        .context("excluded kept assets must fail")?
        .to_string();
        assert!(
            error.contains("exclusions") && error.contains("replace"),
            "{error}"
        );
        for (path, hash, excludes) in [
            ("_snapshot/images/kept/a.png", "XYZ", vec![]),
            (
                "_snapshot/images/kept/a.map",
                good,
                vec!["*.map".to_string()],
            ),
            ("_snapshot/../a.png", good, vec![]),
            ("index.html", good, vec![]),
        ] {
            assert!(
                Manifest::prepare_within(
                    root.path(),
                    deadline(),
                    limit,
                    &excludes,
                    &kept(path, hash, 1)
                )
                .is_err(),
                "{path}"
            );
        }
        // Over the budget, the staged files are optimized into what kept assets leave.
        let (optimized, prepared) = Manifest::prepare_within(
            root.path(),
            deadline(),
            original.bytes,
            &[],
            &kept("_snapshot/images/kept/test/a.png", good, 9),
        )?;
        assert_ne!(prepared.path(), root.path());
        assert!(optimized.bytes <= original.bytes);
        assert_eq!(optimized.counts().kept_files, 1);
        // Staged files that cannot fit even optimized are refused as kept suites over the
        // budget, which report deployments retry with every suite local.
        let error = Manifest::prepare_within(
            root.path(),
            deadline(),
            9 + 1,
            &[],
            &kept("_snapshot/images/kept/test/a.png", good, 9),
        )
        .err()
        .context("unfittable staged files beside kept assets must fail")?;
        assert!(
            error
                .downcast_ref::<super::super::KeptSuitesOverBudget>()
                .is_some(),
            "{error:#}"
        );
        // A staged state that cannot describe the optimized files is left out of the upload.
        let (optimized, prepared) = Manifest::prepare_within(
            root.path(),
            deadline(),
            original.bytes * 85 / 100,
            &[],
            &super::super::KeptFiles::new(),
        )?;
        assert_ne!(prepared.path(), root.path());
        assert!(!optimized.files.contains_key("/_snapshot/deployment.json"));
        // Buckets asking for kept content fail before any upload.
        let mut with_kept = Manifest::create(root.path(), deadline())?;
        with_kept.keep(&kept("_snapshot/images/kept/test/a.png", good, 9), &[])?;
        let error = with_kept
            .validate_buckets(&[vec![good.to_owned()]])
            .unwrap_err()
            .to_string();
        assert!(error.contains("replace the whole site"), "{error}");
        Ok(())
    }

    #[test]
    fn oversized_reports_use_shared_optimization_and_hash_the_prepared_assets() -> Result<()> {
        let root = optimization::tests::report_fixture()?;
        let original = Manifest::create(root.path(), deadline())?;
        let limit = original.bytes * 85 / 100;
        let original_files = original
            .files
            .iter()
            .map(|(path, asset)| Ok((path.clone(), original.read_asset(&asset.hash)?.1)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        std::fs::write(root.path().join("_headers"), "x".repeat(limit as usize))?;
        std::fs::write(root.path().join(".env"), "private")?;
        std::fs::write(root.path().join("debug.map"), "x".repeat(limit as usize))?;
        std::fs::create_dir(root.path().join("_worker.js"))?;
        let excludes = ["*.map".into(), "_worker.js".into()];
        let (manifest, prepared) = Manifest::prepare_within(
            root.path(),
            deadline(),
            limit,
            &excludes,
            &super::super::KeptFiles::new(),
        )?;
        assert_eq!(prepared.original_bytes(), original.bytes);
        assert!(manifest.bytes < prepared.original_bytes());
        assert!(manifest.bytes <= limit);
        assert_eq!(manifest.files.len(), original.files.len());
        assert_eq!(manifest.root, prepared.path().canonicalize()?);
        assert_ne!(manifest.root, root.path().canonicalize()?);
        assert!(!manifest.root.join("_headers").exists());
        assert!(!manifest.root.join(".env").exists());
        assert!(!manifest.root.join("debug.map").exists());
        let mut reduced = 0;
        for (path, asset) in &manifest.files {
            let (relative, bytes) = manifest.read_asset(&asset.hash)?;
            assert_eq!(asset.hash, asset_hash(&bytes, &relative));
            assert_eq!(asset.size, bytes.len() as u64);
            let source = &original_files[path];
            assert_eq!(std::fs::read(root.path().join(&path[1..]))?, *source);
            if path.ends_with(".png") {
                let source = lodepng::decode32(source)?;
                let optimized = lodepng::decode32(&bytes)?;
                assert_eq!(
                    (source.width, source.height),
                    (optimized.width, optimized.height)
                );
                if path.contains("failed") {
                    assert_eq!(source.buffer, optimized.buffer);
                } else if source.buffer != optimized.buffer {
                    reduced += 1;
                }
            }
        }
        assert!(reduced > 0);
        drop(prepared);
        assert!(!manifest.root.exists());
        Ok(())
    }

    #[test]
    fn preparation_preserves_fitting_reports_and_rejects_unfittable_content() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "report")?;
        let (manifest, prepared) = Manifest::prepare_within(
            root.path(),
            deadline(),
            6,
            &[],
            &super::super::KeptFiles::new(),
        )?;
        assert_eq!(manifest.bytes, 6);
        assert_eq!(prepared.path(), root.path().canonicalize()?);
        assert!(
            Manifest::prepare_within(
                root.path(),
                deadline(),
                5,
                &[],
                &super::super::KeptFiles::new()
            )
            .is_err()
        );
        assert!(
            Manifest::prepare_within(
                root.path(),
                Instant::now(),
                6,
                &[],
                &super::super::KeptFiles::new()
            )
            .is_err()
        );
        assert_eq!(std::fs::read(root.path().join("index.html"))?, b"report");
        std::fs::write(root.path().join(".assetsignore"), "*")?;
        assert!(
            Manifest::prepare_within(
                root.path(),
                deadline(),
                6,
                &[".assetsignore".into()],
                &super::super::KeptFiles::new()
            )
            .is_err()
        );
        Ok(())
    }

    /// A generated snapshot site for suite `one`, staged under the returned directory's
    /// `report`, with its site state as an incremental deployment stages it.
    fn staged_snapshot_with_state() -> Result<(tempfile::TempDir, tempfile::TempDir, PathBuf)> {
        let source = optimization::tests::report_fixture()?;
        let report = super::super::read_report_configuration(
            &source.path().join("one/html_report/config.js"),
        )?;
        std::fs::write(
            source.path().join("one/bitmaps_test/run/report.json"),
            serde_json::to_vec(&report)?,
        )?;
        let suites = vec!["one".to_owned()];
        crate::snapshot::generate_site(
            source.path(),
            &suites,
            &crate::cli::args::SnapshotArgs {
                test_suite: suites.clone(),
                title: None,
                heading: None,
                subheading: None,
            },
            &crate::config::WorkspaceConfig::default(),
        )?;
        let staging = tempfile::tempdir()?;
        let root = staging.path().join("report");
        let inventory = super::super::stage_site(source.path(), &suites, &[], &root, None)?;
        let summary = crate::snapshot::suite_summaries(&root)?.remove(0);
        let files = inventory.suites["one"]
            .iter()
            .map(|relative| -> Result<_> {
                let path = relative.to_string_lossy().replace('\\', "/");
                let bytes = std::fs::read(root.join(relative))?;
                let file = super::super::site_state::StateFile {
                    size: bytes.len() as u64,
                    hash: asset_hash(&bytes, &path),
                };
                Ok((path, file))
            })
            .collect::<Result<_>>()?;
        let state = super::super::site_state::SiteState {
            format: super::super::site_state::STATE_FORMAT,
            data_version: super::super::site_state::DATA_VERSION,
            generator: "test".into(),
            provider: super::super::DeploymentProvider::CloudflareWorkers,
            deployed_at: "2026-11-09T00:00:00Z".into(),
            fingerprint: "c".repeat(64),
            suites: BTreeMap::from([(
                "one".to_owned(),
                super::super::site_state::SuiteState {
                    summary,
                    run_id: inventory.runs["one"].clone(),
                    files,
                    source_bytes: None,
                },
            )]),
        };
        std::fs::write(
            root.join(super::super::site_state::STATE_PATH),
            state.to_bytes()?,
        )?;
        Ok((source, staging, root))
    }

    #[test]
    fn optimized_uploads_publish_a_site_state_of_the_optimized_files() -> Result<()> {
        use super::super::site_state::{STATE_PATH, SiteState};
        let (_source, _staging, root) = staged_snapshot_with_state()?;
        let staged = SiteState::parse(&std::fs::read(root.join(STATE_PATH))?)?;
        let original = Manifest::create(&root, deadline())?;
        let image_bytes: u64 = original
            .files
            .iter()
            .filter(|(path, _)| path.ends_with(".png"))
            .map(|(_, asset)| asset.size)
            .sum();
        let limit = original.bytes - image_bytes * 15 / 100;
        let (manifest, prepared) = Manifest::prepare_within(
            &root,
            deadline(),
            limit,
            &[],
            &super::super::KeptFiles::new(),
        )?;
        assert_ne!(prepared.path(), root.as_path());

        // The uploaded state names exactly the optimized assets and refreshed versions, and the
        // staged copy, which the deployment records locally, matches it.
        let uploaded = std::fs::read(prepared.path().join(STATE_PATH))?;
        assert_eq!(std::fs::read(root.join(STATE_PATH))?, uploaded);
        assert_eq!(
            manifest.files[&format!("/{STATE_PATH}")].hash,
            asset_hash(&uploaded, STATE_PATH)
        );
        let state = SiteState::parse(&uploaded)?;
        let suite = &state.suites["one"];
        for (path, file) in &suite.files {
            let asset = &manifest.files[&format!("/{path}")];
            assert_eq!((&file.hash, file.size), (&asset.hash, asset.size), "{path}");
        }
        assert_eq!(
            suite.summary,
            crate::snapshot::suite_summaries(prepared.path())?.remove(0)
        );
        assert_ne!(suite.files, staged.suites["one"].files);
        assert_ne!(suite.summary.report, staged.suites["one"].summary.report);
        assert_eq!(state.fingerprint, staged.fingerprint);
        assert!(manifest.bytes <= limit);

        // A state that cannot describe the optimized site is left out, never published stale.
        let (_source, _staging, root) = staged_snapshot_with_state()?;
        let mut broken = SiteState::parse(&std::fs::read(root.join(STATE_PATH))?)?;
        broken.suites.get_mut("one").unwrap().files.insert(
            "_snapshot/images/one/missing.png".into(),
            super::super::site_state::StateFile {
                size: 1,
                hash: "d".repeat(32),
            },
        );
        std::fs::write(root.join(STATE_PATH), broken.to_bytes()?)?;
        let (manifest, _prepared) = Manifest::prepare_within(
            &root,
            deadline(),
            limit,
            &[],
            &super::super::KeptFiles::new(),
        )?;
        assert!(!manifest.files.contains_key(&format!("/{STATE_PATH}")));
        Ok(())
    }

    #[tokio::test]
    async fn budget_retry_restores_local_bytes_and_records_optimized_publication() -> Result<()> {
        check_budget_retry_recovery(false).await
    }

    #[tokio::test]
    async fn budget_retry_preserves_local_index_when_a_kept_suite_is_remote_only() -> Result<()> {
        check_budget_retry_recovery(true).await
    }

    async fn check_budget_retry_recovery(remote_only: bool) -> Result<()> {
        use super::super::{
            DeployTargets, DeploymentClient,
            incremental::{Prepared, ReportDeployment},
            site_state::{self, Plan, STATE_PATH, SiteState},
        };
        use clap::Parser;

        let (output, _previous_dir, previous) = staged_snapshot_with_state()?;
        let staging = tempfile::tempdir()?;
        let previous_state = SiteState::parse(&std::fs::read(previous.join(STATE_PATH))?)?;
        let suite = &previous_state.suites["one"];
        let manifest = Manifest::create(&previous, deadline())?;
        let png_bytes: u64 = suite
            .files
            .iter()
            .filter(|(p, _)| p.ends_with(".png"))
            .map(|(_, f)| f.size)
            .sum();
        // All suites are kept initially. Only a retry that brings `one` back can fit.
        let site = crate::test::browser_tests::Site::new(|request| {
            let result = if request.url().ends_with("/assets-upload-session") {
                json!({"jwt":"cached","buckets":[]})
            } else if request.url().ends_with("/subdomain") {
                json!({"enabled":false,"previews_enabled":false})
            } else if request.method().as_str() == "PUT" {
                json!({"id":"report-worker","has_assets":true})
            } else {
                let _ = request.respond(tiny_http::Response::empty(404));
                return;
            };
            let _ = request.respond(tiny_http::Response::from_string(
                json!({"success":true,"result":result}).to_string(),
            ));
        })?;
        let mut client = client(&site.origin);
        let mut kept = vec![suite.clone()];
        if remote_only {
            let other = site_state::tests::state(previous_state.provider, &["two"]);
            kept.push(other.suites["two"].clone());
        }
        // A small shortfall brings back `one` but leaves the much smaller `two` on the site.
        client.content_budget = Some(manifest.bytes - png_bytes / 20);
        let settings = staging.path().join("settings.json");
        let context = ReportDeployment {
            job: serde_json::from_value(json!({
                "target":{"id":"local-test","name":"Local test","provider":"cloudflareWorkers",
                    "cloudflare":CloudflareTarget { workers_dev: Some(false), ..target() }},
                "suiteIds":["one"],"catalogIds":["one"],"partialConfirmed":true,"mode":"update"
            }))?,
            root: output.path().into(),
            output: output.path().into(),
            settings: Some(settings.clone()),
            title: None,
            heading: None,
            subheading: None,
        };
        DeployTargets {
            targets: vec![context.job.target.clone()],
            ..Default::default()
        }
        .save(&settings)?;
        let index_paths = [
            "index.html",
            "_snapshot/data/manifest.json",
            "_snapshot/status.json",
            "_headers",
        ];
        if remote_only {
            // A valid local-only comment makes premature copying of shared assets observable.
            let headers = output.path().join("_headers");
            std::fs::write(
                &headers,
                format!("{}# local policy\n", std::fs::read_to_string(&headers)?),
            )?;
        }
        let local_index = || {
            index_paths
                .iter()
                .map(|p| std::fs::read(output.path().join(p)))
                .collect::<std::io::Result<Vec<_>>>()
        };
        let original_index = local_index()?;
        if !remote_only {
            // Only recovery can reinstall a complete locally available site.
            std::fs::remove_file(output.path().join("index.html"))?;
        }
        let mut attempts = 0;
        let outcome = context
            .generate_and_publish(
                Prepared {
                    plan: Plan {
                        kept: kept.clone(),
                        ..Plan::default()
                    },
                    ..Prepared::default()
                },
                staging.path(),
                &DeploymentClient::Cloudflare(client),
                || {
                    attempts += 1;
                    Ok(crate::cli::Cli {
                        root: output.path().into(),
                        ..crate::cli::Cli::try_parse_from(["regressify", "snapshot"])?
                    })
                },
            )
            .await?;
        assert!(attempts > 1);
        assert!(!outcome.unchanged);
        let served = site_state::load_local(&settings, &context.job.target.id)?
            .context("published site state")?;
        assert_ne!(suite.summary.report, served.suites["one"].summary.report);
        if remote_only {
            assert_eq!(served.suites["two"], kept[1]);
            assert_eq!(
                local_index()?,
                original_index,
                "do not expose a remote-only suite locally"
            );
        }
        crate::snapshot::artifact_inventory(output.path(), &["one".into()], &[])?;
        for (path, file) in &suite.files {
            assert_eq!(
                asset_hash(&std::fs::read(output.path().join(path))?, path),
                file.hash,
                "{path}"
            );
        }
        Ok(())
    }

    #[test]
    fn staged_suites_are_optimized_into_the_budget_kept_suites_leave() -> Result<()> {
        use super::super::site_state::{STATE_PATH, SiteState, StateFile};
        let (_source, _staging, root) = staged_snapshot_with_state()?;
        // Suite "two" stays on the site from an earlier deployment: the staged index and state
        // list it, but none of its files are local.
        let mut two = crate::snapshot::suite_summaries(&root)?.remove(0);
        let version = two.report.split_once("?v=").context("versioned report")?.1;
        two.id = "two".into();
        two.report = format!("_snapshot/data/suites/two.json?v={version}");
        crate::snapshot::publish_merged_index(&root, &root, vec![two.clone()])?;
        let kept = super::super::KeptFiles::from([
            (
                "_snapshot/data/suites/two.json".to_owned(),
                StateFile {
                    size: 100,
                    hash: "1".repeat(32),
                },
            ),
            (
                "_snapshot/images/two/test/a.png".to_owned(),
                StateFile {
                    size: 4096,
                    hash: "2".repeat(32),
                },
            ),
        ]);
        let mut staged = SiteState::parse(&std::fs::read(root.join(STATE_PATH))?)?;
        let mut kept_state = staged.suites["one"].clone();
        kept_state.summary = two.clone();
        kept_state.files = kept.clone();
        staged.suites.insert("two".into(), kept_state.clone());
        std::fs::write(root.join(STATE_PATH), staged.to_bytes()?)?;
        let original = Manifest::create(&root, deadline())?;
        let image_bytes: u64 = original
            .files
            .iter()
            .filter(|(path, _)| path.ends_with(".png"))
            .map(|(_, asset)| asset.size)
            .sum();
        // An excess lossless recompression cannot save is refused with what remains of it, so
        // the deployment can bring back kept suites; the staged images are never reduced.
        let overflow = image_bytes * 90 / 100;
        let refused = original.bytes + 4196 - overflow;
        let error = Manifest::prepare_within(&root, deadline(), refused, &[], &kept)
            .err()
            .context("a large overflow beside kept suites must be refused")?;
        let refusal = error
            .downcast_ref::<super::super::KeptSuitesOverBudget>()
            .context("typed refusal")?;
        assert!(refusal.remaining > 0 && refusal.remaining < overflow);
        assert_eq!(refusal.staged_png, image_bytes);
        // Allowed to reduce quality, the staged suite comes closer to what the kept one leaves.
        let shortfall = |reduce_quality| -> Result<u64> {
            let error = Manifest::prepare(
                &root,
                deadline(),
                Some(4196 + 1),
                &[],
                super::super::Keeping {
                    files: &kept,
                    reduce_quality,
                },
                None,
            )
            .err()
            .context("one byte beside the kept suite cannot fit")?;
            Ok(error
                .downcast_ref::<super::super::KeptSuitesOverBudget>()
                .context("typed refusal")?
                .remaining)
        };
        assert!(shortfall(true)? < shortfall(false)?);
        // One byte over: recompressing the staged suite fits it into what the kept one leaves.
        let limit = original.bytes + 4196 - 1;
        let (manifest, prepared) = Manifest::prepare_within(&root, deadline(), limit, &[], &kept)?;
        assert_ne!(prepared.path(), root.as_path());
        assert!(manifest.bytes <= limit);
        assert_eq!(manifest.counts().kept_files, 2);
        assert_eq!(
            manifest.files["/_snapshot/images/two/test/a.png"].hash,
            "2".repeat(32)
        );
        // The kept suite stays listed, and its state entry describes what the site serves.
        let summaries = crate::snapshot::suite_summaries(prepared.path())?;
        assert_eq!(summaries.iter().find(|suite| suite.id == "two"), Some(&two));
        let uploaded = SiteState::parse(&std::fs::read(prepared.path().join(STATE_PATH))?)?;
        assert_eq!(uploaded.suites["two"], kept_state);
        // The optimized suite remembers its staged size for later updates.
        assert_eq!(
            uploaded.suites["one"].source_bytes,
            Some(
                staged.suites["one"]
                    .files
                    .values()
                    .map(|file| file.size)
                    .sum()
            )
        );
        for (path, file) in &uploaded.suites["one"].files {
            let asset = &manifest.files[&format!("/{path}")];
            assert_eq!((&file.hash, file.size), (&asset.hash, asset.size), "{path}");
        }
        assert_ne!(uploaded.suites["one"].files, staged.suites["one"].files);
        Ok(())
    }

    #[test]
    fn optimized_snapshots_refresh_image_suite_and_manifest_versions() -> Result<()> {
        let source = optimization::tests::report_fixture()?;
        let report = super::super::read_report_configuration(
            &source.path().join("one/html_report/config.js"),
        )?;
        std::fs::write(
            source.path().join("one/bitmaps_test/run/report.json"),
            serde_json::to_vec(&report)?,
        )?;
        let suites = vec!["one".into()];
        crate::snapshot::generate_site(
            source.path(),
            &suites,
            &crate::cli::args::SnapshotArgs {
                test_suite: suites.clone(),
                title: None,
                heading: None,
                subheading: None,
            },
            &crate::config::WorkspaceConfig::default(),
        )?;
        let staging = tempfile::tempdir()?;
        let root = staging.path().join("report");
        super::super::stage_reports(source.path(), &suites, &root)?;
        let original = Manifest::create(&root, deadline())?;
        let original_index = std::fs::read(root.join("index.html"))?;
        let image_bytes: u64 = original
            .files
            .iter()
            .filter(|(path, _)| path.ends_with(".png"))
            .map(|(_, asset)| asset.size)
            .sum();
        let limit = original.bytes - image_bytes * 15 / 100;
        let (manifest, prepared) = Manifest::prepare_within(
            &root,
            deadline(),
            limit,
            &[],
            &super::super::KeptFiles::new(),
        )?;
        assert!(manifest.bytes <= limit);
        assert_eq!(
            manifest.files.keys().collect::<Vec<_>>(),
            original.files.keys().collect::<Vec<_>>()
        );
        let versioned_bytes = |value: &str| -> Result<Vec<u8>> {
            let url = Url::parse("https://reports.invalid/")?.join(value)?;
            let bytes = std::fs::read(prepared.path().join(url.path().trim_start_matches('/')))?;
            let versions = url.query_pairs().collect::<Vec<_>>();
            assert_eq!(versions.len(), 1);
            assert_eq!(versions[0].0, "v");
            assert_eq!(
                versions[0].1,
                crate::snapshot::get_asset_version(&bytes, 20)
            );
            Ok(bytes)
        };
        let index = std::fs::read_to_string(prepared.path().join("index.html"))?;
        let manifest_bytes = std::fs::read(prepared.path().join("_snapshot/data/manifest.json"))?;
        assert!(index.contains(&crate::snapshot::get_asset_version(&manifest_bytes, 20)));
        assert_ne!(index.as_bytes(), original_index);
        let data: serde_json::Value = serde_json::from_slice(&manifest_bytes)?;
        let suite: serde_json::Value = serde_json::from_slice(&versioned_bytes(
            data["suites"][0]["report"]
                .as_str()
                .context("Expected suite URL")?,
        )?)?;
        for capture in suite["tests"].as_array().context("Expected captures")? {
            for key in ["reference", "test", "diff"] {
                if let Some(image) = capture[key].as_str() {
                    versioned_bytes(image)?;
                }
            }
        }
        assert_eq!(std::fs::read(root.join("index.html"))?, original_index);
        for (path, asset) in &original.files {
            assert_eq!(
                asset_hash(&std::fs::read(root.join(&path[1..]))?, path),
                asset.hash
            );
        }
        Ok(())
    }

    #[test]
    fn upload_buckets_only_accept_known_distinct_hashes() -> Result<()> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("index.html"), "")?;
        let manifest = Manifest::create(root.path(), deadline())?;
        let hash = manifest.files["/index.html"].hash.clone();
        manifest.validate_buckets(&[])?;
        manifest.validate_buckets(&[vec![hash.clone()]])?;
        for buckets in [
            vec![vec![]],
            vec![vec!["../index.html".into()]],
            vec![vec!["0".repeat(32)]],
            vec![vec![hash.clone(), hash.clone()]],
            vec![vec![hash.clone()], vec![hash]],
        ] {
            assert!(manifest.validate_buckets(&buckets).is_err());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn manifest_rejects_symlinks_and_changed_parents() -> Result<()> {
        let root = tempfile::tempdir()?;
        let staging = root.path().join("stage");
        std::fs::create_dir_all(staging.join("assets"))?;
        std::fs::write(staging.join("index.html"), "report")?;
        std::fs::write(staging.join("assets/file.txt"), "image")?;
        let manifest = Manifest::create(&staging, deadline())?;
        std::os::unix::fs::symlink(&staging, root.path().join("link"))?;
        assert!(Manifest::create(&root.path().join("link"), deadline()).is_err());
        std::fs::rename(staging.join("assets"), staging.join("original"))?;
        std::os::unix::fs::symlink(staging.join("original"), staging.join("assets"))?;
        assert!(Manifest::create(&staging, deadline()).is_err());
        assert!(
            manifest
                .read_asset(&manifest.files["/assets/file.txt"].hash)
                .is_err()
        );
        Ok(())
    }
}
