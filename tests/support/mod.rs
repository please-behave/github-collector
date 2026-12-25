use std::{env, ffi::OsStr, process::Command};

pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    for (key, _) in env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if name.starts_with("GITHUB_COLLECTOR_") || name.ends_with("_PROXY") {
            command.env_remove(key);
        }
    }
    command
}
