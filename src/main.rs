//! Batch-compress PDFs on this machine, without uploading them anywhere.

mod files;
mod images;
mod pdf;
mod scans;
mod visual;

use std::fmt::Display;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{ArgAction, Parser};

use crate::files::{Action, FileStats};
use crate::images::ImageMode;

/// Errors are only ever shown to the user, so a message is all they carry.
type Result<T> = std::result::Result<T, String>;

/// Prefix an `io::Error` with the offending path.
fn io_err(path: impl AsRef<std::path::Path>) -> impl FnOnce(std::io::Error) -> String {
    move |err| format!("{}: {err}", path.as_ref().display())
}

/// Batch compress PDFs on this machine. Lossless unless --images is given.
#[derive(Parser)]
#[command(version, about, disable_version_flag = true)]
struct Cli {
    /// PDF files or directories (searched recursively for *.pdf) to compress.
    paths: Vec<PathBuf>,

    /// Replace originals with compressed PDFs. Originals go to the system trash.
    #[arg(short, long, conflicts_with_all = ["suffix", "outdir"])]
    inplace: bool,

    /// Appended to compressed file names. May be empty with --outdir.
    #[arg(short, long, default_value = files::DEFAULT_SUFFIX)]
    suffix: String,

    /// Write compressed PDFs here instead of next to the originals.
    #[arg(short, long, value_name = "DIR")]
    outdir: Option<PathBuf>,

    /// What may happen to embedded images.
    #[arg(long, value_enum, default_value_t)]
    images: ImageMode,

    /// Remove the tags screen readers use to navigate PDFs. Saves space, hurts accessibility.
    #[arg(long)]
    strip_tags: bool,

    /// Keep compressed files only if more than this many percent smaller. [default: 10 with --inplace, else 0]
    #[arg(long, visible_alias = "min-red", value_name = "0-100",
          value_parser = clap::value_parser!(u8).range(0..=100))]
    min_size_reduction: Option<u8>,

    /// Password to open protected PDFs, shared by all inputs. Compressed PDFs are saved
    /// without protection.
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
    let result = run(&Cli::parse());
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
fn status(msg: impl Display) {
    if std::io::stderr().is_terminal() {
        eprint!("\r\x1b[2K{msg}");
    }
}

// Returns whether every file was handled successfully.
fn run(cli: &Cli) -> Result<bool> {
    let pdfs = files::collect_pdfs(&cli.paths)?;
    if pdfs.is_empty() {
        return Ok(true);
    }
    // fail on bad inputs before compressing anything
    let dests = if cli.inplace {
        pdfs.clone()
    } else {
        files::output_paths(&pdfs, cli.outdir.as_deref(), &cli.suffix)?
    };
    if let Some(path) = &cli.write_stats_path {
        files::check_stats_path(path)?;
    }
    let default_min_pct = if cli.inplace { 10 } else { 0 };
    let min_pct = cli.min_size_reduction.unwrap_or(default_min_pct);
    let options = pdf::Options {
        images: cli.images,
        strip_tags: cli.strip_tags,
        password: cli.password.as_deref(),
    };

    let mut stats = Vec::with_capacity(pdfs.len());
    for (idx, (pdf, dest)) in pdfs.iter().zip(&dests).enumerate() {
        let counter = match pdfs.len() {
            1 => String::new(),
            n_files => format!("[{}/{n_files}] ", idx + 1),
        };
        status(format!("{counter}compressing {}", pdf.display()));
        let stat = files::compress(pdf, dest, &options, min_pct);
        status("");
        let line = report_line(&stat, min_pct);
        match stat.action {
            Action::Failed(_) => eprintln!("{counter}{line}"),
            _ => println!("{counter}{line}"),
        }
        stats.push(stat);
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
        files::write_stats(&stats, path)?;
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
