use std::path::PathBuf;

use clap::Args;

/// Convert between ASCII and binary ONEcode formats.
#[derive(Debug, Args)]
pub struct ViewArgs {
    /// Input file.
    #[arg(required = true)]
    pub file: PathBuf,

    /// Write binary output.
    #[arg(short = 'b', long)]
    pub binary: bool,

    /// Output file (default: stdout for ASCII, required for binary).
    #[arg(short = 'o', long)]
    pub output: Option<PathBuf>,
}

pub fn run(_args: &ViewArgs, _use_colour: bool) -> Result<(), Box<dyn std::error::Error>> {
    todo!("view subcommand")
}
