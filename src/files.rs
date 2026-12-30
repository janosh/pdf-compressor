//! Input discovery, output placement and size bookkeeping around `pdf::compress`.

use std::collections::{BTreeSet, HashSet};
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{Result, io_err, pdf};

/// Suffix appended to compressed file names unless `--suffix` overrides it.
pub const DEFAULT_SUFFIX: &str = "-compressed";

// macOS reports refused trash access with a generic error, so say what usually fixes it.
const TRASH_HINT: &str = if cfg!(target_os = "macos") {
    " (if access was denied: grant your terminal Full Disk Access in System Settings > Privacy \
     & Security, then quit it with Cmd+Q and reopen it, or retry once iCloud finishes syncing \
     the file)"
} else {
    ""
};

pub enum Action {
    /// Written to this path. Equal to the input path when the original was replaced (and
    /// moved to the trash).
    Saved(PathBuf),
    /// Compression didn't beat `min_size_reduction`, nothing was written.
    KeptOriginal,
    /// Reading, compressing or writing the file failed. The original is untouched unless the
    /// message says it was moved to the trash (`--inplace`). If trashing the original failed,
    /// the message says whether the compressed PDF was kept next to it.
    Failed(String),
}

pub struct FileStats {
    pub path: PathBuf,
    pub original_size: u64,
    pub compressed_size: u64,
    pub action: Action,
}

impl FileStats {
    /// Bytes saved (negative if compression made the file bigger).
    pub fn reduction(&self) -> i64 {
        self.original_size as i64 - self.compressed_size as i64
    }

    /// Fraction of the original size saved, in [-inf, 1].
    pub fn reduction_ratio(&self) -> f64 {
        self.reduction() as f64 / self.original_size.max(1) as f64
    }
}

/// Expand `paths` into a sorted list of PDFs, deduplicated by canonical path. Directories
/// are searched recursively for `*.pdf`, skipping hidden entries (e.g. macOS `._*` resource
/// forks, `.git`) and symlinked directories. Missing paths and explicitly passed non-PDF
/// files are an error.
pub fn collect_pdfs(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let (mut seen, mut pdfs, mut others) = (HashSet::new(), Vec::new(), BTreeSet::new());
    let mut add = |path: PathBuf| -> Result<()> {
        if seen.insert(path.canonicalize().map_err(io_err(&path))?) {
            pdfs.push(path);
        }
        Ok(())
    };
    for path in paths {
        if !path.exists() {
            return Err(format!("{} does not exist", path.display()));
        }
        if path.is_dir() {
            walk_pdfs(path, &mut add)?;
        } else if is_pdf(path) {
            add(path.clone())?;
        } else {
            others.insert(path.display().to_string());
        }
    }
    if !others.is_empty() {
        let (n_others, list) = (others.len(), Vec::from_iter(others).join(", "));
        return Err(format!("{n_others} input files aren't PDFs: {list}"));
    }
    pdfs.sort();
    Ok(pdfs)
}

fn is_pdf(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
}

fn walk_pdfs(dir: &Path, add: &mut impl FnMut(PathBuf) -> Result<()>) -> Result<()> {
    for entry in fs::read_dir(dir).map_err(io_err(dir))? {
        let entry = entry.map_err(io_err(dir))?;
        if entry.file_name().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let path = entry.path();
        // file_type() doesn't follow symlinks: recursing only into real dirs avoids cycles
        if entry.file_type().map_err(io_err(&path))?.is_dir() {
            walk_pdfs(&path, add)?;
        } else if is_pdf(&path) && path.is_file() {
            add(path)?;
        }
    }
    Ok(())
}

/// Where each PDF's compressed copy goes: `{stem}{suffix}.pdf` in `dir`, or next to each
/// original if `dir` is `None`. Creates `dir` if needed. Errors if an output would overwrite
/// any input, two outputs collide, or the suffix is a path.
pub fn output_paths(pdfs: &[PathBuf], dir: Option<&Path>, suffix: &str) -> Result<Vec<PathBuf>> {
    if suffix.chars().any(std::path::is_separator) {
        return Err(format!(
            "suffix must not contain path separators, got {suffix:?}, use --outdir instead"
        ));
    }
    // create first so `normalize` can canonicalize paths like `new/../d` reliably
    if let Some(dir) = dir {
        fs::create_dir_all(dir).map_err(io_err(dir))?;
    }
    let inputs = pdfs.iter().map(|pdf| normalize(pdf));
    let inputs: HashSet<_> = inputs.collect::<Result<_>>()?;
    let mut dests = HashSet::new();
    let dest_path = |pdf: &PathBuf| -> Result<PathBuf> {
        let parent = dir.or(pdf.parent()).unwrap_or(Path::new(""));
        let dest = parent.join(suffixed_name(pdf, suffix));
        let key = normalize(&dest)?;
        if inputs.contains(&key) {
            return Err(format!(
                "output {} would overwrite an input PDF: change --suffix or --outdir, or \
                 compress in place",
                dest.display()
            ));
        }
        if !dests.insert(key) {
            return Err(format!(
                "multiple inputs would be written to {}: compress them separately or \
                 without --outdir",
                dest.display()
            ));
        }
        Ok(dest)
    };
    pdfs.iter().map(dest_path).collect()
}

// File name for the compressed version of `pdf`: `{stem}{suffix}.{ext}`.
fn suffixed_name(pdf: &Path, suffix: &str) -> String {
    let stem = pdf.file_stem().unwrap_or_default().to_string_lossy();
    let ext = pdf.extension().unwrap_or_default().to_string_lossy();
    format!("{stem}{suffix}.{ext}")
}

// Comparison key for a file that may not exist yet: canonical parent + file name, case-folded
// where the default file systems are case-insensitive (macOS, Windows).
fn normalize(path: &Path) -> Result<PathBuf> {
    let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty());
    let parent = parent.unwrap_or(Path::new("."));
    let key = parent.canonicalize().map_err(io_err(parent))?;
    let key = key.join(path.file_name().unwrap_or_default());
    if cfg!(any(target_os = "macos", windows)) {
        return Ok(key.to_string_lossy().to_lowercase().into());
    }
    Ok(key)
}

/// Compress `pdf` into `dest` if that makes it more than `min_pct` percent smaller. `dest == pdf`
/// replaces the original, which is moved to the trash. Failures are recorded as
/// `Action::Failed`, not returned, so other files go on.
pub fn compress(pdf: &Path, dest: &Path, options: &pdf::Options, min_pct: u8) -> FileStats {
    let mut stat = FileStats {
        path: pdf.to_path_buf(),
        original_size: 0,
        compressed_size: 0,
        action: Action::KeptOriginal,
    };
    let result = fs::read(pdf).map_err(io_err(pdf)).and_then(|original| {
        stat.original_size = original.len() as u64;
        stat.compressed_size = stat.original_size;
        let bytes = pdf::compress(&original, options)?;
        stat.compressed_size = bytes.len() as u64;
        if worth_keeping(&stat, min_pct) {
            place(pdf, dest, &bytes, move_to_trash)?;
            stat.action = Action::Saved(dest.to_path_buf());
        }
        Ok(())
    });
    if let Err(err) = result {
        stat.action = Action::Failed(err);
    }
    stat
}

// Strictly more than `min_pct` percent smaller, in exact integer arithmetic.
fn worth_keeping(stats: &FileStats, min_pct: u8) -> bool {
    let reduction = i128::from(stats.reduction());
    reduction > 0 && reduction * 100 > i128::from(min_pct) * i128::from(stats.original_size)
}

// Write `bytes` to `dest` atomically: a temp file in the same dir, renamed over `dest`.
// So a failed write never truncates an existing file.
// If `dest` is `pdf`, `trash` removes the original first (injected so tests needn't touch the
// real system trash).
fn place(
    pdf: &Path,
    dest: &Path,
    bytes: &[u8],
    trash: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let in_place = pdf == dest;
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dest.with_file_name(format!(".{name}.tmp"));
    let staged = fs::write(&tmp, bytes).map_err(io_err(&tmp)).and_then(|()| {
        if in_place {
            // keep the original's permissions, e.g. a private 0600 document
            let perms = fs::metadata(pdf).map_err(io_err(pdf))?.permissions();
            fs::set_permissions(&tmp, perms).map_err(io_err(&tmp))?;
            trash(pdf).map_err(|err| keep_beside_original(&tmp, pdf, &err))?;
        }
        Ok(())
    });
    staged.inspect_err(|_| {
        let _ = fs::remove_file(&tmp); // our own temp file, may not exist
    })?;
    fs::rename(&tmp, dest).map_err(|err| {
        if in_place {
            // don't delete the only remaining copy of the compressed PDF
            let tmp = tmp.display();
            return format!(
                "original moved to the trash, but moving compressed PDF {tmp} into place failed: {err}"
            );
        }
        let _ = fs::remove_file(&tmp);
        io_err(dest)(err)
    })
}

// Trashing the original failed, so it stays where it is. Rather than discard the compressed
// result, save it next to the original under the name a run without --inplace would use. The
// file still counts as failed. A hard link never replaces an existing file (unlike rename);
// the caller then deletes `tmp` either way.
fn keep_beside_original(tmp: &Path, pdf: &Path, trash_err: &str) -> String {
    let kept_path = pdf.with_file_name(suffixed_name(pdf, DEFAULT_SUFFIX));
    let kept = kept_path.display();
    let outcome = match fs::hard_link(tmp, &kept_path) {
        Ok(()) => format!("saved as {kept}, replace the original with it by hand"),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            format!("discarded, {kept} already exists")
        }
        Err(err) => format!("discarded, saving it as {kept} failed: {err}"),
    };
    format!("compressed PDF {outcome}. {trash_err}")
}

/// Move a file to the system trash (macOS Trash, Windows Recycle Bin, freedesktop trash).
fn move_to_trash(path: &Path) -> Result<()> {
    #[allow(unused_mut)] // only mutated on macOS
    let mut trash = trash::TrashContext::default();
    // NSFileManager instead of the default Finder scripting: no permission prompt or sound,
    // which suits a CLI (but Finder may not offer "Put Back")
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        trash.set_delete_method(DeleteMethod::NsFileManager);
    }
    let shown = path.display();
    let msg = |err| format!("moving {shown} to the trash failed: {err}{TRASH_HINT}");
    trash.delete(path).map_err(msg)
}

/// Check `path` is a `.csv` file in an existing dir. Call before compressing so a typo
/// doesn't fail after the work is done.
pub fn check_stats_path(path: &Path) -> Result<()> {
    let (ext, dir) = (path.extension().unwrap_or_default(), path.parent());
    if !ext.eq_ignore_ascii_case("csv") {
        let shown = path.display();
        return Err(format!("stats path must end in .csv, got {shown}"));
    }
    match dir {
        Some(dir) if !dir.as_os_str().is_empty() && !dir.is_dir() => {
            Err(format!("stats dir {} does not exist", dir.display()))
        }
        _ => Ok(()),
    }
}

/// Write per-file stats as CSV.
pub fn write_stats(stats: &[FileStats], path: &Path) -> Result<()> {
    let quote = |field: String| format!("\"{}\"", field.replace('"', "\"\""));
    let mut csv = String::from(
        "file,original size (B),compressed size (B),size reduction (B),size reduction (%),action\n",
    );
    for stat in stats {
        let action = match &stat.action {
            Action::Saved(dest) if dest == &stat.path => "replaced original".to_owned(),
            Action::Saved(dest) => format!("saved as {}", dest.display()),
            Action::KeptOriginal => "kept original".to_owned(),
            Action::Failed(err) => format!("failed: {err}"),
        };
        let (file, action) = (quote(stat.path.display().to_string()), quote(action));
        let (orig, comp, red) = (stat.original_size, stat.compressed_size, stat.reduction());
        let pct = stat.reduction_ratio() * 100.0;
        writeln!(csv, "{file},{orig},{comp},{red},{pct:.4},{action}").expect("writing to a String");
    }
    fs::write(path, csv).map_err(io_err(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(original_size: u64, compressed_size: u64) -> FileStats {
        FileStats {
            path: PathBuf::new(),
            original_size,
            compressed_size,
            action: Action::KeptOriginal,
        }
    }

    #[test]
    fn reduction_ratio_handles_growth_and_empty() {
        assert_eq!(stat(100, 75).reduction_ratio(), 0.25);
        assert_eq!(stat(100, 150).reduction(), -50);
        assert_eq!(stat(0, 0).reduction_ratio(), 0.0);
    }

    #[test]
    fn in_place_keeps_compressed_pdf_when_trash_fails() {
        // (existing doc-compressed.pdf, trash works, doc.pdf after, doc-compressed.pdf after, error)
        let rows = [
            (None, true, "small", None, ""),
            (None, false, "original", Some("small"), "PDF saved as"),
            (
                Some("older"),
                false,
                "original",
                Some("older"),
                "already exists",
            ),
        ];
        for (row_idx, (existing_kept, trash_ok, pdf_after, kept_after, err_part)) in
            rows.into_iter().enumerate()
        {
            // row index, not values: Windows forbids e.g. `"` in file names
            let dir = std::env::temp_dir().join(format!(
                "pdf-compressor-place-{}-{row_idx}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            let pdf = dir.join("doc.pdf");
            let kept = dir.join(format!("doc{DEFAULT_SUFFIX}.pdf"));
            fs::write(&pdf, "original").unwrap();
            if let Some(text) = existing_kept {
                fs::write(&kept, text).unwrap();
            }

            let trash = |path: &Path| {
                if trash_ok {
                    fs::remove_file(path).map_err(io_err(path))
                } else {
                    Err("trash refused".to_owned())
                }
            };
            let err = place(&pdf, &pdf, b"small", trash).err().unwrap_or_default();
            assert_eq!(err.is_empty(), trash_ok, "{err}");
            assert!(trash_ok || err.ends_with(". trash refused"), "{err}");
            assert!(err.contains(err_part), "{err}");
            assert_eq!(fs::read_to_string(&pdf).unwrap(), pdf_after);
            assert_eq!(fs::read_to_string(&kept).ok().as_deref(), kept_after);
            let n_files = fs::read_dir(&dir).unwrap().count();
            assert_eq!(
                n_files,
                1 + usize::from(kept_after.is_some()),
                "temp file left"
            );
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn worth_keeping_is_strictly_more_than_threshold() {
        for (orig, comp, min_pct, expected) in [
            (10_000, 9_000, 10, false), // exactly 10% is not more than 10%
            (10_000, 8_999, 10, true),
            (25, 18, 28, false), // exactly 28%, f64 math got this wrong
            (100, 100, 0, false),
            (100, 99, 0, true),
            (100, 150, 0, false),
            (0, 0, 0, false),
            (u64::MAX / 2, 1, 100, false),
            (u64::MAX / 2, 1, 99, true),
        ] {
            assert_eq!(
                worth_keeping(&stat(orig, comp), min_pct),
                expected,
                "{orig} -> {comp} at {min_pct}%"
            );
        }
    }
}
