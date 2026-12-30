// Test helpers: a scratch dir and running the CLI in it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const DUMMY_PDF: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/dummy.pdf");

// Directory under the system temp dir, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let idx = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("pdf-compressor-test-{}-{idx}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    // Path of `rel` inside this dir, as a string to pass as CLI argument.
    pub fn join(&self, rel: &str) -> String {
        self.0.join(rel).to_str().expect("UTF-8 path").to_owned()
    }

    // Copy the dummy PDF to `rel` inside this dir and return its path.
    pub fn pdf(&self, rel: &str) -> String {
        let path = self.join(rel);
        fs::create_dir_all(Path::new(&path).parent().expect("has parent")).expect("mkdir");
        fs::copy(DUMMY_PDF, &path).expect("copy dummy PDF");
        path
    }

    // Run the CLI with this dir as HOME, so Linux's trash stays inside it.
    pub fn run(&self, args: &[&str]) -> Run {
        let out = Command::new(env!("CARGO_BIN_EXE_pdf-compressor"))
            .env("HOME", &self.0)
            .env("XDG_DATA_HOME", self.0.join(".local/share"))
            .args(args)
            .output()
            .expect("run pdf-compressor");
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        Run {
            ok: out.status.success(),
            stdout: text(&out.stdout),
            stderr: text(&out.stderr),
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub struct Run {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

// Assert `haystack` contains `needle`, showing both on failure.
#[track_caller]
pub fn assert_contains(haystack: &str, needle: &str) {
    assert!(haystack.contains(needle), "{needle:?} not in:\n{haystack}");
}
