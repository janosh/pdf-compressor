//! Batch-compress PDFs with the iLovePDF API: https://developer.ilovepdf.com

mod api;
mod compress;
mod config;

use std::fmt::Display;
use std::fs;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{ArgAction, Parser};

use crate::api::{Client, CompressionLevel, MAX_FILES_PER_TASK};
use crate::compress::{Action, FileStats};

/// Errors are only ever shown to the user, so a message is all they carry.
type Result<T> = std::result::Result<T, String>;

/// Prefix an io::Error with the offending path.
fn io_err(path: impl AsRef<std::path::Path>) -> impl FnOnce(std::io::Error) -> String {
    move |err| format!("{}: {err}", path.as_ref().display())
}

/// Batch compress PDFs on the command line. Powered by iLovePDF.com.
#[derive(Parser)]
#[command(version, about, disable_version_flag = true)]
struct Cli {
    /// PDF files or directories (searched recursively for *.pdf) to compress.
    paths: Vec<PathBuf>,

    /// Save the iLovePDF public key (get one at https://developer.ilovepdf.com/signup). Prompts
    /// for it or reads it from stdin, so it stays out of shell history.
    #[arg(long, exclusive = true)]
    set_api_key: bool,

    /// Report how many files the API key can still process this billing cycle.
    #[arg(long, exclusive = true)]
    report_quota: bool,

    /// Replace originals with compressed PDFs. Originals go to the system trash.
    #[arg(short, long, conflicts_with_all = ["suffix", "outdir"])]
    inplace: bool,

    /// Appended to compressed file names. May be empty with --outdir.
    #[arg(short, long, default_value = compress::DEFAULT_SUFFIX)]
    suffix: String,

    /// Write compressed PDFs here instead of next to the originals.
    #[arg(short, long, value_name = "DIR")]
    outdir: Option<PathBuf>,

    /// How hard to squeeze. 'extreme' noticeably degrades embedded images.
    #[arg(long, visible_alias = "cl", value_enum, default_value_t)]
    compression_level: CompressionLevel,

    /// Keep compressed files only if more than this many percent smaller. [default: 10 with --inplace, else 0]
    #[arg(long, visible_alias = "min-red", value_name = "0-100",
          value_parser = clap::value_parser!(u8).range(0..=100))]
    min_size_reduction: Option<u8>,

    /// Password for protected PDFs. All inputs share it.
    #[arg(long)]
    password: Option<String>,

    /// Write per-file size stats to a .csv file.
    #[arg(long, value_name = "PATH")]
    write_stats_path: Option<PathBuf>,

    /// Print version.
    #[arg(short = 'v', long, action = ArgAction::Version)]
    version: Option<bool>,
}

fn main() -> ExitCode {
    let result = run(Cli::parse());
    status(""); // clear any progress line before final output
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Show a transient progress line on stderr, only when it's a terminal so pipes and logs
/// stay clean. An empty message clears the line.
pub(crate) fn status(msg: impl Display) {
    if std::io::stderr().is_terminal() {
        eprint!("\r\x1b[2K{msg}");
    }
}

// Returns whether every file was handled successfully.
fn run(cli: Cli) -> Result<bool> {
    if cli.set_api_key {
        let path = config::set_api_key(&config::read_api_key()?)?;
        println!("API key saved to {}", path.display());
        return Ok(true);
    }
    if cli.report_quota {
        let files = Client::new(&config::api_key()?)?.remaining_files()?;
        println!("Remaining files in this billing cycle: {files}");
        return Ok(true);
    }

    let pdfs = compress::collect_pdfs(&cli.paths)?;
    if pdfs.is_empty() {
        return Ok(true);
    }
    // fail on bad inputs before any network request
    let dests = match cli.inplace {
        true => pdfs.clone(),
        false => compress::output_paths(&pdfs, cli.outdir.as_deref(), &cli.suffix)?,
    };
    if let Some(path) = &cli.write_stats_path {
        compress::check_stats_path(path)?;
    }
    let size = |pdf: &PathBuf| Ok(fs::metadata(pdf).map_err(io_err(pdf))?.len());
    let sizes = pdfs.iter().map(size).collect::<Result<Vec<_>>>()?;
    let default_min_pct = if cli.inplace { 10 } else { 0 };
    let min_pct = cli.min_size_reduction.unwrap_or(default_min_pct);
    let (level, password) = (cli.compression_level, cli.password.as_deref());
    let client = Client::new(&config::api_key()?)?;

    // One iLovePDF task per MAX_FILES_PER_TASK files, each written before the next starts, so
    // a later failing task (e.g. out of credits) keeps the files earlier ones paid for.
    let (mut stats, mut stopped) = (Vec::with_capacity(pdfs.len()), None);
    for (idx, batch) in pdfs.chunks(MAX_FILES_PER_TASK).enumerate() {
        let compressed = match client.compress(batch, level, password) {
            Ok(compressed) => compressed,
            Err(err) if idx == 0 => return Err(err),
            Err(err) => {
                stopped = Some(err);
                break;
            }
        };
        status("");
        for (pdf, bytes) in batch.iter().zip(compressed) {
            let file_idx = stats.len();
            let stat = compress::save(pdf, &dests[file_idx], &bytes, sizes[file_idx], min_pct);
            let counter = match pdfs.len() {
                1 => String::new(),
                n_files => format!("[{}/{n_files}] ", file_idx + 1),
            };
            let line = report_line(&stat, min_pct);
            match stat.action {
                Action::Failed(_) => eprintln!("{counter}{line}"),
                _ => println!("{counter}{line}"),
            }
            stats.push(stat);
        }
    }

    let saved: Vec<_> = stats
        .iter()
        .filter(|stat| matches!(stat.action, Action::Saved(_)))
        .collect();
    if saved.len() > 1 {
        let total_orig: u64 = saved.iter().map(|stat| stat.original_size).sum();
        let total_comp: u64 = saved.iter().map(|stat| stat.compressed_size).sum();
        let (orig, comp) = (human_size(total_orig), human_size(total_comp));
        let (diff, n_saved) = (human_size(total_orig - total_comp), saved.len());
        println!("Saved {diff} in total across {n_saved} files: {orig} -> {comp}");
    }
    if let Some(path) = &cli.write_stats_path {
        compress::write_stats(&stats, path)?;
    }
    if let Some(err) = stopped {
        let (n_done, n_pdfs) = (stats.len(), pdfs.len());
        eprintln!("stopped after {n_done} of {n_pdfs} PDFs, the rest were left untouched");
        return Err(err);
    }
    let failed = |stat: &FileStats| matches!(stat.action, Action::Failed(_));
    Ok(!stats.iter().any(failed))
}

fn report_line(stat: &FileStats, min_pct: u8) -> String {
    let (orig, comp) = (
        human_size(stat.original_size),
        human_size(stat.compressed_size),
    );
    let sizes = format!("'{}': {orig} -> {comp}", stat.path.display());
    let pct = stat.reduction_ratio() * 100.0;
    let saved = human_size(stat.reduction().unsigned_abs());
    let smaller = format!("{sizes}, {saved} = {pct:.0}% smaller.");
    match &stat.action {
        Action::KeptOriginal if pct <= 0.0 => format!("{sizes}, not smaller, kept original."),
        Action::KeptOriginal => {
            format!("{sizes}, only {pct:.1}% smaller (needs more than {min_pct}%), kept original.")
        }
        Action::Saved(dest) if dest == &stat.path => {
            format!("{smaller} Original moved to the trash.")
        }
        Action::Saved(dest) => format!("{smaller} Saved as {}.", dest.display()),
        Action::Failed(err) => format!("{sizes}, failed: {err}"),
    }
}

/// Format a byte count with binary prefixes, e.g. 13312 -> "13.0KB".
fn human_size(bytes: u64) -> String {
    let mut val = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if val < 1024.0 {
            return format!("{val:.1}{unit}");
        }
        val /= 1024.0;
    }
    format!("{val:.1}TB")
}

#[cfg(test)]
mod tests {
    use super::human_size;

    #[test]
    fn human_size_picks_binary_unit() {
        for (bytes, expected) in [
            (0, "0.0B"),
            (1023, "1023.0B"),
            (1024, "1.0KB"),
            (13_312, "13.0KB"),
            (123_456, "120.6KB"),
            (12_345_678, "11.8MB"),
            (5 << 40, "5.0TB"),
        ] {
            assert_eq!(human_size(bytes), expected, "{bytes}");
        }
    }
}
