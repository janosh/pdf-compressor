mod common;

use std::fs;

use common::{TempDir, assert_contains};
use lopdf::{
    Document, EncryptionState, EncryptionVersion, LoadOptions, Object, Permissions, dictionary,
};

// dummy value for the --password flag, kept out of `password = "..."` shapes so secret
// scanners don't flag it
const UNLOCK_PHRASE: &str = "open-sesame";
// CSV quoting needs `"` in a file name, which Windows forbids
const B_STEM: &str = if cfg!(windows) { "b, c" } else { "b \"q\", c" };

// Text of every page, in order.
fn text(pdf: &str) -> Vec<String> {
    let doc = Document::load_with_options(
        pdf,
        LoadOptions {
            strict: true,
            ..Default::default()
        },
    );
    let doc = doc.unwrap();
    let pages = doc.get_pages();
    assert!(!pages.is_empty());
    pages
        .keys()
        .map(|&page| doc.extract_text(&[page]).unwrap())
        .collect()
}

fn size(path: &str) -> u64 {
    fs::metadata(path).unwrap().len()
}

#[test]
fn single_file_is_compressed_next_to_untouched_original() {
    let tmp = TempDir::new();
    let pdf = tmp.pdf("doc.pdf");
    let original = fs::read(&pdf).unwrap();
    let out = tmp.run(&[&pdf]);
    assert!(out.ok, "{}", out.stderr);
    let dest = tmp.join("doc-compressed.pdf");
    assert_eq!(
        fs::read(&pdf).unwrap(),
        original,
        "original must be untouched"
    );
    assert!(size(&dest) < size(&pdf));
    assert_eq!(text(&dest), text(&pdf));
    assert!(
        out.stdout.starts_with(&format!("'{pdf}': 13.0KB -> ")),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .ends_with(&format!("% smaller. Saved as {dest}.\n")),
        "{}",
        out.stdout
    );
    // no temp files left behind
    let entries = fs::read_dir(tmp.join("")).unwrap();
    let mut names: Vec<_> = entries.map(|entry| entry.unwrap().file_name()).collect();
    names.sort();
    assert_eq!(names, ["doc-compressed.pdf", "doc.pdf"]);

    // compressing again gains nothing
    let out = tmp.run(&[&dest, "--min-red", "1"]);
    assert!(out.ok, "{}", out.stderr);
    assert_contains(&out.stdout, "kept original.");
    assert!(!fs::exists(tmp.join("doc-compressed-compressed.pdf")).unwrap());
}

#[test]
fn directories_are_searched_once_and_written_to_outdir() {
    let tmp = TempDir::new();
    // directory input is searched recursively; the same file passed again (differently
    // spelled) and via a symlinked dir is only compressed once
    let pdf_a = tmp.pdf("in/a.pdf");
    tmp.pdf("in/sub/b.PDF");
    // hidden entries (macOS resource forks, VCS dirs) are skipped
    tmp.pdf("in/._a.pdf");
    tmp.pdf("in/.git/x.pdf");
    fs::write(tmp.join("in/notes.txt"), "ignored inside dirs").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("..", tmp.join("in/sub/loop")).unwrap();
    let (indir, outdir) = (tmp.join("in"), tmp.join("out"));

    let respelled = tmp.join("in/sub/../a.pdf");
    let out = tmp.run(&[&indir, &pdf_a, &respelled, "-o", &outdir, "-s", ""]);
    assert!(out.ok, "{}", out.stderr);
    for name in ["a.pdf", "b.PDF"] {
        assert_eq!(text(&format!("{outdir}/{name}")), text(&pdf_a), "{name}");
    }
    let sep = std::path::MAIN_SEPARATOR;
    assert_contains(&out.stdout, &format!("[2/2] '{indir}{sep}sub{sep}b.PDF': "));
    assert_contains(&out.stdout, " in total across 2 files: 25.9KB -> ");
}

#[test]
// macOS and Windows always use the real system trash, which tests mustn't fill; on Linux the
// freedesktop trash lives under the test's HOME
#[cfg(target_os = "linux")]
fn in_place_trashes_original_and_keeps_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new();
    let pdf = tmp.pdf("doc.pdf");
    let original = fs::read(&pdf).unwrap();
    fs::set_permissions(&pdf, fs::Permissions::from_mode(0o600)).unwrap();
    let out = tmp.run(&["-i", &pdf, "--min-red", "99"]);
    assert_contains(&out.stdout, "(needs more than 99%), kept original.");
    assert_eq!(fs::read(&pdf).unwrap(), original);

    let out = tmp.run(&["-i", &pdf, "--min-red", "0"]);
    assert!(out.ok, "{}", out.stderr);
    assert!(size(&pdf) < original.len() as u64);
    assert_contains(&out.stdout, "Original moved to the trash.");
    let mode = fs::metadata(&pdf).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "in-place replacement must keep permissions");
    let trashed = fs::read(tmp.join(".local/share/Trash/files/doc.pdf")).unwrap();
    assert_eq!(trashed, original, "original must be in the trash");
}

#[test]
fn files_that_cannot_be_compressed_safely_are_refused() {
    let tmp = TempDir::new();
    let (signed, locked) = (tmp.join("signed.pdf"), tmp.join("locked.pdf"));
    let mut doc = Document::load(common::DUMMY_PDF).unwrap();
    doc.trailer
        .set("ID", vec![Object::string_literal("0123456789abcdef"); 2]);
    let state = EncryptionState::try_from(EncryptionVersion::V2 {
        document: &doc,
        owner_password: "owner",
        user_password: UNLOCK_PHRASE,
        key_length: 128,
        permissions: Permissions::all(),
    });
    let mut encrypted = doc.clone();
    encrypted.encrypt(&state.unwrap()).unwrap();
    encrypted.save(&locked).unwrap();
    // nested in its form field and the list of fields, as some tools write it
    let signature = dictionary! { "ByteRange" => vec![0.into(), 9.into()] };
    let field = dictionary! { "FT" => "Sig", "V" => signature };
    let form = doc.add_object(dictionary! { "Fields" => vec![field.into()] });
    doc.catalog_mut().unwrap().set("AcroForm", form);
    doc.save(&signed).unwrap();
    let (cut_off, fake) = (tmp.join("cut-off.pdf"), tmp.join("fake.pdf"));
    fs::write(&cut_off, &fs::read(common::DUMMY_PDF).unwrap()[..9000]).unwrap();
    fs::write(&fake, "not a PDF").unwrap();
    // one unreadable object, which lenient parsers skip, losing its content
    let broken = tmp.join("broken.pdf");
    let mut bytes = fs::read(common::DUMMY_PDF).unwrap();
    let font = b"<</Type/Font/";
    let at = bytes.windows(font.len()).position(|part| part == font);
    bytes[at.unwrap()] = b'?';
    fs::write(&broken, bytes).unwrap();

    for (pdf, args, expected) in [
        (&signed, &[][..], "digitally signed"),
        (&locked, &[], "pass --password"),
        (&locked, &["--password", "wrong"], "can't read PDF"),
        (&cut_off, &[], "can't read PDF"),
        (&fake, &[], "can't read PDF"),
        (&broken, &[], "can't read PDF"),
    ] {
        let before = fs::read(pdf).unwrap();
        let out = tmp.run(&[&[&**pdf], args].concat());
        assert!(!out.ok, "{pdf} {args:?}: {}", out.stdout);
        assert_contains(&out.stderr, expected);
        assert_eq!(fs::read(pdf).unwrap(), before);
        assert!(!fs::exists(pdf.replace(".pdf", "-compressed.pdf")).unwrap());
    }

    let out = tmp.run(&[&locked, "--password", UNLOCK_PHRASE]);
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(
        text(&tmp.join("locked-compressed.pdf")),
        text(common::DUMMY_PDF)
    );
}

#[test]
fn write_failure_is_per_file_and_stats_still_written() {
    let tmp = TempDir::new();
    let (pdf_a, pdf_b) = (tmp.pdf("a.pdf"), tmp.pdf(&format!("{B_STEM}.pdf")));
    // a directory where b's output should go makes that one write fail
    fs::create_dir(tmp.join(&format!("{B_STEM}-compressed.pdf"))).unwrap();
    let stats = tmp.join("stats.CSV"); // extension is case-insensitive
    let out = tmp.run(&[&pdf_a, &pdf_b, "--write-stats-path", &stats]);
    assert!(!out.ok, "partial failure must exit non-zero");
    let dest_a = tmp.join("a-compressed.pdf");
    assert_contains(&out.stdout, &format!("[1/2] '{pdf_a}'"));
    assert_contains(&out.stderr, &format!("[2/2] '{pdf_b}': 13.0KB -> "));
    assert_contains(&out.stderr, ", failed: ");

    let csv = fs::read_to_string(&stats).unwrap();
    let lines: Vec<_> = csv.lines().collect();
    let header =
        "file,original size (B),compressed size (B),size reduction (B),size reduction (%),action";
    assert_eq!(lines[0], header);
    assert_eq!(lines.len(), 3, "{csv}");
    let quoted_b = format!("\"{}\",", pdf_b.replace('"', "\"\""));
    assert!(lines[2].starts_with(&quoted_b), "{}", lines[2]);
    let (before, after) = (size(&pdf_a), size(&dest_a));
    let saved = before - after;
    let pct = saved as f64 / before as f64 * 100.0;
    let sizes = format!(",{before},{after},{saved},{pct:.4},");
    assert_contains(lines[2], &format!("{sizes}\"failed: "));
    assert!(
        lines[1].ends_with(&format!("{sizes}\"saved as {dest_a}\"")),
        "{}",
        lines[1]
    );
}

#[test]
fn input_errors_fail_before_any_file_is_written() {
    let tmp = TempDir::new();
    let pdf = tmp.pdf("d/doc.pdf");
    tmp.pdf("d/doc_c.pdf");
    tmp.pdf("other/doc.pdf");
    tmp.pdf("upper/Doc.pdf");
    fs::write(tmp.join("d/notes.txt"), "").unwrap();
    let path = |rel| tmp.join(rel);
    let (overwrite, collide) = (
        "would overwrite an input PDF",
        "multiple inputs would be written to",
    );
    // Doc.pdf and doc.pdf are the same file on default macOS/Windows file systems
    let (upper, out2) = (path("upper/Doc.pdf"), path("out2"));
    let upper_args = vec![&*pdf, &upper, "-o", &out2, "-s", ""];
    let case_insensitive = cfg!(any(target_os = "macos", windows)).then_some((upper_args, collide));
    for (args, expected) in [
        (vec![&*pdf, "-s", ""], overwrite),
        (vec![&pdf, "-s", "", "-o", &path("d")], overwrite),
        // new/ doesn't exist yet, but new/../d is d
        (vec![&pdf, "-s", "", "-o", &path("new/../d")], overwrite),
        // doc.pdf -> doc_c.pdf would clobber the other input
        (vec![&path("d"), "-s", "_c"], overwrite),
        (
            vec![&pdf, &path("other/doc.pdf"), "-o", &path("out")],
            collide,
        ),
        (
            vec![&pdf, "-s", "/nope/x"],
            "suffix must not contain path separators",
        ),
        (
            vec![&pdf, "--write-stats-path", "stats.xlsx"],
            "must end in .csv",
        ),
        (
            vec![&pdf, "--write-stats-path", "nope/stats.csv"],
            "stats dir nope does not exist",
        ),
        (vec![&path("missing.pdf")], "missing.pdf does not exist"),
        (vec![&path("missing-dir")], "missing-dir does not exist"),
        (
            vec![&path("d/notes.txt"), &pdf],
            "1 input files aren't PDFs",
        ),
        (vec![&pdf, "-i", "-s", "x"], "cannot be used with"),
    ]
    .into_iter()
    .chain(case_insensitive)
    {
        let out = tmp.run(&args);
        assert!(!out.ok, "{args:?}");
        assert_contains(&out.stderr, expected);
        assert_eq!(out.stdout, "", "{args:?}");
    }
}

#[test]
fn no_input_pdfs_is_a_silent_noop() {
    let tmp = TempDir::new();
    let empty = tmp.join("empty");
    fs::create_dir(&empty).unwrap();
    for args in [&[][..], &[&*empty]] {
        let out = tmp.run(args);
        assert!(out.ok, "{args:?}");
        assert_eq!(out.stdout + &out.stderr, "", "{args:?}");
    }
}

#[test]
fn version_flag() {
    let tmp = TempDir::new();
    for flag in ["-v", "--version"] {
        let out = tmp.run(&[flag]);
        assert!(out.ok);
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(out.stdout, format!("pdf-compressor {version}\n"));
    }
}
