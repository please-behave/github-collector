use std::{
    collections::BTreeMap,
    env, fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read, Write},
    os::unix::net::{SocketAddr, UnixListener, UnixStream},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

use crate::{config::Config, settings::SCOPES};

const HEALTHY: &str = "healthy";
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
const TOLERATED_INTERVALS: u32 = 3;
/// GitHub can pause a credential for the hour of its rate limit, which a restart does not shorten.
const TOLERATED_PAUSE: Duration = Duration::from_hours(1);

/// When each scope last reached the ledger, or the start of the collector until it did.
pub(crate) struct Health {
    tolerance: Duration,
    delivered: Mutex<BTreeMap<String, Instant>>,
}

impl Health {
    pub fn new(config: &Config, started: Instant) -> Self {
        let scopes = config.owners.iter().flat_map(|(owner, config)| {
            config
                .scopes
                .iter()
                .map(move |selector| format!("{owner}/{selector}"))
        });
        Self {
            tolerance: config.interval * TOLERATED_INTERVALS + TOLERATED_PAUSE,
            delivered: Mutex::new(scopes.map(|scope| (scope, started)).collect()),
        }
    }

    pub fn record_delivery(&self, scope: &str, now: Instant) {
        self.delivered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(scope.to_owned(), now);
    }

    /// Answer every connection from the health check command with the state.
    pub fn serve(self: Arc<Self>) -> io::Result<()> {
        let address = address()?;
        if let Some(leftover) = address.as_pathname() {
            let _ = fs::remove_file(leftover);
        }
        let listener = UnixListener::bind_addr(&address)?;
        thread::Builder::new()
            .name("health".to_owned())
            .spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let _ = stream.write_all(self.state(Instant::now()).as_bytes());
                }
            })?;
        Ok(())
    }

    fn state(&self, now: Instant) -> String {
        let delivered = self
            .delivered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        delivered
            .iter()
            .map(|(scope, at)| (now.saturating_duration_since(*at), scope))
            .max()
            .filter(|(age, _)| *age > self.tolerance)
            .map_or_else(
                || HEALTHY.to_owned(),
                |(age, scope)| {
                    format!(
                        "no successful delivery of {scope} for {} seconds",
                        age.as_secs()
                    )
                },
            )
    }
}

/// Ask the collector that runs in the same container whether it is healthy.
pub fn healthcheck() -> Result<(), String> {
    let state = ask().map_err(|error| format!("the collector does not answer: {error}"))?;
    if state == HEALTHY { Ok(()) } else { Err(state) }
}

fn ask() -> io::Result<String> {
    let mut stream = UnixStream::connect_addr(&address()?)?;
    stream.set_read_timeout(Some(ANSWER_TIMEOUT))?;
    let mut state = String::new();
    stream.read_to_string(&mut state)?;
    Ok(state)
}

/// An abstract socket needs neither a port nor a writable file system. Its name includes the
/// process namespace, because containers that share a network also share abstract sockets.
#[cfg(target_os = "linux")]
fn address() -> io::Result<SocketAddr> {
    use std::os::linux::net::SocketAddrExt;

    let namespace = fs::read_link("/proc/self/ns/pid")?;
    SocketAddr::from_abstract_name(format!(
        "github-collector-{:016x}-{}",
        scopes_hash(),
        namespace.display()
    ))
}

/// Abstract sockets exist only on Linux, so other systems use a file for development.
#[cfg(not(target_os = "linux"))]
fn address() -> io::Result<SocketAddr> {
    SocketAddr::from_pathname(
        env::temp_dir().join(format!("github-collector-{:016x}", scopes_hash())),
    )
}

fn scopes_hash() -> u64 {
    let mut hasher = DefaultHasher::new();
    env::var_os(SCOPES.name).hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    //! @verifies REQ-0012

    use super::*;
    use crate::settings::{INTERVAL_SECONDS, LEDGER_URL, TOKEN};

    #[test]
    fn every_scope_must_reach_the_ledger_within_three_intervals_and_an_hour() {
        let config = Config::from_lookup(|key| match key {
            key if key == SCOPES.name => Ok("acme/*,beta/tool".to_owned()),
            key if key == LEDGER_URL.name => Ok("http://ledger".to_owned()),
            key if key == INTERVAL_SECONDS.name => Ok("100".to_owned()),
            key if key == TOKEN.name_for("acme") || key == TOKEN.name_for("beta") => {
                Ok("synthetic".to_owned())
            }
            _ => Err(env::VarError::NotPresent),
        })
        .unwrap_or_else(|error| unreachable!("{error}"));
        let started = Instant::now();
        let after = |seconds| started + Duration::from_secs(seconds);
        let health = Health::new(&config, started);

        assert_eq!(health.state(after(3900)), HEALTHY);
        assert_eq!(
            health.state(after(3901)),
            "no successful delivery of beta/tool for 3901 seconds"
        );
        health.record_delivery("beta/tool", after(3900));
        assert_eq!(
            health.state(after(3902)),
            "no successful delivery of acme/* for 3902 seconds"
        );
        health.record_delivery("acme/*", after(3902));
        assert_eq!(health.state(after(7800)), HEALTHY);
    }
}
