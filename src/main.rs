//! Batch-compress PDFs on this machine, without uploading them anywhere.

mod files;
mod fonts;
mod images;
mod jpeg;
mod pdf;
mod placement;
mod png;
mod scans;
mod visual;

use std::fmt::{Display, Write};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{ArgAction, Parser, ValueEnum};

use crate::files::{Action, FileStats, Goal};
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

    /// Reduce image quality only as far as needed to get each PDF to this size, e.g. 5MB.
    #[arg(long, value_name = "SIZE", value_parser = parse_size, conflicts_with = "images")]
    max_size: Option<u64>,

    /// Show how much smaller PDFs would get and what takes up space, without saving anything.
    #[arg(short = 'n', long)]
    dry_run: bool,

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
        // don't wrap long lines, only the last row could be cleared
        eprint!("\r\x1b[2K\x1b[?7l{msg}\x1b[?7h");
    }
}

// Returns whether every file was handled successfully.
fn run(cli: &Cli) -> Result<bool> {
    let pdfs = files::collect_pdfs(&cli.paths)?;
    if pdfs.is_empty() {
        return Ok(true);
    }
    // fail on bad inputs before compressing anything
    let dests = if cli.inplace || cli.dry_run {
        pdfs.clone()
    } else {
        files::output_paths(&pdfs, cli.outdir.as_deref(), &cli.suffix)?
    };
    if let Some(path) = &cli.write_stats_path {
        files::check_stats_path(path)?;
    }
    let default_min_pct = if cli.inplace { 10 } else { 0 };
    let goal = Goal {
        min_pct: cli.min_size_reduction.unwrap_or(default_min_pct),
        max_size: cli.max_size,
        dry_run: cli.dry_run,
    };
    let mut stats = Vec::with_capacity(pdfs.len());
    for (idx, (pdf, dest)) in pdfs.iter().zip(&dests).enumerate() {
        let counter = match pdfs.len() {
            1 => String::new(),
            n_files => format!("[{}/{n_files}] ", idx + 1),
        };
        status(format!("{counter}reading {}", pdf.display()));
        let progress = |step: &str, percent: u64| {
            status(format!("{counter}{step}, {percent}%: {}", pdf.display()));
        };
        let options = pdf::Options {
            images: cli.images,
            strip_tags: cli.strip_tags,
            password: cli.password.as_deref(),
            progress: &progress,
        };
        let stat = files::compress(pdf, dest, &options, goal);
        status("");
        let line = report_line(&stat, goal);
        match stat.action {
            Action::Failed(_) => eprintln!("{counter}{line}"),
            _ => println!("{counter}{line}"),
        }
        if goal.dry_run {
            print!("{}", details(&stat));
        }
        stats.push(stat);
    }

    let saved: Vec<_> = stats
        .iter()
        .filter(|stat| matches!(stat.action, Action::Saved(_) | Action::WouldSave))
        .collect();
    if saved.len() > 1 {
        let total_orig: u64 = saved.iter().map(|stat| stat.original_size).sum();
        let total_comp: u64 = saved.iter().map(|stat| stat.compressed_size).sum();
        let (orig, comp) = (human_size(total_orig), human_size(total_comp));
        let (diff, n_saved) = (human_size(total_orig - total_comp), saved.len());
        let verb = if goal.dry_run { "Would save" } else { "Saved" };
        println!("{verb} {diff} in total across {n_saved} files: {orig} -> {comp}");
    }
    if let Some(path) = &cli.write_stats_path {
        files::write_stats(&stats, path)?;
    }
    let failed = |stat: &FileStats| matches!(stat.action, Action::Failed(_));
    Ok(!stats.iter().any(failed))
}

fn report_line(stat: &FileStats, goal: Goal) -> String {
    let (orig, comp) = (
        human_size(stat.original_size),
        human_size(stat.compressed_size),
    );
    let sizes = format!("'{}': {orig} -> {comp}", stat.path.display());
    let pct = stat.reduction_ratio() * 100.0;
    let saved = human_size(stat.reduction().unsigned_abs());
    let mut smaller = format!("{sizes}, {saved} = {pct:.0}% smaller");
    if goal.max_size.is_some()
        && let Some(report) = &stat.report
        && let Some(mode) = report.images.to_possible_value()
    {
        smaller = format!("{smaller} with --images {}", mode.get_name());
    }
    match &stat.action {
        Action::KeptOriginal if pct <= 0.0 => format!("{sizes}, not smaller, kept original."),
        Action::KeptOriginal => {
            let min_pct = goal.min_pct;
            format!("{sizes}, only {pct:.1}% smaller (needs more than {min_pct}%), kept original.")
        }
        Action::Saved(dest) if dest == &stat.path => {
            format!("{smaller}. Original moved to the trash.")
        }
        Action::Saved(dest) => format!("{smaller}. Saved as {}.", dest.display()),
        Action::WouldSave => format!("{smaller}. Not saved, this is a dry run."),
        Action::Failed(err) => format!("{sizes}, failed: {err}"),
    }
}

/// What takes up space in a PDF before and after compressing it, and why images stayed the same.
fn details(stat: &FileStats) -> String {
    let Some(report) = &stat.report else {
        return String::new();
    };
    let (before, after) = (&report.before, &report.after);
    let rest = |size: u64, parts: &pdf::Usage| {
        size.saturating_sub(parts.images + parts.fonts + parts.graphics)
    };
    let mut out = String::new();
    for (name, before, after) in [
        ("images", before.images, after.images),
        ("fonts", before.fonts, after.fonts),
        ("text and graphics", before.graphics, after.graphics),
        (
            "everything else",
            rest(stat.original_size, before),
            rest(stat.compressed_size, after),
        ),
    ] {
        if before > 0 {
            let (before, after) = (human_size(before), human_size(after));
            writeln!(out, "  {name:<18}{before:>8} -> {after}").expect("writing to a String");
        }
    }
    let mut skipped: Vec<_> = report.skipped.iter().collect();
    skipped.sort_by_key(|(_, (_, size))| std::cmp::Reverse(*size));
    for (reason, (count, size)) in skipped {
        let (images, size) = match count {
            1 => ("image", human_size(*size)),
            _ => ("images", human_size(*size)),
        };
        writeln!(out, "  {count} {images} left alone ({size}): {reason}")
            .expect("writing to a String");
    }
    out
}

/// Format a byte count like upload limits do, e.g. 13312 -> "13.3KB".
fn human_size(bytes: u64) -> String {
    let mut val = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if val < 1000.0 {
            return format!("{val:.1}{unit}");
        }
        val /= 1000.0;
    }
    format!("{val:.1}TB")
}

/// The number of bytes in e.g. "5MB", "800 kb" or "1.5G".
fn parse_size(text: &str) -> Result<u64> {
    let upper = text.trim().to_ascii_uppercase();
    let number = upper.strip_suffix('B').unwrap_or(&upper);
    let units = [('K', 1e3), ('M', 1e6), ('G', 1e9)];
    let scaled = units
        .iter()
        .find_map(|&(unit, scale)| Some((number.strip_suffix(unit)?, scale)));
    let (number, scale) = scaled.unwrap_or((number, 1.0));
    let bytes = number.trim_end().parse().map(|number: f64| number * scale);
    let bytes = bytes.ok().filter(|bytes| (1.0..1e15).contains(bytes));
    bytes
        .map(|bytes| bytes as u64)
        .ok_or_else(|| "expected a size like 5MB or 800KB".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_shown_in_the_largest_unit_and_read_back() {
        for (bytes, expected) in [
            (0, "0.0B"),
            (999, "999.0B"),
            (1000, "1.0KB"),
            (13_312, "13.3KB"),
            (12_345_678, "12.3MB"),
            (5_000_000_000_000, "5.0TB"),
        ] {
            assert_eq!(human_size(bytes), expected, "{bytes}");
        }
        for (text, expected) in [
            ("5MB", Some(5_000_000)),
            (" 800 kb ", Some(800_000)),
            ("1.5g", Some(1_500_000_000)),
            ("1234", Some(1234)),
            ("12B", Some(12)),
            ("0", None),
            ("-5MB", None),
            ("MB", None),
            ("nan", None),
            ("inf", None),
            ("5MiB", None),
            ("5 apples", None),
        ] {
            assert_eq!(parse_size(text).ok(), expected, "{text}");
        }
    }
}
