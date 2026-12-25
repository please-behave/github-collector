mod support;

use std::process::Command;

use github_collector::{Collector, Config, init_logging};
use serde_json::Value;

const TOKEN: &str = "synthetic-token";
const TOKEN_VARIABLE: &str = "GITHUB_COLLECTOR_TOKEN_MY_ORG";
const SCOPES_VARIABLE: &str = "GITHUB_COLLECTOR_SCOPES";
const LOG_VARIABLE: &str = "GITHUB_COLLECTOR_LOG";
const LEDGER_VARIABLE: &str = "GITHUB_COLLECTOR_LEDGER_URL";

fn collector() -> Command {
    support::command(env!("CARGO_BIN_EXE_github-collector"))
}

fn assert_config_error(command: &mut Command, variable: &str, diagnostic: &str) {
    let output = command.output().expect("run collector");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"");
    let lines = log_lines(&output.stderr);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["level"], "ERROR");
    assert_eq!(lines[0]["message"], format!("{variable} {diagnostic}"));
}

fn log_lines(stderr: &[u8]) -> Vec<Value> {
    String::from_utf8(stderr.to_vec())
        .expect("UTF-8 log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSON log line"))
        .collect()
}

// @verifies REQ-0001 REQ-0007
#[test]
fn an_invalid_log_filter_fails_the_start_and_names_the_variable() {
    for value in ["info,=", "loud[", "="] {
        assert_config_error(
            collector().env(LOG_VARIABLE, value),
            LOG_VARIABLE,
            "must be a tracing filter directive such as info",
        );
    }
}

// @verifies REQ-0001
#[test]
fn missing_configuration_names_the_required_variable_and_owner() {
    assert_config_error(&mut collector(), SCOPES_VARIABLE, "is required");
    assert_config_error(
        collector().env(SCOPES_VARIABLE, "my-org/*,My-Org/repo"),
        TOKEN_VARIABLE,
        "is required for owner my-org",
    );
    assert_config_error(
        collector()
            .env(SCOPES_VARIABLE, "my-org/*,My-Org/repo,z-other/repo")
            .env(TOKEN_VARIABLE, TOKEN),
        "GITHUB_COLLECTOR_TOKEN_Z_OTHER",
        "is required for owner z-other",
    );
    assert_config_error(
        collector()
            .env(SCOPES_VARIABLE, "My-Org/*,my-org/repo")
            .env(TOKEN_VARIABLE, TOKEN),
        LEDGER_VARIABLE,
        "is required",
    );
}

// @verifies REQ-0001 REQ-0006
#[test]
fn invalid_configuration_diagnostics_omit_supplied_values() {
    for scopes in [
        "",
        "My-Org",
        "my-org/",
        "my-org/a/b",
        "my-org/*, ",
        "../repo",
    ] {
        let diagnostic = if scopes.is_empty() {
            "is required"
        } else {
            "must be a comma-separated list of owner/* or owner/name entries"
        };
        assert_config_error(
            collector().env(SCOPES_VARIABLE, scopes),
            SCOPES_VARIABLE,
            diagnostic,
        );
    }
    assert_config_error(
        collector()
            .env(SCOPES_VARIABLE, "my-org/*")
            .env(TOKEN_VARIABLE, "synthetic secret"),
        TOKEN_VARIABLE,
        "for owner my-org must contain only visible ASCII characters without spaces",
    );
    assert_config_error(
        collector()
            .env(SCOPES_VARIABLE, "my-org/*")
            .env(TOKEN_VARIABLE, TOKEN)
            .env(LEDGER_VARIABLE, "http://ledger")
            .env("GITHUB_COLLECTOR_INTERVAL_SECONDS", "0"),
        "GITHUB_COLLECTOR_INTERVAL_SECONDS",
        "must be a positive whole number of seconds",
    );
    for (interval, access_interval) in
        [("300", "0"), ("300", "soon"), ("300", "-1"), ("600", "599")]
    {
        assert_config_error(
            collector()
                .env(SCOPES_VARIABLE, "my-org/*")
                .env(TOKEN_VARIABLE, TOKEN)
                .env(LEDGER_VARIABLE, "http://ledger")
                .env("GITHUB_COLLECTOR_INTERVAL_SECONDS", interval)
                .env("GITHUB_COLLECTOR_ACCESS_INTERVAL_SECONDS", access_interval),
            "GITHUB_COLLECTOR_ACCESS_INTERVAL_SECONDS",
            "must be a positive whole number of seconds not smaller than GITHUB_COLLECTOR_INTERVAL_SECONDS",
        );
    }
    for url in [
        "http://user:synthetic-secret@ledger:8080",
        "http://@ledger",
        "http://ledger/?token=synthetic-secret",
        "http://ledger/#synthetic-secret",
        "http://ledger/synthetic-secret",
        "http://ledger:invalid",
        "http:ledger",
        "ledger:8080",
        "ftp://ledger",
        "http:///",
    ] {
        assert_config_error(
            collector()
                .env(SCOPES_VARIABLE, "my-org/*")
                .env(TOKEN_VARIABLE, TOKEN)
                .env(LEDGER_VARIABLE, url),
            LEDGER_VARIABLE,
            "must be an absolute HTTP or HTTPS origin without credentials",
        );
    }
}

// @verifies REQ-0001
#[test]
fn empty_optional_variables_count_as_unset() {
    for value in ["", " "] {
        let config = Config::from_lookup(|key| match key {
            SCOPES_VARIABLE => Ok("my-org/*".to_owned()),
            TOKEN_VARIABLE => Ok(TOKEN.to_owned()),
            LEDGER_VARIABLE => Ok("http://ledger".to_owned()),
            _ => Ok(value.to_owned()),
        });
        assert!(config.is_ok());
        assert_config_error(
            collector().env(LOG_VARIABLE, value),
            SCOPES_VARIABLE,
            "is required",
        );
    }
}

// @verifies REQ-0011
#[test]
fn a_proxy_only_sees_a_tunnel_to_github_and_no_credential() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    let proxy = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let mut child = collector()
        .env(SCOPES_VARIABLE, "my-org/*")
        .env(TOKEN_VARIABLE, TOKEN)
        .env(LEDGER_VARIABLE, "http://127.0.0.1:1")
        .env(
            "HTTPS_PROXY",
            format!("http://{}", proxy.local_addr().expect("proxy address")),
        )
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start collector");
    let (mut stream, _) = proxy.accept().expect("accept proxy request");
    let request: Vec<_> = BufReader::new(&stream)
        .lines()
        .map(|line| line.expect("read proxy request"))
        .take_while(|line| !line.is_empty())
        .collect();
    let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
    child.kill().expect("stop collector");
    child.wait().expect("wait for collector");

    assert_eq!(request[0], "CONNECT api.github.com:443 HTTP/1.1");
    let request = request.join("\n");
    assert!(!request.contains(TOKEN), "{request}");
    assert!(!request.to_ascii_lowercase().contains("authorization"));
}

// @verifies REQ-0012
#[test]
fn the_health_check_command_asks_the_running_collector() {
    use std::{
        net::TcpListener,
        thread,
        time::{Duration, Instant},
    };

    let healthcheck = |scopes: &str| {
        collector()
            .arg("healthcheck")
            .env(SCOPES_VARIABLE, scopes)
            .output()
            .expect("run health check")
    };
    let scopes = format!("my-org/health-{}", std::process::id());
    let absent = healthcheck(&scopes);
    assert_eq!(absent.status.code(), Some(1));
    let cause = String::from_utf8(absent.stderr).expect("UTF-8 cause");
    assert_eq!(cause.lines().count(), 1, "{cause}");
    assert!(cause.contains("does not answer"), "{cause}");

    // Keeps the first GitHub request pending, so that the collector stays offline.
    let proxy = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let mut child = collector()
        .env(SCOPES_VARIABLE, &scopes)
        .env(TOKEN_VARIABLE, TOKEN)
        .env(LEDGER_VARIABLE, "http://127.0.0.1:1")
        .env(
            "HTTPS_PROXY",
            format!("http://{}", proxy.local_addr().expect("proxy address")),
        )
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("start collector");
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut fresh = healthcheck(&scopes);
    while !fresh.status.success() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
        fresh = healthcheck(&scopes);
    }
    child.kill().expect("stop collector");
    child.wait().expect("wait for collector");
    assert_eq!(fresh.status.code(), Some(0));
    assert_eq!(fresh.stderr, b"");
    assert_eq!(healthcheck(&scopes).status.code(), Some(1));
}

#[cfg(unix)]
#[test]
fn shutdown_child() {
    if std::env::var_os("GITHUB_COLLECTOR_TEST_SHUTDOWN").is_none() {
        return;
    }
    init_logging().expect("initialize logging");
    let config = Config::from_env().expect("configure collector");
    let api = "http://127.0.0.1:1/".parse().unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async move {
            Collector::with_github_url(config, api)
                .unwrap()
                .run_until_shutdown()
                .await
                .unwrap();
        });
}

// @verifies REQ-0002 REQ-0007
#[cfg(unix)]
#[test]
fn valid_configuration_runs_until_sigterm_or_sigint() {
    use std::{
        io::{BufRead, BufReader, Read},
        process::Stdio,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    let timeout = Duration::from_secs(10);
    for (signal, origin) in [("-TERM", "http://ledger:8080"), ("-INT", "https://[::1]/")] {
        let mut child = support::command(std::env::current_exe().unwrap())
            .args(["--exact", "shutdown_child", "--nocapture"])
            .env("GITHUB_COLLECTOR_TEST_SHUTDOWN", "1")
            .env(SCOPES_VARIABLE, "my-org/*")
            .env(TOKEN_VARIABLE, TOKEN)
            .env(LEDGER_VARIABLE, origin)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start collector");
        let mut stderr = BufReader::new(child.stderr.take().expect("collector stderr"));
        let (ready_tx, ready_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut first_line = String::new();
            stderr.read_line(&mut first_line).expect("read startup log");
            let _ = ready_tx.send(first_line);
            let mut remaining = String::new();
            stderr
                .read_to_string(&mut remaining)
                .expect("read shutdown log");
            remaining
        });
        let readiness = ready_rx.recv_timeout(timeout);
        if !matches!(&readiness, Ok(line) if message(line) == "github collector started") {
            let _ = child.kill();
            let _ = child.wait();
            panic!("collector did not start: {readiness:?}");
        }
        let sent = support::command("kill")
            .arg(signal)
            .arg(child.id().to_string())
            .status();
        if !matches!(&sent, Ok(status) if status.success()) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("could not send {signal}: {sent:?}");
        }
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait for collector") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("collector did not stop after {signal}");
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            status.success(),
            "collector exited with {status} after {signal}"
        );
        let logs = reader.join().unwrap();
        let stopped = logs.lines().last().expect("shutdown log");
        assert_eq!(message(stopped), "github collector stopped");
        assert_eq!(
            serde_json::from_str::<Value>(stopped).unwrap()["level"],
            "INFO"
        );
        assert!(!logs.contains(TOKEN));
    }
}

fn message(line: &str) -> String {
    serde_json::from_str::<Value>(line.trim_end()).map_or_else(
        |_| line.to_owned(),
        |value| value["message"].as_str().unwrap_or_default().to_owned(),
    )
}
