use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, SystemTime},
};

use chrono::{DateTime, Utc};
use reqwest::{
    Client, RequestBuilder, Response, StatusCode,
    header::{
        ACCEPT, AUTHORIZATION, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH, LINK, RETRY_AFTER,
    },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use url::Url;

use crate::config::valid_name;

const PAGE_SIZE: usize = 100;
const MAX_OWNER_ADMINISTRATORS: usize = 10_000;
const MAX_PROPERTIES: usize = 100;
const MAX_PROPERTY_TEXTS: usize = 200;
const MAX_PROPERTY_TEXT_LENGTH: usize = 75;
const HEAD_BATCH_SIZE: usize = 100;
const HEAD_QUERY: &str = r"
    query DefaultBranchHeads($ids: [ID!]!) {
      nodes(ids: $ids) {
        ... on Repository {
          defaultBranchRef {
            name
            target { ... on Commit { oid committedDate } }
          }
        }
      }
    }
";

const OWNERSHIP_FILES: [&str; 3] = [".github/CODEOWNERS", "CODEOWNERS", "docs/CODEOWNERS"];
const OWNERSHIP_QUERY: &str = r#"
    query OwnershipFiles($ids: [ID!]!) {
      nodes(ids: $ids) {
        ... on Repository {
          first: object(expression: "HEAD:.github/CODEOWNERS") { ... on Blob { id } }
          second: object(expression: "HEAD:CODEOWNERS") { ... on Blob { id } }
          third: object(expression: "HEAD:docs/CODEOWNERS") { ... on Blob { id } }
        }
      }
    }
"#;

#[derive(Clone, Deserialize)]
pub(crate) struct Repository {
    pub id: u64,
    pub node_id: String,
    pub name: String,
    pub default_branch: String,
    pub archived: bool,
    pub fork: bool,
    pub pushed_at: Option<DateTime<Utc>>,
    // An absent flag counts as public. GitHub marks internal repositories private.
    #[serde(default)]
    pub private: bool,
    owner: Login,
}

#[derive(Clone, Deserialize)]
struct Login {
    login: String,
}

#[derive(Deserialize)]
struct Account {
    login: String,
    id: Option<u64>,
    #[serde(rename = "type")]
    kind: String,
}

struct InventorySource {
    url: Url,
    account: Account,
}

#[derive(Clone, Deserialize)]
struct Member {
    id: u64,
}

#[derive(Clone, Deserialize)]
struct RepositoryProperties {
    repository_full_name: String,
    properties: Vec<PropertyValue>,
}

#[derive(Clone, Deserialize)]
struct PropertyValue {
    property_name: String,
    value: Option<PropertyText>,
}

/// A custom property value as GitHub states it and the ledger accepts it.
#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum PropertyText {
    One(String),
    Many(Vec<String>),
}

/// The property values of every repository of an organization, by lowercase repository name.
pub(crate) type OwnerProperties = BTreeMap<String, BTreeMap<String, PropertyText>>;

#[derive(Clone)]
struct Page<T> {
    etag: Option<HeaderValue>,
    items: Vec<T>,
    next: Option<Url>,
}

#[derive(Default)]
pub(crate) struct GitHub {
    inventory_source: Option<InventorySource>,
    pages: HashMap<Url, Page<Repository>>,
    administrator_pages: HashMap<Url, Page<Member>>,
    property_pages: HashMap<Url, Page<RepositoryProperties>>,
    limits: Limits,
}

#[derive(Clone, Serialize)]
pub(crate) struct AccessUser {
    pub id: u64,
    pub permission: &'static str,
    pub administrator: bool,
}

/// The users read for one repository and the pages that make conditional rereads cheap.
pub(crate) struct Access {
    pub users: Vec<AccessUser>,
    pages: HashMap<Url, Page<Collaborator>>,
}

#[derive(Clone, Deserialize)]
struct Collaborator {
    id: u64,
    permissions: Permissions,
}

#[derive(Clone, Deserialize)]
struct Permissions(HashMap<String, bool>);

impl Permissions {
    fn highest(&self) -> Option<&'static str> {
        ["admin", "maintain", "push", "triage", "pull"]
            .into_iter()
            .find(|name| self.0.get(*name) == Some(&true))
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct Commit {
    pub oid: String,
    #[serde(rename = "committedDate")]
    pub committed_at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct Branch {
    name: String,
    target: Commit,
}

#[derive(Deserialize)]
struct Node {
    // The key must be present. An explicit null means GitHub has no default ref.
    #[serde(
        rename = "defaultBranchRef",
        deserialize_with = "Deserialize::deserialize"
    )]
    branch: Option<Branch>,
}

#[derive(Deserialize)]
struct OwnershipNode {
    // Every key must be present. A null object means the path does not exist.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    first: Option<Blob>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    second: Option<Blob>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    third: Option<Blob>,
}

/// A path that is not a file answers with an empty object.
#[derive(Deserialize)]
struct Blob {
    id: Option<String>,
}

#[derive(Deserialize)]
struct GraphQl {
    data: Option<Nodes>,
    #[serde(default)]
    errors: Vec<GraphQlError>,
}

#[derive(Deserialize)]
struct Nodes {
    nodes: Option<Vec<Option<Value>>>,
}

#[derive(Deserialize)]
struct GraphQlError {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    path: Vec<Value>,
}

pub(crate) type ReadResult<T> = Result<T, &'static str>;

impl GitHub {
    pub async fn list(
        &mut self,
        client: &Client,
        api: &Url,
        owner: &str,
        token: &HeaderValue,
    ) -> ReadResult<BTreeMap<String, Repository>> {
        let source = if let Some(source) = &self.inventory_source {
            source
        } else {
            let source = self.inventory_source(client, api, owner, token).await?;
            self.inventory_source.insert(source)
        };
        let fetched = read_pages(
            &mut self.limits,
            client,
            api,
            token,
            &source.url,
            &self.pages,
            "invalid GitHub repository page",
        )
        .await?;
        let mut repositories = BTreeMap::new();
        for repository in fetched.iter().flat_map(|(_, page)| &page.items) {
            if !repository.owner.login.eq_ignore_ascii_case(owner)
                || !valid_name(&repository.name)
                || !valid_branch(&repository.default_branch)
                || repository.node_id.is_empty()
                || !valid_id(repository.id)
            {
                return Err("GitHub returned invalid repository metadata");
            }
            if repositories
                .insert(repository.name.to_ascii_lowercase(), repository.clone())
                .is_some()
            {
                return Err("GitHub returned duplicate repositories across pages");
            }
        }
        self.pages = fetched.into_iter().collect();
        Ok(repositories)
    }

    /// Read all collaborators of a repository, whatever its visibility.
    pub async fn access(
        &mut self,
        client: &Client,
        api: &Url,
        token: &HeaderValue,
        repository: &Repository,
        previous: Option<&Access>,
    ) -> ReadResult<Access> {
        let mut first = endpoint(
            api,
            &format!(
                "repos/{}/{}/collaborators",
                repository.owner.login, repository.name
            ),
        )?;
        first
            .query_pairs_mut()
            .append_pair("affiliation", "all")
            .append_pair("per_page", &PAGE_SIZE.to_string());
        let no_pages = HashMap::new();
        let fetched = read_pages(
            &mut self.limits,
            client,
            api,
            token,
            &first,
            previous.map_or(&no_pages, |access| &access.pages),
            "invalid GitHub collaborator page",
        )
        .await?;

        let mut ids = HashSet::new();
        let mut users = Vec::new();
        for collaborator in fetched.iter().flat_map(|(_, page)| &page.items) {
            let permission = collaborator
                .permissions
                .highest()
                .filter(|_| valid_id(collaborator.id))
                .ok_or("GitHub returned invalid collaborator metadata")?;
            let administrator = permission == "admin";
            if !ids.insert(collaborator.id) {
                return Err("GitHub returned duplicate collaborators across pages");
            }
            users.push(AccessUser {
                id: collaborator.id,
                permission,
                administrator,
            });
        }
        Ok(Access {
            users,
            pages: fetched.into_iter().collect(),
        })
    }

    pub async fn owner_administrators(
        &mut self,
        client: &Client,
        api: &Url,
        owner: &str,
        token: &HeaderValue,
    ) -> ReadResult<Vec<u64>> {
        let account = &self
            .inventory_source
            .as_ref()
            .ok_or("GitHub owner has not been identified")?
            .account;
        if account.kind == "User" {
            let id = account
                .id
                .filter(|id| valid_id(*id))
                .ok_or("GitHub returned an invalid personal owner ID")?;
            return Ok(vec![id]);
        }

        let mut first = endpoint(api, &format!("orgs/{owner}/members"))?;
        first
            .query_pairs_mut()
            .append_pair("role", "admin")
            .append_pair("per_page", &PAGE_SIZE.to_string());
        let fetched = read_pages(
            &mut self.limits,
            client,
            api,
            token,
            &first,
            &self.administrator_pages,
            "invalid GitHub organization member page",
        )
        .await?;
        let mut ids = HashSet::new();
        let mut users = Vec::new();
        for member in fetched.iter().flat_map(|(_, page)| &page.items) {
            if !valid_id(member.id) || !ids.insert(member.id) {
                return Err("GitHub returned invalid organization owner IDs");
            }
            if users.len() == MAX_OWNER_ADMINISTRATORS {
                return Err("GitHub organization owners exceed the platform sync limit");
            }
            users.push(member.id);
        }
        self.administrator_pages = fetched.into_iter().collect();
        Ok(users)
    }

    /// Read the custom property values of an organization. A personal account has none.
    pub async fn owner_properties(
        &mut self,
        client: &Client,
        api: &Url,
        owner: &str,
        token: &HeaderValue,
    ) -> ReadResult<Option<OwnerProperties>> {
        let account = &self
            .inventory_source
            .as_ref()
            .ok_or("GitHub owner has not been identified")?
            .account;
        if account.kind == "User" {
            return Ok(None);
        }

        let mut first = endpoint(api, &format!("orgs/{owner}/properties/values"))?;
        first
            .query_pairs_mut()
            .append_pair("per_page", &PAGE_SIZE.to_string());
        let fetched = read_pages(
            &mut self.limits,
            client,
            api,
            token,
            &first,
            &self.property_pages,
            "invalid GitHub property page",
        )
        .await?;
        let mut repositories = OwnerProperties::new();
        for entry in fetched.iter().flat_map(|(_, page)| &page.items) {
            let name = entry
                .repository_full_name
                .split_once('/')
                .filter(|(login, name)| login.eq_ignore_ascii_case(owner) && valid_name(name))
                .map(|(_, name)| name.to_ascii_lowercase())
                .ok_or("GitHub returned invalid property repositories")?;
            let values = repository_properties(&entry.properties)?;
            if repositories.insert(name, values).is_some() {
                return Err("GitHub returned duplicate property repositories");
            }
        }
        self.property_pages = fetched.into_iter().collect();
        Ok(Some(repositories))
    }

    async fn inventory_source(
        &mut self,
        client: &Client,
        api: &Url,
        owner: &str,
        token: &HeaderValue,
    ) -> ReadResult<InventorySource> {
        let account_url = endpoint(api, &format!("users/{owner}"))?;
        let account: Account = self
            .limits
            .send(client.get(account_url), token, Api::Rest)
            .await?
            .json()
            .await
            .map_err(|_| "invalid GitHub owner response")?;
        if !account.login.eq_ignore_ascii_case(owner) {
            return Err("GitHub returned a different owner");
        }

        let mut url = match account.kind.as_str() {
            "Organization" => {
                let mut url = endpoint(api, &format!("orgs/{owner}/repos"))?;
                url.query_pairs_mut().append_pair("type", "all");
                url
            }
            "User" => {
                let viewer: Login = self
                    .limits
                    .send(client.get(endpoint(api, "user")?), token, Api::Rest)
                    .await?
                    .json()
                    .await
                    .map_err(|_| "invalid GitHub credential identity response")?;
                if !viewer.login.eq_ignore_ascii_case(owner) {
                    return Err("GitHub credential must belong to the configured personal owner");
                }
                let mut url = endpoint(api, "user/repos")?;
                url.query_pairs_mut().append_pair("affiliation", "owner");
                url
            }
            _ => return Err("unsupported GitHub owner type"),
        };
        url.query_pairs_mut()
            .append_pair("per_page", &PAGE_SIZE.to_string())
            .append_pair("sort", "created")
            .append_pair("direction", "asc");
        Ok(InventorySource { url, account })
    }

    pub async fn heads(
        &mut self,
        client: &Client,
        api: &Url,
        token: &HeaderValue,
        repositories: &[(&String, &Repository)],
    ) -> BTreeMap<String, ReadResult<Option<Commit>>> {
        let mut heads = BTreeMap::new();
        for batch in repositories.chunks(HEAD_BATCH_SIZE) {
            let results = self.head_batch(client, api, token, batch).await;
            match results {
                Ok(results) => {
                    for ((name, _), result) in batch.iter().zip(results) {
                        heads.insert((*name).clone(), result);
                    }
                }
                Err(error) => {
                    for (name, _) in batch {
                        heads.insert((*name).clone(), Err(error));
                    }
                }
            }
        }
        heads
    }

    /// Find the first CODEOWNERS file of each repository by asking only for object IDs.
    pub async fn ownership_files(
        &mut self,
        client: &Client,
        api: &Url,
        token: &HeaderValue,
        repositories: &[(&String, &Repository)],
    ) -> BTreeMap<String, ReadResult<Option<&'static str>>> {
        let mut files = BTreeMap::new();
        for batch in repositories.chunks(HEAD_BATCH_SIZE) {
            let results = self.ownership_batch(client, api, token, batch).await;
            for (index, (name, _)) in batch.iter().enumerate() {
                let result = match &results {
                    Ok(results) => results[index],
                    Err(error) => Err(*error),
                };
                files.insert((*name).clone(), result);
            }
        }
        files
    }

    async fn ownership_batch(
        &mut self,
        client: &Client,
        api: &Url,
        token: &HeaderValue,
        batch: &[(&String, &Repository)],
    ) -> ReadResult<Vec<ReadResult<Option<&'static str>>>> {
        let (nodes, failed) = self
            .graphql_nodes(client, api, token, OWNERSHIP_QUERY, batch)
            .await?;
        Ok(nodes
            .into_iter()
            .enumerate()
            .map(|(index, node)| {
                if failed.contains(&index) {
                    return Err("GitHub GraphQL ownership read failed");
                }
                let node: OwnershipNode =
                    serde_json::from_value(node.ok_or("GitHub omitted a repository node")?)
                        .map_err(|_| "invalid GitHub ownership response")?;
                Ok(OWNERSHIP_FILES
                    .into_iter()
                    .zip([node.first, node.second, node.third])
                    .find_map(|(path, object)| object.and_then(|blob| blob.id).map(|_| path)))
            })
            .collect())
    }

    /// Run a node query for a batch and return its nodes and the indexes GitHub reports as failed.
    async fn graphql_nodes(
        &mut self,
        client: &Client,
        api: &Url,
        token: &HeaderValue,
        query: &str,
        batch: &[(&String, &Repository)],
    ) -> ReadResult<(Vec<Option<Value>>, HashSet<usize>)> {
        let ids: Vec<_> = batch.iter().map(|(_, repo)| &repo.node_id).collect();
        let request = client
            .post(endpoint(api, "graphql")?)
            .json(&json!({ "query": query, "variables": { "ids": ids } }));
        let response = self.limits.send(request, token, Api::GraphQl).await?;
        let retry_after = retry_deadline(response.headers(), SystemTime::now());
        let graph: GraphQl = response
            .json()
            .await
            .map_err(|_| "invalid GitHub GraphQL response")?;
        if graph
            .errors
            .iter()
            .any(|error| error.kind == "RATE_LIMITED" || is_rate_error(&error.message))
        {
            if retry_after.is_some() || !self.limits.primary_active(Api::GraphQl) {
                self.limits.pause_secondary(Api::GraphQl, retry_after);
            }
            return Err("GitHub rate limited the GraphQL request");
        }
        self.limits.clear_secondary_history(Api::GraphQl);

        let mut failed = HashSet::new();
        for error in &graph.errors {
            let [field, index, ..] = error.path.as_slice() else {
                return Err("GitHub GraphQL query failed");
            };
            if field != "nodes" {
                return Err("GitHub GraphQL query failed");
            }
            let index = index
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .filter(|&index| index < batch.len())
                .ok_or("invalid GitHub GraphQL error path")?;
            failed.insert(index);
        }
        let nodes = graph
            .data
            .and_then(|data| data.nodes)
            .filter(|nodes| nodes.len() == batch.len())
            .ok_or("GitHub did not return the requested batch")?;
        Ok((nodes, failed))
    }

    async fn head_batch(
        &mut self,
        client: &Client,
        api: &Url,
        token: &HeaderValue,
        batch: &[(&String, &Repository)],
    ) -> ReadResult<Vec<ReadResult<Option<Commit>>>> {
        let (nodes, failed) = self
            .graphql_nodes(client, api, token, HEAD_QUERY, batch)
            .await?;
        Ok(nodes
            .into_iter()
            .zip(batch)
            .enumerate()
            .map(|(index, (node, (_, repo)))| {
                if failed.contains(&index) {
                    return Err("GitHub GraphQL head read failed");
                }
                let node: Node =
                    serde_json::from_value(node.ok_or("GitHub omitted a repository node")?)
                        .map_err(|_| "invalid GitHub default branch response")?;
                let Some(branch) = node.branch else {
                    return Ok(None);
                };
                if branch.name != repo.default_branch
                    || !matches!(branch.target.oid.len(), 40 | 64)
                    || !branch
                        .target
                        .oid
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit())
                {
                    return Err("GitHub returned an inconsistent default branch head");
                }
                Ok(Some(branch.target))
            })
            .collect())
    }
}

async fn read_pages<T: Clone + DeserializeOwned>(
    limits: &mut Limits,
    client: &Client,
    api: &Url,
    token: &HeaderValue,
    first: &Url,
    cache: &HashMap<Url, Page<T>>,
    invalid: &'static str,
) -> ReadResult<Vec<(Url, Page<T>)>> {
    let mut url = first.clone();
    let mut page_number = 1;
    let mut seen = HashSet::new();
    let mut pages = Vec::new();
    loop {
        if !seen.insert(url.clone()) {
            return Err("GitHub returned a pagination loop");
        }
        let cached = cache.get(&url);
        let mut request = client.get(url.clone());
        if let Some(etag) = cached.and_then(|page| page.etag.as_ref()) {
            request = request.header(IF_NONE_MATCH, etag);
        }
        let response = limits.send(request, token, Api::Rest).await?;
        let next = next_link(response.headers(), api)?;

        let page = if response.status() == StatusCode::NOT_MODIFIED {
            let mut page = cached.cloned().ok_or("GitHub returned an uncached 304")?;
            // A 304 may omit Link. Probe past a full terminal page in case
            // an item was appended without changing that page's body.
            page.next = next.or(page.next);
            if page.next.is_none() && page.items.len() == PAGE_SIZE {
                page.next = Some(numbered_page(first, page_number + 1));
            }
            page
        } else {
            Page {
                next,
                etag: response.headers().get(ETAG).cloned(),
                items: response.json().await.map_err(|_| invalid)?,
            }
        };
        let next = page.next.clone();
        pages.push((url, page));
        let Some(next) = next else { break };
        url = next;
        page_number += 1;
    }
    Ok(pages)
}

fn repository_properties(
    properties: &[PropertyValue],
) -> ReadResult<BTreeMap<String, PropertyText>> {
    let mut values = BTreeMap::new();
    for property in properties {
        let Some(value) = &property.value else {
            continue;
        };
        let texts = match value {
            PropertyText::One(text) => std::slice::from_ref(text),
            PropertyText::Many(texts) => texts.as_slice(),
        };
        if texts.is_empty() {
            continue;
        }
        let distinct: HashSet<_> = texts.iter().collect();
        if !valid_property_text(&property.property_name)
            || !texts.iter().all(|text| valid_property_text(text))
            || texts.len() > MAX_PROPERTY_TEXTS
            || distinct.len() != texts.len()
            || values
                .insert(property.property_name.clone(), value.clone())
                .is_some()
        {
            return Err("GitHub returned invalid property values");
        }
    }
    if values.len() > MAX_PROPERTIES {
        return Err("GitHub returned too many repository properties");
    }
    Ok(values)
}

fn valid_property_text(text: &str) -> bool {
    (1..=MAX_PROPERTY_TEXT_LENGTH).contains(&text.chars().count())
}

fn valid_id(id: u64) -> bool {
    (1..=i64::MAX.cast_unsigned()).contains(&id)
}

fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch.chars().count() <= 255
        && !branch
            .chars()
            .any(|character| character.is_whitespace() || character == '\0')
}

fn next_link(headers: &HeaderMap, api: &Url) -> ReadResult<Option<Url>> {
    for value in headers.get_all(LINK) {
        let value = value
            .to_str()
            .map_err(|_| "invalid GitHub pagination header")?;
        for link in value.split(',') {
            let Some((target, parameters)) = link.trim().split_once('>') else {
                return Err("invalid GitHub pagination header");
            };
            if parameters
                .split(';')
                .any(|parameter| parameter.trim() == "rel=\"next\"")
            {
                let url = target
                    .strip_prefix('<')
                    .and_then(|target| api.join(target).ok())
                    .filter(|url| {
                        url.origin() == api.origin()
                            && url.username().is_empty()
                            && url.password().is_none()
                            && url.fragment().is_none()
                    })
                    .ok_or("invalid GitHub pagination destination")?;
                return Ok(Some(url));
            }
        }
    }
    Ok(None)
}

fn endpoint(api: &Url, path: &str) -> ReadResult<Url> {
    api.join(path).map_err(|_| "invalid GitHub API address")
}

fn numbered_page(first: &Url, page: usize) -> Url {
    let mut url = first.clone();
    url.query_pairs_mut().append_pair("page", &page.to_string());
    url
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Api {
    Rest,
    GraphQl,
}

#[derive(Default)]
struct Limits {
    rest: Option<SystemTime>,
    graphql: Option<SystemTime>,
    secondary: Option<(Api, SystemTime)>,
    secondary_failures: u8,
}

impl Limits {
    fn primary_active(&self, api: Api) -> bool {
        match api {
            Api::Rest => self.rest,
            Api::GraphQl => self.graphql,
        }
        .is_some_and(|until| until > SystemTime::now())
    }

    fn pause_secondary(&mut self, api: Api, retry: Option<SystemTime>) {
        let fallback = Duration::from_secs(60 * (1 << self.secondary_failures));
        self.secondary = retry
            .or_else(|| SystemTime::now().checked_add(fallback))
            .map(|until| (api, until));
        self.secondary_failures = (self.secondary_failures + 1).min(6);
    }

    fn clear_secondary_history(&mut self, api: Api) {
        if self
            .secondary
            .is_some_and(|(penalized, _)| penalized == api)
        {
            self.secondary = None;
            self.secondary_failures = 0;
        }
    }

    async fn send(
        &mut self,
        request: RequestBuilder,
        token: &HeaderValue,
        api: Api,
    ) -> ReadResult<Response> {
        let now = SystemTime::now();
        if self.primary_active(api) || self.secondary.is_some_and(|(_, until)| until > now) {
            return Err("GitHub rate-limit backoff is active");
        }
        let response = request
            .header(AUTHORIZATION, token)
            .header(ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .map_err(|_| "GitHub request failed")?;
        let status = response.status();
        let headers = response.headers();
        let now = SystemTime::now();
        let exhausted = headers
            .get("x-ratelimit-remaining")
            .is_some_and(|value| value == "0");
        if exhausted {
            let reset = headers
                .get("x-ratelimit-reset")
                .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
                .and_then(|seconds| {
                    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
                })
                .filter(|&reset| reset > now)
                .or_else(|| now.checked_add(Duration::from_secs(60)));
            *match api {
                Api::Rest => &mut self.rest,
                Api::GraphQl => &mut self.graphql,
            } = reset;
        }

        if status == StatusCode::OK
            || (matches!(api, Api::Rest) && status == StatusCode::NOT_MODIFIED)
        {
            if api == Api::Rest {
                self.clear_secondary_history(api);
            }
            return Ok(response);
        }

        let retry = retry_deadline(headers, now);
        let secondary = retry.is_some()
            || status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::FORBIDDEN
                && !exhausted
                && response.json::<Value>().await.is_ok_and(|body| {
                    let rate_message = |value: &Value| {
                        value
                            .get("message")
                            .and_then(Value::as_str)
                            .is_some_and(is_rate_error)
                    };
                    rate_message(&body)
                        || body
                            .get("errors")
                            .and_then(Value::as_array)
                            .is_some_and(|errors| errors.iter().any(rate_message))
                }));
        if secondary {
            if retry.is_some() || !exhausted {
                self.pause_secondary(api, retry);
            }
            return Err("GitHub rate limited the request");
        }
        if exhausted {
            return Err("GitHub primary rate limit is exhausted");
        }
        Err(match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => "GitHub denied access",
            StatusCode::NOT_FOUND => "GitHub could not find the requested resource",
            _ => "GitHub returned an unsuccessful response",
        })
    }
}

fn is_rate_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("rate limit") || message.contains("abuse detection")
}

fn retry_deadline(headers: &HeaderMap, now: SystemTime) -> Option<SystemTime> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    if let Ok(seconds) = value.parse::<u64>() {
        return now.checked_add(Duration::from_secs(seconds));
    }
    httpdate::parse_http_date(value).ok()
}
