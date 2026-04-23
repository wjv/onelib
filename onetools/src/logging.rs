use clap_verbosity_flag::Verbosity;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;

pub fn init_logging(verbosity: Verbosity, use_ansi: bool) -> Result<(), Box<dyn std::error::Error>> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| {
            let level = verbosity.tracing_level_filter();
            EnvFilter::new(level.to_string())
        });

    fmt::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(use_ansi)
        .with_target(false)
        .without_time()
        .init();

    Ok(())
}
