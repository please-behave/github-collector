use std::{
    collections::BTreeMap,
    error::Error,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::{Client, ClientBuilder, StatusCode, header::HeaderValue};
use serde::{Serialize, Serializer};
use tracing::Instrument;
use url::Url;
use uuid::Uuid;

use crate::{
    config::{Config, Owner},
    github::{Access, AccessUser, GitHub, OwnerProperties, PropertyText, Repository},
    health::Health,
};

const GITHUB_API: &str = "https://api.github.com/";

pub struct Collector {
    config: Config,
    github: Client,
    api: Url,
    ledger: Ledger,
    owners: BTreeMap<String, OwnerState>,
}

struct Ledger {
    client: Client,
    endpoint: Url,
    health: Arc<Health>,
}

impl Collector {
    pub fn new(config: Config) -> Result<Self, Box<dyn Error>> {
        Ok(Self::with_github_url(config, Url::parse(GITHUB_API)?)?)
    }

    /// Supply a GitHub API origin for an offline test.
    pub fn with_github_url(config: Config, api: Url) -> Result<Self, reqwest::Error> {
        let ledger = Ledger {
            client: client_builder().no_proxy().build()?,
            endpoint: config.ledger.clone(),
            health: Arc::new(Health::new(&config, Instant::now())),
        };
        Ok(Self {
            config,
            github: client_builder().build()?,
            api,
            ledger,
            owners: BTreeMap::new(),
        })
    }

    pub async fn run_until_shutdown(&mut self) -> io::Result<()> {
        let shutdown = shutdown_signal()?;
        if let Err(error) = Arc::clone(&self.ledger.health).serve() {
            tracing::warn!(%error, "health check unavailable");
        }
        tracing::info!("github collector started");
        tokio::select! {
            biased;
            () = shutdown => {}
            () = self.run() => {}
        }
        tracing::info!("github collector stopped");
        Ok(())
    }

    async fn run(&mut self) {
        let mut schedule = tokio::time::interval(self.config.interval);
        schedule.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            schedule.tick().await;
            self.cycle().await;
        }
    }

    pub async fn cycle(&mut self) {
        for (owner, config) in &self.config.owners {
            self.owners
                .entry(owner.clone())
                .or_default()
                .cycle(
                    &self.github,
                    &self.api,
                    &self.ledger,
                    self.config.access_interval,
                    (owner, config),
                )
                .await;
        }
    }
}

fn client_builder() -> ClientBuilder {
    Client::builder()
        .user_agent(concat!("github-collector/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(30))
}

#[derive(Default)]
struct OwnerState {
    github: GitHub,
    heads: BTreeMap<String, CachedHead>,
    access: BTreeMap<String, CachedAccess>,
    ownership: BTreeMap<String, CachedOwnership>,
    administrators: Option<CachedOwnerAdministrators>,
    properties: Option<CachedProperties>,
    scopes: BTreeMap<String, ScopeState>,
}

struct CachedHead {
    node_id: String,
    pushed_at: Option<DateTime<Utc>>,
    head: Option<Head>,
}

impl CachedHead {
    fn is_current(&self, repo: &Repository) -> bool {
        self.node_id == repo.node_id && self.pushed_at == repo.pushed_at
    }
}

struct CachedAccess {
    node_id: String,
    read_at: DateTime<Utc>,
    due: Instant,
    access: Access,
}

struct CachedOwnership {
    node_id: String,
    due: Instant,
    /// The CODEOWNERS path, or none when the repository has no such file.
    path: Option<&'static str>,
}

struct CachedOwnerAdministrators {
    due: Instant,
    report: OwnerAdministrators,
}

struct CachedProperties {
    due: Instant,
    read_at: DateTime<Utc>,
    /// Unknown when the read failed.
    values: Option<OwnerProperties>,
}

impl CachedAccess {
    fn is_current(&self, repo: &Repository) -> bool {
        !repo.archived && self.node_id == repo.node_id
    }
}

#[derive(Default)]
struct ScopeState {
    reported: BTreeMap<String, HeadIdentity>,
    reported_access: BTreeMap<String, DateTime<Utc>>,
    reported_administrators: Option<DateTime<Utc>>,
    reported_properties: Option<DateTime<Utc>>,
    pending: Option<Delivery>,
}

struct Delivery {
    snapshot: Snapshot,
    reported: BTreeMap<String, HeadIdentity>,
    reported_access: BTreeMap<String, DateTime<Utc>>,
}

#[derive(Clone, PartialEq, Eq)]
struct HeadIdentity {
    node_id: String,
    branch: String,
    commit_sha: String,
}

impl OwnerState {
    async fn cycle(
        &mut self,
        client: &Client,
        api: &Url,
        ledger: &Ledger,
        access_interval: Duration,
        (owner, config): (&str, &Owner),
    ) {
        let mut repositories = match self.github.list(client, api, owner, &config.token).await {
            Ok(repositories) => repositories,
            Err(error) => {
                tracing::warn!(owner, error, "github read failed");
                return;
            }
        };
        if !config.scopes.contains("*") {
            repositories.retain(|name, _| config.scopes.contains(name));
        }

        let failures = self
            .read_heads(client, api, &config.token, &repositories)
            .await;
        self.read_access(client, api, access_interval, owner, config, &repositories)
            .await;
        self.read_ownership(client, api, access_interval, owner, config, &repositories)
            .await;
        if config.scopes.contains("*") {
            self.read_owner_administrators(client, api, access_interval, owner, config)
                .await;
            self.read_properties(client, api, access_interval, owner, config)
                .await;
        }

        let completed_at = Utc::now();
        for selector in &config.scopes {
            let failure = if selector == "*" {
                failures.values().next()
            } else {
                failures.get(selector)
            };
            if let Some(error) = failure {
                tracing::warn!(owner, scope = %format_args!("{owner}/{selector}"), error, "github read failed");
                continue;
            }

            let state = self.scopes.entry(selector.clone()).or_default();
            // Retry the previous completed sync before advancing this scope's heartbeat.
            if let Some(pending) = state.pending.take()
                && !state.deliver(ledger, owner, pending).await
            {
                continue;
            }

            let entries: Vec<_> = if selector == "*" {
                repositories.iter().collect()
            } else {
                repositories.get_key_value(selector).into_iter().collect()
            };
            let mut reported = state.reported.clone();
            reported.retain(|name, _| {
                repositories.contains_key(name) && (selector == "*" || name == selector)
            });
            let mut reported_access = state.reported_access.clone();
            reported_access.retain(|name, _| {
                repositories.contains_key(name) && (selector == "*" || name == selector)
            });
            let mut heads = Vec::new();
            for (name, repo) in &entries {
                if let Some(head) = self
                    .heads
                    .get(*name)
                    .and_then(|cached| cached.head.as_ref())
                    .filter(|head| head.branch == repo.default_branch)
                {
                    let identity = HeadIdentity {
                        node_id: repo.node_id.clone(),
                        branch: head.branch.clone(),
                        commit_sha: head.commit_sha.clone(),
                    };
                    if reported.get(*name) != Some(&identity) {
                        reported.insert((*name).clone(), identity);
                        heads.push(Head {
                            name: repo.name.clone(),
                            ..head.clone()
                        });
                    }
                }
            }
            let properties = self.properties.as_ref().filter(|cached| {
                selector == "*" && state.reported_properties != Some(cached.read_at)
            });
            let inventory = Self::inventory(
                &self.access,
                &self.ownership,
                &entries,
                &mut reported_access,
                properties.and_then(|cached| cached.values.as_ref()),
            );
            let snapshot = Snapshot {
                sender: "github-collector",
                platform: "github",
                host: "github.com",
                scope: format!("{owner}/{selector}"),
                completed_at,
                inventory,
                heads,
                owner_administrators: self
                    .administrators
                    .as_ref()
                    .filter(|cached| {
                        selector == "*"
                            && state.reported_administrators != Some(cached.report.read_at)
                    })
                    .map(|cached| cached.report.clone()),
                properties_unknown: properties
                    .filter(|cached| cached.values.is_none())
                    .map(|_| true),
                properties_read_at: properties.map(|cached| cached.read_at),
            };
            let delivery = Delivery {
                snapshot,
                reported,
                reported_access,
            };
            state.deliver(ledger, owner, delivery).await;
        }
    }
}

impl OwnerState {
    async fn read_heads(
        &mut self,
        client: &Client,
        api: &Url,
        token: &HeaderValue,
        repositories: &BTreeMap<String, Repository>,
    ) -> BTreeMap<String, &'static str> {
        self.heads
            .retain(|name, _| repositories.get(name).is_some_and(|repo| !repo.archived));
        let candidates: Vec<_> = repositories
            .iter()
            .filter(|(name, repo)| {
                !repo.archived
                    && !self
                        .heads
                        .get(*name)
                        .is_some_and(|head| head.is_current(repo))
            })
            .collect();
        let observations = self.github.heads(client, api, token, &candidates).await;
        let mut failures = BTreeMap::new();
        for (name, result) in observations {
            let commit = match result {
                Ok(commit) => commit,
                Err(error) => {
                    failures.insert(name, error);
                    continue;
                }
            };
            let repo = &repositories[&name];
            let head = commit.map(|commit| {
                let sha = commit.oid.to_ascii_lowercase();
                if let Some(previous) = self
                    .heads
                    .get(&name)
                    .filter(|previous| previous.node_id == repo.node_id)
                    .and_then(|previous| previous.head.as_ref())
                    .filter(|head| head.branch == repo.default_branch && head.commit_sha == sha)
                {
                    return previous.clone();
                }
                Head {
                    name: repo.name.clone(),
                    branch: repo.default_branch.clone(),
                    commit_sha: sha,
                    committed_at: commit.committed_at,
                    observed_at: Utc::now(),
                }
            });
            self.heads.insert(
                name,
                CachedHead {
                    node_id: repo.node_id.clone(),
                    pushed_at: repo.pushed_at,
                    head,
                },
            );
        }
        failures
    }

    async fn read_owner_administrators(
        &mut self,
        client: &Client,
        api: &Url,
        interval: Duration,
        owner: &str,
        config: &Owner,
    ) {
        if self
            .administrators
            .as_ref()
            .is_some_and(|cached| cached.due > Instant::now())
        {
            return;
        }
        let coverage = match self
            .github
            .owner_administrators(client, api, owner, &config.token)
            .await
        {
            Ok(users) => OwnerAdministratorCoverage::Known { users },
            Err(error) => {
                tracing::warn!(owner, error, "github owner administrator read failed");
                OwnerAdministratorCoverage::Unknown
            }
        };
        self.administrators = Some(CachedOwnerAdministrators {
            due: Instant::now() + interval,
            report: OwnerAdministrators {
                read_at: Utc::now(),
                coverage,
            },
        });
    }

    async fn read_properties(
        &mut self,
        client: &Client,
        api: &Url,
        interval: Duration,
        owner: &str,
        config: &Owner,
    ) {
        if self
            .properties
            .as_ref()
            .is_some_and(|cached| cached.due > Instant::now())
        {
            return;
        }
        let values = match self
            .github
            .owner_properties(client, api, owner, &config.token)
            .await
        {
            Ok(None) => return,
            Ok(Some(values)) => Some(values),
            Err(error) => {
                tracing::warn!(owner, error, "github property read failed");
                None
            }
        };
        self.properties = Some(CachedProperties {
            due: Instant::now() + interval,
            read_at: Utc::now(),
            values,
        });
    }

    fn inventory(
        access: &BTreeMap<String, CachedAccess>,
        ownership: &BTreeMap<String, CachedOwnership>,
        entries: &[(&String, &Repository)],
        reported_access: &mut BTreeMap<String, DateTime<Utc>>,
        properties: Option<&OwnerProperties>,
    ) -> Vec<InventoryEntry> {
        entries
            .iter()
            .map(|(name, repo)| {
                let mut entry = InventoryEntry::from(*repo);
                if let Some(cached) = access.get(*name)
                    && reported_access.get(*name) != Some(&cached.read_at)
                {
                    reported_access.insert((*name).clone(), cached.read_at);
                    entry.access = Some(AccessReport::from(cached));
                }
                entry.ownership_file = ownership
                    .get(*name)
                    .map(|cached| OwnershipFile(cached.path));
                entry.properties =
                    properties.map(|values| values.get(*name).cloned().unwrap_or_default());
                entry
            })
            .collect()
    }

    async fn read_access(
        &mut self,
        client: &Client,
        api: &Url,
        interval: Duration,
        owner: &str,
        config: &Owner,
        repositories: &BTreeMap<String, Repository>,
    ) {
        self.access.retain(|name, cached| {
            repositories
                .get(name)
                .is_some_and(|repo| cached.is_current(repo))
        });
        let now = Instant::now();
        let mut failures = 0_usize;
        let mut first_error = None;
        for (name, repo) in repositories {
            if repo.archived || self.access.get(name).is_some_and(|cached| cached.due > now) {
                continue;
            }
            let previous = self.access.get(name).map(|cached| &cached.access);
            match self
                .github
                .access(client, api, &config.token, repo, previous)
                .await
            {
                Ok(access) => {
                    self.access.insert(
                        name.clone(),
                        CachedAccess {
                            node_id: repo.node_id.clone(),
                            read_at: Utc::now(),
                            due: Instant::now() + interval + spread(&repo.node_id, interval),
                            access,
                        },
                    );
                }
                Err(error) => {
                    failures += 1;
                    first_error.get_or_insert((name, error));
                }
            }
        }
        if let Some((name, error)) = first_error {
            tracing::warn!(
                owner,
                failures,
                first_repository = %format_args!("{owner}/{name}"),
                error,
                "github access read failed"
            );
        }
    }
}

impl OwnerState {
    async fn read_ownership(
        &mut self,
        client: &Client,
        api: &Url,
        interval: Duration,
        owner: &str,
        config: &Owner,
        repositories: &BTreeMap<String, Repository>,
    ) {
        self.ownership.retain(|name, cached| {
            repositories
                .get(name)
                .is_some_and(|repo| !repo.archived && cached.node_id == repo.node_id)
        });
        let now = Instant::now();
        let due: Vec<_> = repositories
            .iter()
            .filter(|(name, repo)| {
                !repo.archived
                    && self
                        .ownership
                        .get(*name)
                        .is_none_or(|cached| cached.due <= now)
            })
            .collect();
        let mut failures = 0_usize;
        let mut first_error = None;
        for (name, result) in self
            .github
            .ownership_files(client, api, &config.token, &due)
            .await
        {
            let repo = &repositories[&name];
            match result {
                Ok(path) => {
                    self.ownership.insert(
                        name,
                        CachedOwnership {
                            node_id: repo.node_id.clone(),
                            due: Instant::now() + interval + spread(&repo.node_id, interval),
                            path,
                        },
                    );
                }
                Err(error) => {
                    self.ownership.remove(&name);
                    failures += 1;
                    first_error.get_or_insert((name, error));
                }
            }
        }
        if let Some((name, error)) = first_error {
            tracing::warn!(
                owner,
                failures,
                first_repository = %format_args!("{owner}/{name}"),
                error,
                "github ownership read failed"
            );
        }
    }
}

/// Offset the next read of a repository so that repositories read together do not expire together.
fn spread(node_id: &str, interval: Duration) -> Duration {
    let mut hasher = DefaultHasher::new();
    node_id.hash(&mut hasher);
    let window = u64::try_from(interval.as_millis() / 4).unwrap_or(u64::MAX);
    Duration::from_millis(hasher.finish() % window.saturating_add(1))
}

impl ScopeState {
    async fn deliver(&mut self, ledger: &Ledger, owner: &str, delivery: Delivery) -> bool {
        let request_id = Uuid::now_v7();
        // An error-level span stays enabled when the filter drops info, so every line of a
        // delivery keeps its request ID.
        let span = tracing::error_span!("delivery", request_id = %request_id);
        let started = Instant::now();
        let response = ledger
            .client
            .post(ledger.endpoint.clone())
            .header("x-request-id", request_id.to_string())
            .json(&delivery.snapshot)
            .send()
            .instrument(span.clone())
            .await;
        let outcome = Outcome {
            owner,
            scope: &delivery.snapshot.scope,
            duration_ms: started.elapsed().as_secs_f64() * 1_000.0,
        };
        let _entered = span.enter();
        let Ok(response) = response else {
            outcome.log_failure("request_failed", None);
            self.pending = Some(delivery);
            return false;
        };
        let status = response.status();
        if status == StatusCode::NO_CONTENT {
            outcome.log_success(status);
            ledger
                .health
                .record_delivery(&delivery.snapshot.scope, Instant::now());
            self.reported = delivery.reported;
            self.reported_access = delivery.reported_access;
            if let Some(report) = delivery.snapshot.owner_administrators {
                self.reported_administrators = Some(report.read_at);
            }
            if let Some(read_at) = delivery.snapshot.properties_read_at {
                self.reported_properties = Some(read_at);
            }
            return true;
        }
        if matches!(
            status,
            StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE
        ) {
            outcome.log_failure("ledger_rejected", Some(status));
            // Rebuild a rejected snapshot on a later cycle as the inventory may change.
            return true;
        }
        outcome.log_failure("ledger_unexpected_status", Some(status));
        self.pending = Some(delivery);
        false
    }
}

struct Outcome<'a> {
    owner: &'a str,
    scope: &'a str,
    duration_ms: f64,
}

impl Outcome<'_> {
    fn log_success(&self, status: StatusCode) {
        tracing::info!(
            owner = self.owner,
            scope = self.scope,
            duration_ms = self.duration_ms,
            ledger_status = status.as_u16(),
            "ledger delivery"
        );
    }

    fn log_failure(&self, reason: &str, status: Option<StatusCode>) {
        tracing::warn!(
            owner = self.owner,
            scope = self.scope,
            duration_ms = self.duration_ms,
            ledger_status = status.map(|status| status.as_u16()),
            reason,
            "ledger delivery"
        );
    }
}

#[derive(Serialize)]
struct Snapshot {
    sender: &'static str,
    platform: &'static str,
    host: &'static str,
    scope: String,
    #[serde(serialize_with = "timestamp")]
    completed_at: DateTime<Utc>,
    inventory: Vec<InventoryEntry>,
    heads: Vec<Head>,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_administrators: Option<OwnerAdministrators>,
    #[serde(skip_serializing_if = "Option::is_none")]
    properties_unknown: Option<bool>,
    #[serde(skip)]
    properties_read_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Serialize)]
struct OwnerAdministrators {
    #[serde(serialize_with = "timestamp")]
    read_at: DateTime<Utc>,
    #[serde(flatten)]
    coverage: OwnerAdministratorCoverage,
}

#[derive(Clone, Serialize)]
#[serde(tag = "coverage", rename_all = "snake_case")]
enum OwnerAdministratorCoverage {
    Known { users: Vec<u64> },
    Unknown,
}

#[derive(Serialize)]
struct InventoryEntry {
    name: String,
    platform_id: u64,
    default_branch: String,
    archived: bool,
    fork: bool,
    public: bool,
    last_activity_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access: Option<AccessReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ownership_file: Option<OwnershipFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    properties: Option<BTreeMap<String, PropertyText>>,
}

/// The path, or null when the repository has no CODEOWNERS file.
#[derive(Serialize)]
#[serde(transparent)]
struct OwnershipFile(Option<&'static str>);

#[derive(Serialize)]
struct AccessReport {
    coverage: &'static str,
    #[serde(serialize_with = "timestamp")]
    read_at: DateTime<Utc>,
    users: Vec<AccessUser>,
}

impl From<&CachedAccess> for AccessReport {
    fn from(cached: &CachedAccess) -> Self {
        Self {
            coverage: "all",
            read_at: cached.read_at,
            users: cached.access.users.clone(),
        }
    }
}

impl From<&Repository> for InventoryEntry {
    fn from(repo: &Repository) -> Self {
        Self {
            name: repo.name.clone(),
            platform_id: repo.id,
            default_branch: repo.default_branch.clone(),
            archived: repo.archived,
            fork: repo.fork,
            public: !repo.private,
            last_activity_at: repo
                .pushed_at
                .map(|time| time.to_rfc3339_opts(SecondsFormat::Micros, true)),
            access: None,
            ownership_file: None,
            properties: None,
        }
    }
}

#[derive(Clone, Serialize)]
struct Head {
    name: String,
    branch: String,
    commit_sha: String,
    #[serde(serialize_with = "timestamp")]
    committed_at: DateTime<Utc>,
    #[serde(serialize_with = "timestamp")]
    observed_at: DateTime<Utc>,
}

fn timestamp<S: Serializer>(time: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&time.to_rfc3339_opts(SecondsFormat::Micros, true))
}

#[cfg(unix)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

#[cfg(windows)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    Ok(async move {
        interrupt.recv().await;
    })
}
