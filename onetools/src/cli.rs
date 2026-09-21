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

/// Which first-stage codec to apply to STRING fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Default)]
pub enum HuffmanChoice {
    /// Decide from the output format.
    #[default]
    Auto,
    On,
    Off,
}

/// A plain on/off switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Default)]
pub enum Toggle {
    #[default]
    On,
    Off,
}

/// Expert controls over the first-stage codecs.
///
/// Hidden from `--help` on purpose: these exist for benchmarking the
/// format, not for everyday conversion, and the defaults are the ones the
/// measurements favour. Hidden rather than absent — they still work, and
/// `--dna-2bit=off` is the documented escape hatch for sequence data
/// carrying `N` or meaningful letter case.
#[derive(Debug, Clone, Copy, clap::Args)]
pub struct CodecArgs {
    /// Huffman-code STRING fields (auto, on, off).
    #[arg(long, value_name = "MODE", default_value = "auto", hide = true)]
    pub huffman: HuffmanChoice,

    /// Pack DNA two bits per base (on, off).
    ///
    /// 2-bit packing cannot represent `N`, IUPAC ambiguity codes or
    /// letter case; turning it off stores DNA raw and lossless.
    #[arg(long = "2bit", value_name = "STATE", default_value = "on", hide = true)]
    pub dna_2bit: Toggle,

    /// Compress the data section with zstd seekable frames (on, off).
    ///
    /// The prolog and footer stay uncompressed, so `head` still shows the
    /// schema and provenance and the index stays readable. Defaults to off
    /// while the on-disk form is still settling.
    #[arg(long = "zstd", value_name = "STATE", default_value = "off", hide = true)]
    pub zstd: Toggle,

    /// zstd compression level.
    #[arg(long = "zstd-level", value_name = "N", default_value = "19", hide = true)]
    pub zstd_level: i32,

    /// Uncompressed bytes per zstd frame.
    ///
    /// Larger frames compress better; smaller ones make a single random
    /// access cheaper.
    #[arg(
        long = "zstd-frame-size",
        value_name = "BYTES",
        default_value = "4194304",
        hide = true
    )]
    pub zstd_frame_size: usize,
}

impl CodecArgs {
    /// Translate to the library's codec options.
    pub fn to_options(self) -> onelib::writer::CodecOptions {
        use onelib::writer::{CodecOptions, HuffmanMode};
        CodecOptions {
            huffman: match self.huffman {
                HuffmanChoice::Auto => HuffmanMode::Auto,
                HuffmanChoice::On => HuffmanMode::On,
                HuffmanChoice::Off => HuffmanMode::Off,
            },
            dna_2bit: matches!(self.dna_2bit, Toggle::On),
            // Set by the seqio layer, which is what emits the N-lines that
            // make the exceptions recoverable. Not a user-facing choice.
            dna_exceptions: false,
            zstd: matches!(self.zstd, Toggle::On).then(|| {
                onelib::writer::ZstdOptions {
                    frame_size: self.zstd_frame_size,
                    level: self.zstd_level,
                }
            }),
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
