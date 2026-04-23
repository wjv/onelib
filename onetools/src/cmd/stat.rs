use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use clap::Args;
use tracing::info;

use onelib::reader::OneReader;
use onelib::schema::Schema;
use onelib::types::LineCounts;

/// Validate a ONEcode file and print summary statistics.
#[derive(Debug, Args)]
pub struct StatArgs {
    /// Input file(s) to validate.
    #[arg(required = true)]
    pub files: Vec<PathBuf>,

    /// External schema file.
    #[arg(short = 'S', long = "schema")]
    pub schema: Option<PathBuf>,

    /// Print byte usage per line type instead of statistics.
    #[arg(short = 'u', long = "usage")]
    pub usage: bool,
}

pub fn run(args: &StatArgs, use_colour: bool) -> Result<(), Box<dyn std::error::Error>> {
    let schema = match &args.schema {
        Some(path) => {
            let text = std::fs::read_to_string(path)?;
            Some(Schema::from_text(&text).map_err(|e| format!("{path:?}: {e}"))?)
        }
        None => None,
    };

    let mut ok = true;
    for path in &args.files {
        if let Err(e) = stat_file(path, schema.as_ref(), args.usage, use_colour) {
            eprintln!("{}: {e}", path.display());
            ok = false;
        }
    }

    if !ok {
        std::process::exit(1);
    }
    Ok(())
}

fn stat_file(
    path: &Path,
    schema: Option<&Schema>,
    usage_mode: bool,
    use_colour: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut one = OneReader::open(reader, schema, None)?;

    let file_type = one.file_type.clone();
    let is_binary = one.is_binary();

    if usage_mode {
        return print_usage(&mut one, path);
    }

    // Accumulate counts while reading all lines.
    let mut accum: HashMap<u8, LineCounts> = HashMap::new();
    let mut total_lines: i64 = 0;

    while let Some(t) = one.read_line()? {
        total_lines += 1;
        let entry = accum.entry(t).or_default();
        entry.count += 1;

        if let Some(li) = one.schema().info.get(&t)
            && li.list_field.is_some()
        {
            let len = one.list_len();
            if len > entry.max {
                entry.max = len;
            }
            entry.total += len;
        }
    }

    // Print summary.
    let format_str = if is_binary { "binary" } else { "ASCII" };
    let c = ColourHelper::new(use_colour);

    eprintln!(
        "{}  file type: {}  format: {}",
        c.path(&path.display().to_string()),
        c.value(&file_type),
        c.value(format_str),
    );

    // Provenance.
    let provenance = one.provenance();
    if !provenance.is_empty() {
        eprintln!("  provenance:");
        for prov in provenance {
            eprintln!(
                "    {} {} — {}",
                c.label(&prov.program),
                prov.version,
                prov.command,
            );
        }
    }

    // Schema.
    let schema_entry = one.schema();
    eprintln!("  schema:");
    for &lt in &schema_entry.defn_order {
        if let Some(li) = schema_entry.info.get(&lt) {
            let kind = if li.is_object {
                "O"
            } else if li.is_group {
                "G"
            } else {
                "D"
            };
            let fields: Vec<String> = li.field_types.iter().map(|ft| ft.name().to_string()).collect();
            let comment = li.comment.as_deref().unwrap_or("");
            let comment_str = if comment.is_empty() {
                String::new()
            } else {
                format!("  — {comment}")
            };
            eprintln!(
                "    {} {} {}{}",
                c.label(kind),
                c.value(&(lt as char).to_string()),
                fields.join(" "),
                comment_str,
            );
        }
    }

    // Line counts.
    eprintln!("  counts:");
    let mut line_types: Vec<u8> = accum.keys().copied().collect();
    line_types.sort();

    let mut bad = 0;
    let mut missing = 0;

    for &lt in &line_types {
        let acc = &accum[&lt];
        let given = one.given_counts(lt);

        let mut issues = Vec::new();
        if let Some(g) = given {
            if g.count != acc.count {
                issues.push(format!("count: header {} != actual {}", g.count, acc.count));
                bad += 1;
            }
            if g.max != acc.max {
                issues.push(format!("max: header {} != actual {}", g.max, acc.max));
                bad += 1;
            }
            if g.total != acc.total {
                issues.push(format!("total: header {} != actual {}", g.total, acc.total));
                bad += 1;
            }
        } else if acc.count > 0 {
            // Header should have declared this line type.
            let li = schema_entry.info.get(&lt);
            if li.is_some() {
                missing += 1;
            }
        }

        let issue_str = if issues.is_empty() {
            String::new()
        } else {
            format!("  {}", c.warning(&issues.join("; ")))
        };

        eprintln!(
            "    {}: count {} max {} total {}{}",
            c.value(&(lt as char).to_string()),
            acc.count,
            acc.max,
            acc.total,
            issue_str,
        );
    }

    info!("read {total_lines} data lines from {}", path.display());

    if bad > 0 || missing > 0 {
        eprintln!(
            "  {}",
            c.warning(&format!("{bad} mismatched, {missing} missing header counts")),
        );
    } else {
        eprintln!("  {}", c.ok("all header counts match"));
    }

    Ok(())
}

fn print_usage<R: std::io::Read + std::io::Seek>(
    one: &mut OneReader<R>,
    path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    // We can't easily track byte offsets from outside the reader without
    // modifying it, so for now just count lines per type.
    let mut counts: HashMap<u8, i64> = HashMap::new();
    while let Some(t) = one.read_line()? {
        *counts.entry(t).or_default() += 1;
    }

    let mut types: Vec<u8> = counts.keys().copied().collect();
    types.sort();

    println!("{}:", path.display());
    for &lt in &types {
        println!("  line type {} count {}", lt as char, counts[&lt]);
    }

    Ok(())
}

// --- colour helpers ---

struct ColourHelper {
    enabled: bool,
}

impl ColourHelper {
    fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    fn c(&self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn path(&self, text: &str) -> String {
        self.c("1", text) // bold
    }

    fn label(&self, text: &str) -> String {
        self.c("36", text) // cyan
    }

    fn value(&self, text: &str) -> String {
        self.c("1;37", text) // bold white
    }

    fn warning(&self, text: &str) -> String {
        self.c("33", text) // yellow
    }

    fn ok(&self, text: &str) -> String {
        self.c("32", text) // green
    }
}
