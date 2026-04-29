use clap::{Parser, Subcommand};
use clap::builder::styling;
use clap_verbosity_flag::Verbosity;

use crate::cmd;

const STYLES: styling::Styles = styling::Styles::styled()
    .header(styling::AnsiColor::Yellow.on_default().bold())
    .usage(styling::AnsiColor::Yellow.on_default().bold())
    .literal(styling::AnsiColor::Cyan.on_default().bold())
    .placeholder(styling::AnsiColor::Green.on_default())
    .error(styling::AnsiColor::Red.on_default().bold());

const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (onelib ",
    env!("ONELIB_VERSION"),
    ")",
);

/// CLI tools for the ONEcode file format.
///
/// `onetools` provides subcommands for inspecting and manipulating
/// ONEcode files, and for converting between ONEcode and common
/// sequence formats (FASTA, FASTQ, BAM).
///
/// Logs go to stderr; data goes to stdout. Pipelines are safe.
#[derive(Debug, Parser)]
#[command(
    name = "onetools",
    version = VERSION,
    help_template = "{name} {version}\n{author-with-newline}\
                     {about-section}\n{usage-heading}\n{tab}\
                     {usage}\n\n{all-args}{after-help}",
    styles = STYLES,
    max_term_width = 80,
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    #[command(flatten)]
    pub verbose: Verbosity,

    /// Colour output: always, auto, or never.
    #[arg(long = "colour", alias = "color", global = true, default_value = "auto")]
    pub colour: ColourChoice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Default)]
pub enum ColourChoice {
    Always,
    #[default]
    Auto,
    Never,
}

impl ColourChoice {
    /// Resolve to a boolean, checking whether stderr is a terminal.
    pub fn use_colour(self) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => std::io::IsTerminal::is_terminal(&std::io::stderr()),
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Validate a ONEcode file and check header counts.
    Check(cmd::check::CheckArgs),
    /// Convert between sequence file formats.
    Convert(cmd::convert::ConvertArgs),
    /// Extract sequences by ID or position.
    Extract(cmd::extract::ExtractArgs),
    /// Write a binary ONEcode file from ASCII or binary input.
    Pack(cmd::pack::PackArgs),
    /// Compute sequence statistics.
    Stat(cmd::stat::StatArgs),
    /// Display a ONEcode file as human-readable ASCII.
    View(cmd::view::ViewArgs),
}
