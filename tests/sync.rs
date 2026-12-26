mod support;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    env::VarError,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use chrono::DateTime;
use github_collector::{Collector, Config, init_logging};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};
use url::Url;

const TOKEN: &str = "synthetic-github-credential";
const BETA_TOKEN: &str = "synthetic-beta-credential";
const LEDGER: &str = "/v1/facts/platform-syncs";
const MEMBERS: &str = "/orgs/acme/members";
const PROPERTIES: &str = "/orgs/acme/properties/values";
const PUSH1: &str = "2026-11-01T10:00:00Z";
const PUSH2: &str = "2026-11-01T11:00:00Z";
const SHA1: &str = "1111111111111111111111111111111111111111";
const SHA2: &str = "2222222222222222222222222222222222222222";

struct Mock {
    url: Url,
    state: Shared,
    task: JoinHandle<()>,
}

type Shared = Arc<Mutex<Script>>;

#[derive(Default)]
struct Script {
    replies: VecDeque<Reply>,
    received: Vec<Received>,
    // Without its entry a request to collaborators, members, property values or ownership gets a
    // 404 and stays out of the record.
    scripted: HashSet<&'static str>,
}

struct Received {
    path: Uri,
    headers: HeaderMap,
    body: Value,
}

struct Reply {
    status: StatusCode,
    headers: Vec<(&'static str, String)>,
    body: Option<Value>,
}

impl Mock {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let state = Shared::default();
        let app = Router::new().fallback(receive).with_state(state.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, state, task }
    }

    fn script_access(&self) {
        self.state.lock().unwrap().scripted.insert("access");
    }

    fn script_administrators(&self) {
        self.state.lock().unwrap().scripted.insert("administrators");
    }

    fn script_properties(&self) {
        self.state.lock().unwrap().scripted.insert("properties");
    }

    fn script_ownership(&self) {
        self.state.lock().unwrap().scripted.insert("ownership");
    }

    fn plan(&self, replies: impl IntoIterator<Item = Reply>) {
        let mut script = self.state.lock().unwrap();
        assert!(script.replies.is_empty());
        assert!(script.received.is_empty());
        script.replies.extend(replies);
    }

    fn take(&self, paths: &[&str]) -> Vec<Received> {
        let mut script = self.state.lock().unwrap();
        assert_eq!(script.replies.len(), 0, "unused mock replies");
        let received = std::mem::take(&mut script.received);
        assert_eq!(
            received.iter().map(|r| r.path.path()).collect::<Vec<_>>(),
            paths
        );
        for request in &received {
            if request.path.path() == LEDGER {
                assert!(!request.headers.contains_key("authorization"));
            } else {
                let authorization = request.headers["authorization"].to_str().unwrap();
                if request.path.path() == "/graphql" {
                    assert!(
                        authorization == format!("Bearer {TOKEN}")
                            || authorization == format!("Bearer {BETA_TOKEN}")
                    );
                } else {
                    let token = if request.path.path().split('/').any(|part| part == "beta") {
                        BETA_TOKEN
                    } else {
                        TOKEN
                    };
                    assert_eq!(authorization, format!("Bearer {token}"));
                }
            }
        }
        received
    }

    fn collector(&self, scopes: &str) -> Collector {
        self.collector_with(scopes, &[])
    }

    fn collector_with(&self, scopes: &str, extra: &[(&'static str, &'static str)]) -> Collector {
        let values = HashMap::from([
            ("GITHUB_COLLECTOR_SCOPES", scopes),
            ("GITHUB_COLLECTOR_LEDGER_URL", self.url.as_str()),
            ("GITHUB_COLLECTOR_TOKEN_ACME", TOKEN),
            ("GITHUB_COLLECTOR_TOKEN_BETA", BETA_TOKEN),
        ])
        .into_iter()
        .chain(extra.iter().copied())
        .collect::<HashMap<_, _>>();
        let config = Config::from_lookup(|key| {
            values
                .get(key)
                .map(ToString::to_string)
                .ok_or(VarError::NotPresent)
        })
        .unwrap();
        Collector::with_github_url(config, self.url.clone()).unwrap()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn receive(State(state): State<Shared>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, 1024 * 1024).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    let mut script = state.lock().unwrap();
    if !script.scripted.contains("access") && parts.uri.path().ends_with("/collaborators") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !script.scripted.contains("administrators") && parts.uri.path().ends_with("/members") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !script.scripted.contains("properties") && parts.uri.path().ends_with("/properties/values") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !script.scripted.contains("ownership")
        && body["query"]
            .as_str()
            .is_some_and(|query| query.contains("OwnershipFiles"))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    script.received.push(Received {
        path: parts.uri,
        headers: parts.headers,
        body,
    });
    let Some(reply) = script.replies.pop_front() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut response = match reply.body {
        Some(body) => (reply.status, Json(body)).into_response(),
        None => reply.status.into_response(),
    };
    for (key, value) in reply.headers {
        response.headers_mut().insert(key, value.parse().unwrap());
    }
    response
}

impl Reply {
    fn status(status: u16) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap(),
            headers: vec![],
            body: None,
        }
    }

    fn ok(body: Value) -> Self {
        Self {
            body: Some(body),
            ..Self::status(200)
        }
    }

    fn header(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((key, value.into()));
        self
    }
}

fn login(owner: &str, kind: &str) -> Reply {
    Reply::ok(json!({"login": owner, "type": kind, "id": 42}))
}

/// The number GitHub keeps for the repository of a fixture name.
fn number(name: &str) -> u64 {
    name.bytes()
        .fold(1, |number, byte| number * 31 % 1_000_003 + u64::from(byte))
}

fn repo(owner: &str, name: &str, pushed: Option<&str>, archived: bool) -> Value {
    json!({
        "id": number(name), "node_id": format!("id-{name}"), "name": name, "owner": {"login": owner},
        "default_branch": "main", "fork": name == "fork", "archived": archived, "pushed_at": pushed,
    })
}

fn node(sha: &str) -> Value {
    json!({"defaultBranchRef": {"name": "main", "target": {"oid": sha, "committedDate": PUSH1}}})
}

fn graph(nodes: &Value) -> Reply {
    Reply::ok(json!({"data": {"nodes": nodes}}))
}

fn assert_heads(payload: &Value, expected: &[(&str, &str)]) {
    let heads = payload["heads"].as_array().unwrap();
    let actual: Vec<_> = heads
        .iter()
        .map(|head| {
            assert_eq!(head["branch"], "main");
            assert_eq!(head["committed_at"], "2026-11-01T10:00:00.000000Z");
            let observed =
                DateTime::parse_from_rfc3339(head["observed_at"].as_str().unwrap()).unwrap();
            let completed =
                DateTime::parse_from_rfc3339(payload["completed_at"].as_str().unwrap()).unwrap();
            assert!(observed <= completed);
            (
                head["name"].as_str().unwrap(),
                head["commit_sha"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(actual, expected);
}

fn assert_batch(request: &Received, ids: &[&str]) {
    assert_eq!(request.body["variables"]["ids"], json!(ids));
    let query = request.body["query"].as_str().unwrap();
    assert!(query.contains("defaultBranchRef"));
    assert!(query.contains("oid committedDate"));
}

// @verifies REQ-0003 REQ-0004
#[tokio::test]
async fn cycles_cache_pages_and_publish_inventory_and_changed_heads() {
    const LIST: &str = "/orgs/acme/repos";
    let mock = Mock::start().await;
    let page2 = format!(
        "<{}orgs/acme/repos?per_page=100&page=2>; rel=\"next\"",
        mock.url
    );
    let mut collector = mock.collector("Acme/*,acme/gone");

    mock.plan([
        login("Acme", "Organization"),
        Reply::ok(json!([
            repo("acme", "active", Some(PUSH1), false),
            repo("acme", "fork", None, true)
        ]))
        .header("etag", "\"p1\"")
        .header("link", page2.clone()),
        Reply::ok(json!([repo("acme", "gone", Some(PUSH1), false)])).header("etag", "\"p2\""),
        graph(&json!([node(SHA1), node(SHA1)])),
        Reply::status(204),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let first = mock.take(&["/users/acme", LIST, LIST, "/graphql", LEDGER, LEDGER]);
    assert!(first[2].path.query().unwrap().contains("page=2"));
    assert_batch(&first[3], &["id-active", "id-gone"]);
    let payload = &first[4].body;
    assert_eq!(payload["scope"], "acme/*");
    assert_eq!(payload["sender"], "github-collector");
    assert_eq!(payload["platform"], "github");
    assert_eq!(payload["host"], "github.com");
    assert_eq!(
        payload["inventory"][0]["last_activity_at"],
        "2026-11-01T10:00:00.000000Z"
    );
    assert_eq!(
        payload["inventory"][1],
        json!({
            "name": "fork", "platform_id": number("fork"), "default_branch": "main", "archived": true, "fork": true, "public": true, "last_activity_at": null
        })
    );
    assert_heads(payload, &[("active", SHA1), ("gone", SHA1)]);
    assert_eq!(first[5].body["inventory"], json!([payload["inventory"][2]]));
    assert_eq!(first[5].body["heads"], json!([payload["heads"][1]]));

    mock.plan([
        Reply::status(304),
        Reply::status(304),
        Reply::status(204),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let unchanged = mock.take(&[LIST, LIST, LEDGER, LEDGER]);
    assert_eq!(unchanged[0].headers["if-none-match"], "\"p1\"");
    assert_eq!(unchanged[1].headers["if-none-match"], "\"p2\"");
    assert_eq!(unchanged[2].body["inventory"], payload["inventory"]);
    assert_heads(&unchanged[2].body, &[]);
    assert_heads(&unchanged[3].body, &[]);

    mock.plan([
        Reply::ok(json!([
            repo("acme", "active", Some(PUSH2), false),
            repo("acme", "fork", None, false),
            repo("acme", "empty", None, false),
        ]))
        .header("etag", "\"changed\""),
        graph(&json!([node(SHA2), {"defaultBranchRef": null}, node(SHA1)])),
        Reply::status(204),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let changed = mock.take(&[LIST, "/graphql", LEDGER, LEDGER]);
    assert_batch(&changed[1], &["id-active", "id-empty", "id-fork"]);
    assert_heads(&changed[2].body, &[("active", SHA2), ("fork", SHA1)]);
    assert_eq!(changed[2].body["inventory"].as_array().unwrap().len(), 3);
    assert_eq!(changed[2].body["inventory"][2]["archived"], false);
    assert_eq!(changed[3].body["inventory"], json!([]));
    assert_heads(&changed[3].body, &[]);

    mock.plan([
        Reply::ok(json!([
            repo("acme", "active", Some(PUSH1), false),
            repo("acme", "fork", None, false),
            repo("acme", "empty", None, false),
        ])),
        graph(&json!([node(SHA2)])),
        Reply::status(204),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let same_head = mock.take(&[LIST, "/graphql", LEDGER, LEDGER]);
    assert_batch(&same_head[1], &["id-active"]);
    assert_heads(&same_head[2].body, &[]);
}

// @verifies REQ-0003 REQ-0004
#[tokio::test]
async fn checks_past_a_304_on_a_full_terminal_page_and_rebatches_after_restart() {
    const LIST: &str = "/orgs/acme/repos";
    let mock = Mock::start().await;
    let mut collector = mock.collector("acme/*");
    let first_page = (0..100)
        .map(|index| repo("acme", &format!("repo-{index:03}"), Some(PUSH1), false))
        .collect::<Vec<_>>();
    let page2 =
        Reply::ok(json!([repo("acme", "repo-100", Some(PUSH2), false)])).header("etag", "\"p2\"");
    let first_nodes = graph(&json!(vec![node(SHA1); 100]));
    mock.plan([
        login("acme", "Organization"),
        Reply::ok(json!(first_page)).header("etag", "\"p1\""),
        first_nodes,
        Reply::status(204),
    ]);
    collector.cycle().await;
    let initial = mock.take(&["/users/acme", LIST, "/graphql", LEDGER]);
    assert_eq!(
        initial[2].body["variables"]["ids"]
            .as_array()
            .unwrap()
            .len(),
        100
    );

    mock.plan([
        Reply::status(304),
        page2,
        graph(&json!([node(SHA2)])),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let appended = mock.take(&[LIST, LIST, "/graphql", LEDGER]);
    assert!(appended[1].path.query().unwrap().contains("page=2"));
    assert_batch(&appended[2], &["id-repo-100"]);
    assert_eq!(appended[3].body["inventory"].as_array().unwrap().len(), 101);
    assert_heads(&appended[3].body, &[("repo-100", SHA2)]);

    let mut restarted = mock.collector("acme/*");
    let link = format!(
        "<{}orgs/acme/repos?per_page=100&page=2>; rel=\"next\"",
        mock.url
    );
    mock.plan([
        login("acme", "Organization"),
        Reply::ok(json!(first_page)).header("link", link),
        Reply::ok(json!([repo("acme", "repo-100", Some(PUSH2), false)])),
        graph(&json!(vec![node(SHA1); 100])),
        graph(&json!([node(SHA2)])),
        Reply::status(204),
    ]);
    restarted.cycle().await;
    let restarted = mock.take(&["/users/acme", LIST, LIST, "/graphql", "/graphql", LEDGER]);
    assert!(!restarted[1].headers.contains_key("if-none-match"));
    assert_eq!(
        restarted[3].body["variables"]["ids"]
            .as_array()
            .unwrap()
            .len(),
        100
    );
    assert_batch(&restarted[4], &["id-repo-100"]);
    assert_eq!(restarted[5].body["heads"].as_array().unwrap().len(), 101);
}

// @verifies REQ-0003 REQ-0004
#[tokio::test]
async fn failed_reads_omit_only_affected_scopes_and_recover_next_cycle() {
    let mock = Mock::start().await;
    let mut collector = mock.collector("acme/*,acme/a,acme/b,beta/*");
    let list = || {
        Reply::ok(json!([
            repo("acme", "a", Some(PUSH1), false),
            repo("acme", "b", Some(PUSH1), false),
            repo("acme", "outside", Some(PUSH1), true),
        ]))
        .header("etag", "\"repos\"")
    };
    mock.plan([
        login("acme", "Organization"),
        list(),
        Reply::ok(json!({
            "data": {"nodes": [null, node(SHA1)]},
            "errors": [{"message": TOKEN, "path": ["nodes", 0]}],
        })),
        Reply::status(204),
        login("beta", "Organization"),
        Reply::status(502),
    ]);
    collector.cycle().await;
    let first = mock.take(&[
        "/users/acme",
        "/orgs/acme/repos",
        "/graphql",
        LEDGER,
        "/users/beta",
        "/orgs/beta/repos",
    ]);
    assert_eq!(first[3].body["scope"], "acme/b");
    assert_heads(&first[3].body, &[("b", SHA1)]);

    mock.plan([
        Reply::status(304),
        graph(&json!([node(SHA2)])),
        Reply::status(204),
        Reply::status(204),
        Reply::status(204),
        Reply::ok(json!([])),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let recovered = mock.take(&[
        "/orgs/acme/repos",
        "/graphql",
        LEDGER,
        LEDGER,
        LEDGER,
        "/orgs/beta/repos",
        LEDGER,
    ]);
    assert_batch(&recovered[1], &["id-a"]);
    assert_heads(&recovered[2].body, &[("a", SHA2), ("b", SHA1)]);
    assert_eq!(recovered[2].body["heads"][1], first[3].body["heads"][0]);
    assert_eq!(recovered[3].body["scope"], "acme/a");
    assert_heads(&recovered[4].body, &[]);
    assert_eq!(recovered[6].body["scope"], "beta/*");
}

// @verifies REQ-0003 REQ-0004
#[tokio::test]
async fn personal_inventory_uses_owner_credentials_and_retries_original_snapshot() {
    let mock = Mock::start().await;
    let mut collector = mock.collector("Acme/repo,acme/REPO");
    mock.plan([
        login("acme", "User"),
        login("acme", "User"),
        Reply::ok(json!([
            repo("acme", "elsewhere", Some(PUSH1), false),
            repo("acme", "Repo", Some(PUSH1), false)
        ]))
        .header("etag", "\"owned\""),
        graph(&json!([node(SHA1)])),
        Reply::status(500),
    ]);
    collector.cycle().await;
    let first = mock.take(&["/users/acme", "/user", "/user/repos", "/graphql", LEDGER]);
    assert!(first[2].path.query().unwrap().contains("affiliation=owner"));
    assert_batch(&first[3], &["id-Repo"]);
    assert_eq!(first[4].body["inventory"].as_array().unwrap().len(), 1);
    assert_heads(&first[4].body, &[("Repo", SHA1)]);

    mock.plan([Reply::status(304), Reply::status(204), Reply::status(204)]);
    collector.cycle().await;
    let retried = mock.take(&["/user/repos", LEDGER, LEDGER]);
    assert_eq!(retried[1].body, first[4].body);
    assert_heads(&retried[2].body, &[]);
    assert_ne!(
        retried[2].body["completed_at"],
        first[4].body["completed_at"]
    );
}

// @verifies REQ-0005
#[tokio::test]
async fn retry_after_and_graphql_primary_reset_are_respected_across_cycles() {
    let mock = Mock::start().await;
    let mut collector = mock.collector("acme/*,beta/*");
    let reset = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 120;
    mock.plan([
        login("acme", "Organization"),
        Reply::status(429).header("retry-after", "120"),
        login("beta", "Organization"),
        Reply::ok(json!([repo("beta", "repo", Some(PUSH1), false)])).header("etag", "\"beta\""),
        Reply::ok(json!({"errors": [{"type": "RATE_LIMITED", "message": TOKEN}]}))
            .header("x-ratelimit-remaining", "0")
            .header("x-ratelimit-reset", reset.to_string()),
    ]);
    collector.cycle().await;
    mock.take(&[
        "/users/acme",
        "/orgs/acme/repos",
        "/users/beta",
        "/orgs/beta/repos",
        "/graphql",
    ]);

    mock.plan([Reply::status(304)]);
    collector.cycle().await;
    let remaining = mock.take(&["/orgs/beta/repos"]);
    assert_eq!(remaining[0].headers["if-none-match"], "\"beta\"");
}

struct Run {
    logs: Vec<Value>,
    raw: String,
}

impl Run {
    fn lines(&self, message: &str) -> Vec<&Value> {
        self.logs
            .iter()
            .filter(|line| line["message"] == message)
            .collect()
    }
}

async fn run_cycles(scopes: &'static str, ledger: String, api: String, cycles: u8) -> Run {
    run_cycles_with(scopes, ledger, api, cycles, vec![]).await
}

async fn run_cycles_with(
    scopes: &'static str,
    ledger: String,
    api: String,
    cycles: u8,
    extra: Vec<(&'static str, String)>,
) -> Run {
    let child = tokio::task::spawn_blocking(move || {
        support::command(std::env::current_exe().unwrap())
            .args(["--exact", "cycle_child", "--nocapture"])
            .env("GITHUB_COLLECTOR_TEST_API", &api)
            .env("GITHUB_COLLECTOR_TEST_CYCLES", cycles.to_string())
            .env("GITHUB_COLLECTOR_LEDGER_URL", &ledger)
            .env("GITHUB_COLLECTOR_SCOPES", scopes)
            .env("GITHUB_COLLECTOR_TOKEN_ACME", TOKEN)
            .env("GITHUB_COLLECTOR_TOKEN_BETA", BETA_TOKEN)
            .envs(extra)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(child.status.success());
    assert!(!String::from_utf8(child.stdout).unwrap().contains(TOKEN));
    let raw = String::from_utf8(child.stderr).unwrap();
    let logs = raw
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    Run { logs, raw }
}

fn request_id(request: &Received) -> String {
    let id = request.headers["x-request-id"].to_str().unwrap();
    let parsed = uuid::Uuid::parse_str(id).unwrap();
    assert_eq!(parsed.get_version_num(), 7);
    assert_eq!(parsed.hyphenated().to_string(), id);
    id.to_owned()
}

// @verifies REQ-0005 REQ-0007
#[tokio::test]
async fn platform_and_ledger_error_logs_omit_response_content_and_credentials() {
    let mock = Mock::start().await;
    mock.plan([
        login("acme", "Organization"),
        Reply::ok(json!([])),
        Reply {
            body: Some(json!({"message": TOKEN})),
            ..Reply::status(500)
        },
        login("beta", "Organization"),
        Reply {
            body: Some(json!({"message": TOKEN})),
            ..Reply::status(403)
        },
    ]);
    let endpoint = mock.url.to_string();
    let run = run_cycles("acme/*,beta/*", endpoint.clone(), endpoint, 1).await;
    let delivery = run.lines("ledger delivery");
    assert_eq!(delivery.len(), 1);
    assert_eq!(delivery[0]["level"], "WARN");
    assert_eq!(delivery[0]["owner"], "acme");
    let read = run.lines("github read failed");
    assert_eq!(read.len(), 1);
    assert_eq!(read[0]["level"], "WARN");
    assert_eq!(read[0]["owner"], "beta");
    assert!(!run.raw.contains(TOKEN));
    assert!(!run.raw.contains(BETA_TOKEN));
    assert!(!run.raw.contains("http://"));
    mock.take(&[
        "/users/acme",
        "/orgs/acme/repos",
        LEDGER,
        "/users/beta",
        "/orgs/beta/repos",
    ]);
}

// @verifies REQ-0011
#[tokio::test]
async fn github_is_read_through_the_proxy_and_the_ledger_reached_directly() {
    let mock = Mock::start().await;
    mock.plan([
        login("acme", "Organization"),
        Reply::ok(json!([])),
        Reply::status(204),
    ]);
    let proxy = mock.url.to_string();
    run_cycles_with(
        "acme/*",
        proxy.clone(),
        "http://github.test/".into(),
        1,
        vec![("HTTP_PROXY", proxy)],
    )
    .await;
    let received = mock.take(&["/users/acme", "/orgs/acme/repos", LEDGER]);
    let proxied: Vec<_> = received.iter().map(|request| request.path.host()).collect();
    assert_eq!(proxied, [Some("github.test"), Some("github.test"), None]);
}

// @verifies REQ-0004 REQ-0007
#[tokio::test]
async fn every_delivery_attempt_sends_its_own_request_id_that_its_log_lines_carry() {
    let mock = Mock::start().await;
    mock.plan([
        login("acme", "Organization"),
        Reply::ok(json!([])).header("etag", "\"acme\""),
        Reply::status(500),
        Reply::status(304),
        Reply::status(204),
        Reply::status(204),
    ]);
    let endpoint = mock.url.to_string();
    let run = run_cycles("acme/*", endpoint.clone(), endpoint, 2).await;
    let received = mock.take(&[
        "/users/acme",
        "/orgs/acme/repos",
        LEDGER,
        "/orgs/acme/repos",
        LEDGER,
        LEDGER,
    ]);
    let sent: Vec<_> = received
        .iter()
        .filter(|request| request.path.path() == LEDGER)
        .map(request_id)
        .collect();
    let logged: Vec<_> = run
        .lines("ledger delivery")
        .iter()
        .map(|line| line["span"]["request_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(sent, logged);
    assert_eq!(
        sent.iter().collect::<std::collections::HashSet<_>>().len(),
        3
    );
}

// @verifies REQ-0004 REQ-0007
#[tokio::test]
async fn the_outcome_of_a_delivery_is_one_line_with_level_reason_and_status() {
    for (status, level, reason) in [
        (204, "INFO", None),
        (400, "WARN", Some("ledger_rejected")),
        (413, "WARN", Some("ledger_rejected")),
        (500, "WARN", Some("ledger_unexpected_status")),
    ] {
        let mock = Mock::start().await;
        mock.plan([
            login("acme", "Organization"),
            Reply::ok(json!([])),
            Reply::status(status),
        ]);
        let endpoint = mock.url.to_string();
        let run = run_cycles("acme/*", endpoint.clone(), endpoint, 1).await;
        mock.take(&["/users/acme", "/orgs/acme/repos", LEDGER]);
        let lines = run.lines("ledger delivery");
        assert_eq!(lines.len(), 1, "status {status}");
        assert_eq!(lines[0]["level"], level);
        assert_eq!(lines[0]["owner"], "acme");
        assert_eq!(lines[0]["scope"], "acme/*");
        assert_eq!(lines[0]["ledger_status"], status);
        assert_eq!(lines[0].get("reason").and_then(Value::as_str), reason);
        assert!(lines[0]["duration_ms"].is_number());
    }
}

// @verifies REQ-0004 REQ-0007
#[tokio::test]
async fn a_refused_connection_is_a_warning_without_status_and_without_the_address() {
    let mock = Mock::start().await;
    mock.plan([login("acme", "Organization"), Reply::ok(json!([]))]);
    let api = mock.url.to_string();
    let run = run_cycles("acme/*", "http://127.0.0.1:1/".into(), api, 1).await;
    mock.take(&["/users/acme", "/orgs/acme/repos"]);
    let lines = run.lines("ledger delivery");
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["level"], "WARN");
    assert_eq!(lines[0]["reason"], "request_failed");
    assert!(lines[0].get("ledger_status").is_none());
    assert!(!run.raw.contains("127.0.0.1"));
}

#[tokio::test]
async fn cycle_child() {
    let Ok(endpoint) = std::env::var("GITHUB_COLLECTOR_TEST_API") else {
        return;
    };
    init_logging().unwrap();
    let config = Config::from_env().unwrap();
    let mut collector = Collector::with_github_url(config, endpoint.parse().unwrap()).unwrap();
    let cycles: u8 =
        std::env::var("GITHUB_COLLECTOR_TEST_CYCLES").map_or(1, |value| value.parse().unwrap());
    for _ in 0..cycles {
        collector.cycle().await;
    }
}

fn private(mut repository: Value) -> Value {
    repository["private"] = json!(true);
    repository
}

fn internal(mut repository: Value) -> Value {
    repository["private"] = json!(true);
    repository["visibility"] = json!("internal");
    repository
}

fn user(id: u64, permission: &str) -> Value {
    let levels = ["pull", "triage", "push", "maintain", "admin"];
    let granted = levels
        .iter()
        .position(|level| *level == permission)
        .unwrap();
    let permissions: serde_json::Map<_, _> = levels
        .iter()
        .enumerate()
        .map(|(index, level)| ((*level).to_string(), json!(index <= granted)))
        .collect();
    json!({"id": id, "login": "synthetic", "permissions": permissions})
}

fn access_entry<'a>(payload: &'a Value, name: &str) -> &'a Value {
    payload["inventory"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap()
}

const FAST: [(&str, &str); 2] = [
    ("GITHUB_COLLECTOR_INTERVAL_SECONDS", "1"),
    ("GITHUB_COLLECTOR_ACCESS_INTERVAL_SECONDS", "1"),
];

// @verifies REQ-0008
#[tokio::test]
async fn organization_administrators_are_paginated_and_reread_conditionally() {
    let mock = Mock::start().await;
    mock.script_administrators();
    let mut collector = mock.collector_with("acme/*", &FAST);
    mock.plan([
        login("acme", "Organization"),
        Reply::ok(json!([])).header("etag", "\"repos\""),
        Reply::ok(json!([{"id": 17}]))
            .header("etag", "\"owners-1\"")
            .header(
                "link",
                format!("<{MEMBERS}?role=admin&per_page=100&page=2>; rel=\"next\""),
            ),
        Reply::ok(json!([{"id": 23}])).header("etag", "\"owners-2\""),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let first = mock.take(&["/users/acme", "/orgs/acme/repos", MEMBERS, MEMBERS, LEDGER]);
    assert_eq!(first[2].path.query(), Some("role=admin&per_page=100"));
    assert_eq!(
        first[3].path.query(),
        Some("role=admin&per_page=100&page=2")
    );
    let first_report = &first[4].body["owner_administrators"];
    assert_eq!(first_report["coverage"], "known");
    assert_eq!(first_report["users"], json!([17, 23]));
    let read_at = DateTime::parse_from_rfc3339(first_report["read_at"].as_str().unwrap()).unwrap();
    let completed =
        DateTime::parse_from_rfc3339(first[4].body["completed_at"].as_str().unwrap()).unwrap();
    assert!(read_at <= completed);

    mock.plan([Reply::status(304), Reply::status(204)]);
    collector.cycle().await;
    let early = mock.take(&["/orgs/acme/repos", LEDGER]);
    assert!(early[1].body.get("owner_administrators").is_none());

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    mock.plan([
        Reply::status(304),
        Reply::status(304),
        Reply::status(304),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let due = mock.take(&["/orgs/acme/repos", MEMBERS, MEMBERS, LEDGER]);
    assert_eq!(due[1].headers["if-none-match"], "\"owners-1\"");
    assert_eq!(due[2].headers["if-none-match"], "\"owners-2\"");
    let refreshed = &due[3].body["owner_administrators"];
    assert_eq!(refreshed["coverage"], "known");
    assert_eq!(refreshed["users"], first_report["users"]);
    assert_ne!(refreshed["read_at"], first_report["read_at"]);
}

// @verifies REQ-0008
#[tokio::test]
async fn personal_owner_administrators_are_delivered_only_to_the_owner_scope() {
    let mock = Mock::start().await;
    mock.script_administrators();
    let mut collector = mock.collector("acme/*,acme/repo");
    mock.plan([
        login("acme", "User"),
        Reply::ok(json!({"login": "acme", "id": 42})),
        Reply::ok(json!([repo("acme", "repo", Some(PUSH1), false)])).header("etag", "\"repos\""),
        graph(&json!([node(SHA1)])),
        Reply::status(500),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let first = mock.take(&[
        "/users/acme",
        "/user",
        "/user/repos",
        "/graphql",
        LEDGER,
        LEDGER,
    ]);
    assert_eq!(first[4].body["scope"], "acme/*");
    assert_eq!(first[4].body["owner_administrators"]["coverage"], "known");
    assert_eq!(first[4].body["owner_administrators"]["users"], json!([42]));
    assert_eq!(first[5].body["scope"], "acme/repo");
    assert!(first[5].body.get("owner_administrators").is_none());

    mock.plan([
        Reply::status(304),
        Reply::status(204),
        Reply::status(204),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let retried = mock.take(&["/user/repos", LEDGER, LEDGER, LEDGER]);
    assert_eq!(retried[1].body, first[4].body);
    assert!(retried[2].body.get("owner_administrators").is_none());
}

// @verifies REQ-0008
#[tokio::test]
async fn denied_organization_administrator_reads_keep_inventory_and_repository_access() {
    for status in [403, 404] {
        let mock = Mock::start().await;
        mock.script_administrators();
        mock.script_access();
        let mut collector = mock.collector("acme/*");
        mock.plan([
            login("acme", "Organization"),
            Reply::ok(json!([repo("acme", "repo", Some(PUSH1), false)])),
            graph(&json!([node(SHA1)])),
            Reply::ok(json!([user(42, "admin")])),
            Reply::status(status),
            Reply::status(204),
        ]);
        collector.cycle().await;
        let cycle = mock.take(&[
            "/users/acme",
            "/orgs/acme/repos",
            "/graphql",
            "/repos/acme/repo/collaborators",
            MEMBERS,
            LEDGER,
        ]);
        let payload = &cycle[5].body;
        let report = &payload["owner_administrators"];
        assert_eq!(report["coverage"], "unknown");
        assert!(report.get("users").is_none());
        assert_eq!(
            access_entry(payload, "repo")["access"]["users"][0]["id"],
            42
        );
        assert_heads(payload, &[("repo", SHA1)]);
    }
}

// @verifies REQ-0004
#[tokio::test]
async fn a_renamed_repository_keeps_its_platform_id() {
    let mock = Mock::start().await;
    let mut collector = mock.collector("acme/*");
    let mut renamed = repo("acme", "before", Some(PUSH1), false);
    let before = renamed.clone();
    renamed["name"] = json!("after");
    mock.plan([
        login("acme", "Organization"),
        Reply::ok(json!([before])),
        graph(&json!([node(SHA1)])),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let first = mock.take(&["/users/acme", "/orgs/acme/repos", "/graphql", LEDGER]);
    mock.plan([
        Reply::ok(json!([renamed])),
        graph(&json!([node(SHA1)])),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let second = mock.take(&["/orgs/acme/repos", "/graphql", LEDGER]);

    let id = number("before");
    assert_eq!(access_entry(&first[3].body, "before")["platform_id"], id);
    assert_eq!(access_entry(&second[2].body, "after")["platform_id"], id);
}

// @verifies REQ-0006 REQ-0004
#[tokio::test]
async fn every_repository_sends_all_collaborators_and_whether_it_is_public() {
    let mock = Mock::start().await;
    mock.script_access();
    let mut collector = mock.collector("acme/*");
    mock.plan([
        login("acme", "Organization"),
        Reply::ok(json!([
            private(repo("acme", "closed", Some(PUSH1), false)),
            internal(repo("acme", "inside", Some(PUSH1), false)),
            repo("acme", "open", Some(PUSH1), false),
        ])),
        graph(&json!([node(SHA1), node(SHA1), node(SHA1)])),
        Reply::ok(json!([
            user(7, "pull"),
            user(8, "maintain"),
            user(9, "admin")
        ])),
        Reply::ok(json!([user(11, "triage")])),
        Reply::ok(json!([user(9, "admin"), user(10, "push")])),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let cycle = mock.take(&[
        "/users/acme",
        "/orgs/acme/repos",
        "/graphql",
        "/repos/acme/closed/collaborators",
        "/repos/acme/inside/collaborators",
        "/repos/acme/open/collaborators",
        LEDGER,
    ]);
    for read in &cycle[3..6] {
        let query = read.path.query().unwrap();
        assert!(query.contains("affiliation=all") && !query.contains("permission="));
    }

    let payload = &cycle[6].body;
    let closed = &access_entry(payload, "closed")["access"];
    assert_eq!(closed["coverage"], "all");
    assert_eq!(access_entry(payload, "closed")["public"], false);
    assert_eq!(access_entry(payload, "inside")["public"], false);
    assert_eq!(
        access_entry(payload, "inside")["access"]["users"][0]["id"],
        11
    );
    assert_eq!(access_entry(payload, "open")["public"], true);
    assert_eq!(
        closed["users"],
        json!([
            {"id": 7, "permission": "pull", "administrator": false},
            {"id": 8, "permission": "maintain", "administrator": false},
            {"id": 9, "permission": "admin", "administrator": true},
        ])
    );
    let read_at = DateTime::parse_from_rfc3339(closed["read_at"].as_str().unwrap()).unwrap();
    assert!(
        read_at <= DateTime::parse_from_rfc3339(payload["completed_at"].as_str().unwrap()).unwrap()
    );
    let open = &access_entry(payload, "open")["access"];
    assert_eq!(open["coverage"], "all");
    assert_eq!(
        open["users"],
        json!([
            {"id": 9, "permission": "admin", "administrator": true},
            {"id": 10, "permission": "push", "administrator": false},
        ])
    );
}

// @verifies REQ-0006
#[tokio::test]
async fn access_is_reread_conditionally_once_per_interval() {
    const COLLABORATORS: &str = "/repos/acme/closed/collaborators";
    let mock = Mock::start().await;
    mock.script_access();
    let mut collector = mock.collector_with("acme/*", &FAST);
    let list = || Reply::ok(json!([private(repo("acme", "closed", Some(PUSH1), false))]));
    mock.plan([
        login("acme", "Organization"),
        list().header("etag", "\"list\""),
        graph(&json!([node(SHA1)])),
        Reply::ok(json!([user(7, "push")])).header("etag", "\"users\""),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let first = mock.take(&[
        "/users/acme",
        "/orgs/acme/repos",
        "/graphql",
        COLLABORATORS,
        LEDGER,
    ]);
    let first_read = access_entry(&first[4].body, "closed")["access"]["read_at"].clone();

    mock.plan([Reply::status(304), Reply::status(204)]);
    collector.cycle().await;
    let early = mock.take(&["/orgs/acme/repos", LEDGER]);
    assert!(
        access_entry(&early[1].body, "closed")
            .get("access")
            .is_none()
    );

    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    mock.plan([Reply::status(304), Reply::status(304), Reply::status(204)]);
    collector.cycle().await;
    let due = mock.take(&["/orgs/acme/repos", COLLABORATORS, LEDGER]);
    assert_eq!(due[1].headers["if-none-match"], "\"users\"");
    let access = &access_entry(&due[2].body, "closed")["access"];
    assert_eq!(
        access["users"],
        json!([{"id": 7, "permission": "push", "administrator": false}])
    );
    assert_ne!(access["read_at"], first_read);
}

// @verifies REQ-0006
#[tokio::test]
async fn access_is_read_again_after_unarchiving_and_for_new_repositories() {
    let mock = Mock::start().await;
    mock.script_access();
    let mut collector = mock.collector("acme/*");
    let list = |archived| {
        Reply::ok(json!([private(repo(
            "acme",
            "closed",
            Some(PUSH1),
            archived
        ))]))
    };
    mock.plan([
        login("acme", "Organization"),
        list(true),
        Reply::status(204),
    ]);
    collector.cycle().await;
    mock.take(&["/users/acme", "/orgs/acme/repos", LEDGER]);

    mock.plan([
        list(false),
        graph(&json!([node(SHA1)])),
        Reply::ok(json!([user(7, "pull")])),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let unarchived = mock.take(&[
        "/orgs/acme/repos",
        "/graphql",
        "/repos/acme/closed/collaborators",
        LEDGER,
    ]);
    assert_eq!(
        access_entry(&unarchived[3].body, "closed")["access"]["users"][0]["id"],
        7
    );

    mock.plan([
        Reply::ok(json!([
            private(repo("acme", "closed", Some(PUSH1), false)),
            private(repo("acme", "fresh", Some(PUSH1), false)),
        ])),
        graph(&json!([node(SHA2)])),
        Reply::ok(json!([])),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let fresh = mock.take(&[
        "/orgs/acme/repos",
        "/graphql",
        "/repos/acme/fresh/collaborators",
        LEDGER,
    ]);
    assert!(
        access_entry(&fresh[3].body, "closed")
            .get("access")
            .is_none()
    );
    assert_eq!(
        access_entry(&fresh[3].body, "fresh")["access"]["users"],
        json!([])
    );
}

// @verifies REQ-0006 REQ-0005
#[tokio::test]
async fn a_rate_limited_access_read_leaves_access_out_and_pauses_requests() {
    let mock = Mock::start().await;
    mock.script_access();
    let mut collector = mock.collector("acme/*");
    mock.plan([
        login("acme", "Organization"),
        Reply::ok(json!([private(repo("acme", "closed", Some(PUSH1), false))])),
        graph(&json!([node(SHA1)])),
        Reply::status(429).header("retry-after", "120"),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let cycle = mock.take(&[
        "/users/acme",
        "/orgs/acme/repos",
        "/graphql",
        "/repos/acme/closed/collaborators",
        LEDGER,
    ]);
    assert!(
        access_entry(&cycle[4].body, "closed")
            .get("access")
            .is_none()
    );

    collector.cycle().await;
    mock.take(&[]);
}

fn property(name: &str, value: &Value) -> Value {
    json!({"property_name": name, "value": value})
}

// @verifies REQ-0009
#[tokio::test]
async fn organization_properties_are_paginated_reported_per_repository_and_reread_conditionally() {
    let mock = Mock::start().await;
    mock.script_properties();
    let mut collector = mock.collector_with("acme/*", &FAST);
    mock.plan([
        login("acme", "Organization"),
        Reply::ok(json!([
            repo("acme", "one", None, true),
            repo("acme", "two", None, true),
            repo("acme", "three", None, true)
        ]))
        .header("etag", "\"repos\""),
        Reply::ok(json!([{
            "repository_full_name": "acme/one",
            "properties": [
                property("team", &json!("core")),
                property("tiers", &json!(["gold", "silver"])),
                property("unset", &Value::Null),
            ],
        }]))
        .header("etag", "\"props-1\"")
        .header(
            "link",
            format!("<{PROPERTIES}?per_page=100&page=2>; rel=\"next\""),
        ),
        Reply::ok(json!([{
            "repository_full_name": "acme/two",
            "properties": [property("unset", &Value::Null)],
        }]))
        .header("etag", "\"props-2\""),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let first = mock.take(&[
        "/users/acme",
        "/orgs/acme/repos",
        PROPERTIES,
        PROPERTIES,
        LEDGER,
    ]);
    assert_eq!(first[2].path.query(), Some("per_page=100"));
    assert_eq!(first[3].path.query(), Some("per_page=100&page=2"));
    let payload = &first[4].body;
    assert!(payload.get("properties_unknown").is_none());
    let properties = |name| access_entry(payload, name)["properties"].clone();
    assert_eq!(
        properties("one"),
        json!({"team": "core", "tiers": ["gold", "silver"]})
    );
    assert_eq!(properties("two"), json!({}));
    assert_eq!(properties("three"), json!({}));

    mock.plan([Reply::status(304), Reply::status(204)]);
    collector.cycle().await;
    let early = mock.take(&["/orgs/acme/repos", LEDGER]);
    assert!(
        early[1].body["inventory"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry.get("properties").is_none())
    );

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    mock.plan([
        Reply::status(304),
        Reply::status(304),
        Reply::status(304),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let due = mock.take(&["/orgs/acme/repos", PROPERTIES, PROPERTIES, LEDGER]);
    assert_eq!(due[1].headers["if-none-match"], "\"props-1\"");
    assert_eq!(due[2].headers["if-none-match"], "\"props-2\"");
    assert_eq!(
        access_entry(&due[3].body, "one")["properties"],
        properties("one")
    );
}

// @verifies REQ-0009
#[tokio::test]
async fn denied_property_reads_report_unknown_and_keep_the_rest_of_the_sync() {
    for status in [403, 404] {
        let mock = Mock::start().await;
        mock.script_properties();
        let mut collector = mock.collector("acme/*");
        mock.plan([
            login("acme", "Organization"),
            Reply::ok(json!([repo("acme", "repo", Some(PUSH1), false)])),
            graph(&json!([node(SHA1)])),
            Reply::status(status),
            Reply::status(204),
        ]);
        collector.cycle().await;
        let cycle = mock.take(&[
            "/users/acme",
            "/orgs/acme/repos",
            "/graphql",
            PROPERTIES,
            LEDGER,
        ]);
        let payload = &cycle[4].body;
        assert_eq!(payload["properties_unknown"], true);
        assert!(access_entry(payload, "repo").get("properties").is_none());
        assert_heads(payload, &[("repo", SHA1)]);
    }
}

// @verifies REQ-0009
#[tokio::test]
async fn personal_accounts_have_no_properties() {
    let mock = Mock::start().await;
    mock.script_properties();
    let mut collector = mock.collector("acme/*");
    mock.plan([
        login("acme", "User"),
        Reply::ok(json!({"login": "acme", "id": 42})),
        Reply::ok(json!([repo("acme", "repo", Some(PUSH1), false)])),
        graph(&json!([node(SHA1)])),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let cycle = mock.take(&["/users/acme", "/user", "/user/repos", "/graphql", LEDGER]);
    let payload = &cycle[4].body;
    assert!(payload.get("properties_unknown").is_none());
    assert!(access_entry(payload, "repo").get("properties").is_none());
}

fn blob(id: &str) -> Value {
    json!({"id": id})
}

fn ownership_node(first: &Value, second: &Value, third: &Value) -> Value {
    json!({"first": first, "second": second, "third": third})
}

fn ownership_file(payload: &Value, name: &str) -> Value {
    access_entry(payload, name)["ownership_file"].clone()
}

// @verifies REQ-0010
#[tokio::test]
async fn the_first_existing_codeowners_location_is_reported_or_null_without_requesting_content() {
    let mock = Mock::start().await;
    mock.script_ownership();
    let mut collector = mock.collector("acme/*");
    let names = ["all", "docs", "empty", "folder", "github", "none", "root"];
    let repositories: Vec<_> = names
        .iter()
        .map(|name| repo("acme", name, Some(PUSH1), false))
        .collect();
    let nothing = Value::Null;
    mock.plan([
        login("acme", "Organization"),
        Reply::ok(json!(repositories)),
        graph(&json!(vec![node(SHA1); 7])),
        graph(&json!([
            ownership_node(&nothing, &blob("b"), &blob("c")),
            ownership_node(&nothing, &nothing, &blob("c")),
            ownership_node(&nothing, &nothing, &nothing),
            ownership_node(&json!({}), &nothing, &nothing),
            ownership_node(&blob("a"), &nothing, &nothing),
            ownership_node(&nothing, &nothing, &nothing),
            ownership_node(&nothing, &blob("b"), &nothing),
        ])),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let cycle = mock.take(&[
        "/users/acme",
        "/orgs/acme/repos",
        "/graphql",
        "/graphql",
        LEDGER,
    ]);

    let read = &cycle[3];
    let ids: Vec<_> = names.iter().map(|name| format!("id-{name}")).collect();
    assert_eq!(read.body["variables"]["ids"], json!(ids));
    let query = read.body["query"].as_str().unwrap();
    for path in [
        "HEAD:.github/CODEOWNERS",
        "HEAD:CODEOWNERS",
        "HEAD:docs/CODEOWNERS",
    ] {
        assert!(query.contains(path));
    }
    assert_eq!(query.matches("object(").count(), 3);
    assert_eq!(query.matches("{ id }").count(), 3);
    assert!(!query.contains("text") && !query.contains("byteSize"));

    let payload = &cycle[4].body;
    assert_eq!(ownership_file(payload, "github"), ".github/CODEOWNERS");
    assert_eq!(ownership_file(payload, "root"), "CODEOWNERS");
    assert_eq!(ownership_file(payload, "docs"), "docs/CODEOWNERS");
    assert_eq!(ownership_file(payload, "all"), "CODEOWNERS");
    for name in ["none", "empty", "folder"] {
        assert!(access_entry(payload, name)["ownership_file"].is_null());
        assert!(access_entry(payload, name).get("ownership_file").is_some());
    }
}

// @verifies REQ-0010
#[tokio::test]
async fn a_failed_ownership_read_leaves_the_field_out_and_the_scope_succeeds() {
    let mock = Mock::start().await;
    mock.script_ownership();
    let mut collector = mock.collector("acme/*");
    let list = || {
        Reply::ok(json!([
            repo("acme", "one", Some(PUSH1), false),
            repo("acme", "two", Some(PUSH1), false),
        ]))
        .header("etag", "\"repos\"")
    };
    let nothing = Value::Null;
    mock.plan([
        login("acme", "Organization"),
        list(),
        graph(&json!([node(SHA1), node(SHA1)])),
        Reply::status(502),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let failed = mock.take(&[
        "/users/acme",
        "/orgs/acme/repos",
        "/graphql",
        "/graphql",
        LEDGER,
    ]);
    for name in ["one", "two"] {
        assert!(
            access_entry(&failed[4].body, name)
                .get("ownership_file")
                .is_none()
        );
    }
    assert_heads(&failed[4].body, &[("one", SHA1), ("two", SHA1)]);

    mock.plan([
        Reply::status(304),
        Reply::ok(json!({
            "data": {"nodes": [null, ownership_node(&blob("a"), &nothing, &nothing)]},
            "errors": [{"message": TOKEN, "path": ["nodes", 0]}],
        })),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let partial = mock.take(&["/orgs/acme/repos", "/graphql", LEDGER]);
    assert!(
        access_entry(&partial[2].body, "one")
            .get("ownership_file")
            .is_none()
    );
    assert_eq!(
        ownership_file(&partial[2].body, "two"),
        ".github/CODEOWNERS"
    );
}

// @verifies REQ-0010
#[tokio::test]
async fn ownership_is_reread_once_per_interval_and_after_unarchiving() {
    let mock = Mock::start().await;
    mock.script_ownership();
    let mut collector = mock.collector_with("acme/*", &FAST);
    let list = |archived| Reply::ok(json!([repo("acme", "one", Some(PUSH1), archived)]));
    let nothing = Value::Null;
    let found = || graph(&json!([ownership_node(&nothing, &blob("b"), &nothing)]));
    mock.plan([
        login("acme", "Organization"),
        list(false),
        graph(&json!([node(SHA1)])),
        found(),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let first = mock.take(&[
        "/users/acme",
        "/orgs/acme/repos",
        "/graphql",
        "/graphql",
        LEDGER,
    ]);
    assert_eq!(ownership_file(&first[4].body, "one"), "CODEOWNERS");

    mock.plan([list(false), Reply::status(204)]);
    collector.cycle().await;
    mock.take(&["/orgs/acme/repos", LEDGER]);

    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    mock.plan([list(false), found(), Reply::status(204)]);
    collector.cycle().await;
    let due = mock.take(&["/orgs/acme/repos", "/graphql", LEDGER]);
    assert_eq!(ownership_file(&due[2].body, "one"), "CODEOWNERS");

    mock.plan([list(true), Reply::status(204)]);
    collector.cycle().await;
    mock.take(&["/orgs/acme/repos", LEDGER]);

    mock.plan([
        list(false),
        graph(&json!([node(SHA1)])),
        found(),
        Reply::status(204),
    ]);
    collector.cycle().await;
    let unarchived = mock.take(&["/orgs/acme/repos", "/graphql", "/graphql", LEDGER]);
    assert_eq!(ownership_file(&unarchived[3].body, "one"), "CODEOWNERS");
}
