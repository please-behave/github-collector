use std::process::ExitCode;

use github_collector::{Collector, Config, healthcheck, init_logging};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => run().await,
        [command] if command == "healthcheck" => match healthcheck() {
            Ok(()) => ExitCode::SUCCESS,
            Err(cause) => {
                eprintln!("{cause}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("usage: github-collector [healthcheck]");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> ExitCode {
    if let Err(message) = init_logging() {
        tracing::error!("{message}");
        return ExitCode::FAILURE;
    }
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(message) => {
            tracing::error!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let Ok(mut collector) = Collector::new(config) else {
        tracing::error!("could not initialize the http client");
        return ExitCode::FAILURE;
    };

    if let Err(error) = collector.run_until_shutdown().await {
        tracing::error!(%error, "could not listen for shutdown signals");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
