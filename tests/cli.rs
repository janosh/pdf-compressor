mod common;

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{MockServer, TempDir, assert_contains, zip_entries};

const SMALL: &[u8] = b"%PDF-small";
// dummy value for the --password flag, kept out of `password = "..."` shapes so secret
// scanners don't flag it
const UNLOCK_PHRASE: &str = "open-sesame";
// CSV quoting needs `"` in a file name, which Windows forbids
const B_STEM: &str = if cfg!(windows) { "b, c" } else { "b \"q\", c" };

#[test]
fn missing_api_key_gives_friendly_error() {
    let tmp = TempDir::new();
    for args in [&["--report-quota"][..], &[common::DUMMY_PDF]] {
        let out = tmp.run(None, args);
        assert!(!out.ok, "{args:?}");
        assert_contains(&out.stderr, "needs an iLovePDF public key");
        assert_contains(&out.stderr, "ILOVEPDF_PUBLIC_KEY");
        assert_contains(&out.stderr, "--set-api-key");
    }
}

#[test]
fn set_api_key_persists_key_used_by_report_quota() {
    let tmp = TempDir::new();
    let set_key = |input| common::run_with_stdin(tmp.cmd(None).arg("--set-api-key"), input);
    for input in ["foo\n", ""] {
        let out = set_key(input);
        assert!(!out.ok, "{input:?}");
        assert_contains(&out.stderr, "must start with 'project_public_'");
    }
    // the key is read from stdin, never taken as an argument (which would land in shell
    // history), and --set-api-key can't be combined with other args
    for extra in ["project_public_abc", "a.pdf"] {
        let mut cmd = tmp.cmd(None);
        let out = common::run_with_stdin(cmd.args(["--set-api-key", extra]), "project_public_x\n");
        assert!(!out.ok, "{extra}");
        assert_contains(&out.stderr, "cannot be used with");
    }

    // no prompt when stdin isn't a terminal, so piping keeps stderr clean
    let out = set_key(" project_public_abc \n");
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(out.stderr, "");
    let key_file = tmp.join("config/pdf-compressor/api-key");
    let saved_key = fs::read_to_string(&key_file).unwrap();
    assert_eq!(saved_key, "project_public_abc\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "API key file must be owner-only");
    }

    // the saved key is used when the env var is absent
    let api = MockServer::ilovepdf(vec![]);
    let mut cmd = tmp.cmd(Some(&api));
    let out = common::run(cmd.env_remove("ILOVEPDF_PUBLIC_KEY").arg("--report-quota"));
    assert!(out.ok, "{}", out.stderr);
    // 2105 credits at 10 per compressed file
    assert_eq!(out.stdout, "Remaining files in this billing cycle: 210\n");
    let (auth, info) = (api.request("/v1/auth"), api.request("/v1/info"));
    assert_eq!(auth.form()["public_key"], "project_public_abc");
    assert_eq!(info.headers["authorization"], "Bearer tok");
}

#[test]
fn single_file_with_suffix_runs_full_task_workflow() {
    let tmp = TempDir::new();
    let pdf = tmp.pdf("doc.pdf");
    let original = fs::read(&pdf).unwrap();
    let api = MockServer::ilovepdf(vec![SMALL.to_vec()]);

    let args = [&*pdf, "--cl", "extreme", "--password", UNLOCK_PHRASE];
    let out = tmp.run(Some(&api), &args);
    assert!(out.ok, "{}", out.stderr);
    let dest = tmp.join("doc-compressed.pdf");
    assert_eq!(fs::read(&dest).unwrap(), SMALL);
    let after = fs::read(&pdf).unwrap();
    assert_eq!(after, original, "original must be untouched");
    let expected = format!("'{pdf}': 13.0KB -> 10.0B, 12.9KB = 100% smaller. Saved as {dest}.\n");
    assert_eq!(out.stdout, expected);
    // no temp files left behind
    let entries = fs::read_dir(tmp.join("")).unwrap();
    let mut names: Vec<_> = entries.map(|entry| entry.unwrap().file_name()).collect();
    names.sort();
    assert_eq!(names, ["doc-compressed.pdf", "doc.pdf"]);

    let expected_paths = [
        "POST /v1/auth",
        "GET /v1/start/compress",
        "POST /v1/upload",
        "POST /v1/process",
        "GET /v1/download/T1",
        "DELETE /v1/task/T1",
    ];
    assert_eq!(api.paths(), expected_paths);
    let upload = api.request("/v1/upload");
    assert_eq!(upload.headers["authorization"], "Bearer tok");
    let boundary = upload.headers["content-type"]
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    // exact framing: task field, then the PDF named by index so local names don't leak
    let expected_body = [
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"task\"\r\n\r\nT1\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"0.pdf\"\r\n\
             Content-Type: application/pdf\r\n\r\n"
        )
        .as_bytes(),
        &original,
        format!("\r\n--{boundary}--\r\n").as_bytes(),
    ]
    .concat();
    assert!(upload.body == expected_body, "unexpected multipart body");

    let form = api.request("/v1/process").form();
    for (key, val) in [
        ("task", "T1"),
        ("tool", "compress"),
        ("compression_level", "extreme"),
        ("files[0][filename]", "0.pdf"),
        ("files[0][server_filename]", "srv0"),
        ("files[0][password]", UNLOCK_PHRASE),
    ] {
        assert_eq!(form.get(key).map(String::as_str), Some(val), "{key}");
    }
}

#[test]
fn multiple_files_map_zip_entries_to_inputs_and_write_to_outdir() {
    let tmp = TempDir::new();
    // directory input is searched recursively; the same file passed again (differently
    // spelled) and via a symlinked dir is only uploaded once
    let pdf_a = tmp.pdf("in/a.pdf");
    tmp.pdf("in/sub/b.PDF");
    // hidden entries (macOS resource forks, VCS dirs) are skipped
    tmp.pdf("in/._a.pdf");
    tmp.pdf("in/.git/x.pdf");
    fs::write(tmp.join("in/notes.txt"), "ignored inside dirs").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("..", tmp.join("in/sub/loop")).unwrap();
    let (indir, outdir) = (tmp.join("in"), tmp.join("out"));
    let api = MockServer::ilovepdf(vec![b"AAA".to_vec(), b"BBBB".to_vec()]);

    let respelled = tmp.join("in/sub/../a.pdf");
    let args = [&indir, &pdf_a, &respelled, "-o", &outdir, "-s", ""];
    let out = tmp.run(Some(&api), &args);
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(api.requests_to("/v1/upload").len(), 2);
    assert_eq!(fs::read(format!("{outdir}/a.pdf")).unwrap(), b"AAA");
    assert_eq!(fs::read(format!("{outdir}/b.PDF")).unwrap(), b"BBBB");
    let sep = std::path::MAIN_SEPARATOR;
    assert_contains(&out.stdout, &format!("[2/2] '{indir}{sep}sub{sep}b.PDF': "));
    let total = "Saved 25.9KB in total across 2 files: 25.9KB -> 7.0B";
    assert_contains(&out.stdout, total);
    let form = api.request("/v1/process").form();
    assert!(!form.contains_key("files[0][password]"));
}

#[test]
fn malformed_server_responses_are_rejected() {
    let download = "/v1/download/T1";
    let duplicate = "unexpected or duplicate ZIP entry";
    for (path, body, expected) in [
        (
            download,
            zip_entries([("0.pdf", "A"), ("sub/0.pdf", "B")]),
            &*format!("{duplicate} \"0.pdf\""),
        ),
        (
            download,
            zip_entries([("0.pdf", "A"), ("7.pdf", "B")]),
            &format!("{duplicate} \"7.pdf\""),
        ),
        (
            download,
            zip_entries([("1.pdf", "B")]),
            "ZIP has no entry for file 0",
        ),
        (download, b"not a zip".to_vec(), "bad ZIP from iLovePDF"),
        (
            "/v1/process",
            br#"{"output_filenumber": 3}"#.to_vec(),
            "processed 3 files, expected 2",
        ),
        ("/v1/process", b"{}".to_vec(), "bad \"output_filenumber\""),
    ] {
        let tmp = TempDir::new();
        let (pdf_a, pdf_b) = (tmp.pdf("a.pdf"), tmp.pdf("b.pdf"));
        let api = MockServer::ilovepdf_with(vec![], move |req| {
            (req.path == path).then(|| (200, body.clone()))
        });
        let out = tmp.run(Some(&api), &[&pdf_a, &pdf_b]);
        assert!(!out.ok);
        assert_contains(&out.stderr, expected);
        // a failing first task is a plain error, not a partial run
        assert!(!out.stderr.contains("stopped after"), "{}", out.stderr);
        assert!(!fs::exists(tmp.join("a-compressed.pdf")).unwrap());
        assert_eq!(api.paths().last().unwrap(), "DELETE /v1/task/T1");
    }
}

#[test]
// macOS and Windows always use the real system trash, which tests mustn't fill; on Linux the
// freedesktop trash lives under the test's HOME
#[cfg(target_os = "linux")]
fn in_place_trashes_original_and_keeps_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new();
    let pdf = tmp.join("doc.pdf");
    fs::write(&pdf, vec![1; 10_000]).unwrap();
    fs::set_permissions(&pdf, fs::Permissions::from_mode(0o600)).unwrap();
    // exactly 10% smaller: not more than the 10% default for --inplace
    let api = MockServer::ilovepdf(vec![vec![0; 9_000]]);
    let out = tmp.run(Some(&api), &["-i", &pdf]);
    assert_contains(&out.stdout, "needs more than 10%");
    assert_eq!(fs::read(&pdf).unwrap(), vec![1; 10_000]);

    let api = MockServer::ilovepdf(vec![SMALL.to_vec()]);
    let out = tmp.run(Some(&api), &["-i", &pdf]);
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(fs::read(&pdf).unwrap(), SMALL);
    assert_contains(&out.stdout, "Original moved to the trash.");
    let mode = fs::metadata(&pdf).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "in-place replacement must keep permissions");
    let trashed = fs::read(tmp.join(".local/share/Trash/files/doc.pdf")).unwrap();
    assert_eq!(trashed, vec![1; 10_000], "original must be in the trash");
}

#[test]
fn min_size_reduction_keeps_original() {
    let tmp = TempDir::new();
    let pdf = tmp.join("doc.pdf");
    fs::write(&pdf, vec![1; 10_000]).unwrap();
    let dest = tmp.join("doc-compressed.pdf");
    let kept = "smaller (needs more than 10%), kept original.";
    for (output_len, min_red, written, expected) in [
        // exactly 10% smaller is not *more than* 10%
        (9_000, "10", false, &*format!("only 10.0% {kept}")),
        (9_000, "9", true, "= 10% smaller. Saved as"),
        (9_050, "10", false, &format!("only 9.5% {kept}")),
        (10_005, "0", false, "not smaller, kept original."),
    ] {
        let _ = fs::remove_file(&dest);
        let api = MockServer::ilovepdf(vec![vec![0; output_len]]);
        let out = tmp.run(Some(&api), &[&pdf, "--min-red", min_red]);
        assert!(out.ok, "{}", out.stderr);
        let exists = fs::exists(&dest).unwrap();
        assert_eq!(exists, written, "{output_len} B at --min-red {min_red}");
        assert_contains(&out.stdout, expected);
    }
}

#[test]
fn input_errors_fail_before_any_api_request() {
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
        let api = MockServer::ilovepdf(vec![SMALL.to_vec()]);
        let out = tmp.run(Some(&api), &args);
        assert!(!out.ok, "{args:?}");
        assert_contains(&out.stderr, expected);
        let paths = api.paths();
        assert!(paths.is_empty(), "{args:?} made requests: {paths:?}");
    }
}

#[test]
fn no_input_pdfs_is_a_silent_noop() {
    let tmp = TempDir::new();
    let empty = tmp.join("empty");
    fs::create_dir(&empty).unwrap();
    let api = MockServer::ilovepdf(vec![]);
    for args in [&[][..], &[&*empty]] {
        let out = tmp.run(Some(&api), args);
        assert!(out.ok, "{args:?}");
        assert_eq!(out.stdout + &out.stderr, "", "{args:?}");
    }
    assert!(api.paths().is_empty());
}

#[test]
fn task_is_deleted_and_delete_failure_only_warns() {
    for (fail_path, status, body, succeeds, expected) in [
        (
            "/v1/process",
            400,
            "bad password",
            false,
            "/v1/process returned HTTP 400: bad password",
        ),
        (
            "/v1/task/T1",
            503,
            "busy",
            true,
            "warning: failed to delete iLovePDF task T1",
        ),
    ] {
        let tmp = TempDir::new();
        let pdf = tmp.pdf("doc.pdf");
        let api = MockServer::ilovepdf_with(vec![SMALL.to_vec()], move |req| {
            (req.path == fail_path).then(|| (status, body.as_bytes().to_vec()))
        });
        let out = tmp.run(Some(&api), &[&pdf]);
        assert_eq!(out.ok, succeeds, "{fail_path}");
        assert_contains(&out.stderr, expected);
        assert_eq!(api.paths().last().unwrap(), "DELETE /v1/task/T1");
        // results that already used quota are kept even if cleanup fails
        let written = fs::exists(tmp.join("doc-compressed.pdf")).unwrap();
        assert_eq!(written, succeeds);
    }
}

#[test]
fn write_failure_is_per_file_and_stats_still_written() {
    let tmp = TempDir::new();
    let (pdf_a, pdf_b) = (tmp.pdf("a.pdf"), tmp.pdf(&format!("{B_STEM}.pdf")));
    // a directory where b's output should go makes that one write fail
    fs::create_dir(tmp.join(&format!("{B_STEM}-compressed.pdf"))).unwrap();
    let api = MockServer::ilovepdf(vec![b"AAA".to_vec(), b"BBB".to_vec()]);
    let stats = tmp.join("stats.CSV"); // extension is case-insensitive
    let out = tmp.run(Some(&api), &[&pdf_a, &pdf_b, "--write-stats-path", &stats]);
    assert!(!out.ok, "partial failure must exit non-zero");
    let dest_a = tmp.join("a-compressed.pdf");
    assert_eq!(fs::read(&dest_a).unwrap(), b"AAA");
    assert_contains(&out.stdout, &format!("[1/2] '{pdf_a}'"));
    let b_line = format!("[2/2] '{pdf_b}': 13.0KB -> 3.0B, failed: ");
    assert_contains(&out.stderr, &b_line);

    let csv = fs::read_to_string(&stats).unwrap();
    let lines: Vec<_> = csv.lines().collect();
    let header =
        "file,original size (B),compressed size (B),size reduction (B),size reduction (%),action";
    assert_eq!(lines[0], header);
    assert_eq!(lines.len(), 3, "{csv}");
    let quoted_b = format!("\"{}\",", pdf_b.replace('"', "\"\""));
    assert!(lines[2].starts_with(&quoted_b), "{}", lines[2]);
    assert_contains(lines[2], ",13264,3,13261,99.9774,\"failed: ");
    let saved_a = format!(",13264,3,13261,99.9774,\"saved as {dest_a}\"");
    assert!(lines[1].ends_with(&saved_a), "{}", lines[1]);
}

#[test]
fn version_flag() {
    let tmp = TempDir::new();
    for flag in ["-v", "--version"] {
        let out = tmp.run(None, &[flag]);
        assert!(out.ok);
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(out.stdout, format!("pdf-compressor {version}\n"));
    }
}

#[test]
fn uploads_run_in_parallel_and_stop_after_first_failure() {
    static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
    static MAX_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

    let tmp = TempDir::new();
    let pdfs: Vec<_> = (0..6).map(|idx| tmp.pdf(&format!("f{idx}.pdf"))).collect();
    let args: Vec<&str> = pdfs.iter().map(String::as_str).collect();
    let outputs = (0..6).map(|idx| vec![b'x'; idx + 1]).collect();
    let api = MockServer::ilovepdf_with(outputs, |req| {
        if req.path == "/v1/upload" {
            let now = IN_FLIGHT.fetch_add(1, Ordering::SeqCst) + 1;
            MAX_IN_FLIGHT.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(100));
            IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
        }
        None
    });
    let out = tmp.run(Some(&api), &args);
    assert!(out.ok, "{}", out.stderr);
    let max = MAX_IN_FLIGHT.load(Ordering::SeqCst);
    assert!(
        (2..=4).contains(&max),
        "expected 2-4 parallel uploads, got {max}"
    );
    // uploads finish out of order but each server file maps back to its input
    let form = api.request("/v1/process").form();
    for idx in 0..6 {
        let server_filename = &form[&format!("files[{idx}][server_filename]")];
        assert_eq!(server_filename, &format!("srv{idx}"));
        let dest = tmp.join(&format!("f{idx}-compressed.pdf"));
        assert_eq!(fs::read(dest).unwrap().len(), idx + 1);
    }

    let api = MockServer::ilovepdf_with(vec![], |req| {
        (req.path == "/v1/upload").then(|| (500, b"boom".to_vec()))
    });
    let out = tmp.run(Some(&api), &args);
    assert_contains(&out.stderr, "/v1/upload returned HTTP 500: boom");
    let uploads = api.requests_to("/v1/upload").len();
    assert!(uploads <= 4, "new uploads after a failure: {uploads}");
    assert!(api.requests_to("/v1/process").is_empty());
    assert_eq!(api.paths().last().unwrap(), "DELETE /v1/task/T1");
}

#[test]
fn inputs_beyond_one_task_run_in_batches_and_a_failed_batch_keeps_earlier_ones() {
    // 17 PDFs take two iLovePDF tasks of 15 and 2 files
    for fail_second_task in [false, true] {
        let tmp = TempDir::new();
        for idx in 0..17 {
            tmp.pdf(&format!("in/{idx:02}.pdf"));
        }
        let output = |idx| format!("%PDF-{idx}").into_bytes();
        let outputs: Vec<_> = (0..17).map(output).collect();
        let starts = AtomicUsize::new(0);
        let api = MockServer::ilovepdf_with(outputs.clone(), move |req| {
            let second_start =
                req.path == "/v1/start/compress" && starts.fetch_add(1, Ordering::SeqCst) == 1;
            (fail_second_task && second_start).then(|| {
                let body = r#"{"message":"Sorry, you already used all your monthly credits."}"#;
                (401, body.as_bytes().to_vec())
            })
        });
        let (outdir, stats) = (tmp.join("out"), tmp.join("stats.csv"));
        let indir = tmp.join("in");
        let args = [
            &*indir,
            "-o",
            &outdir,
            "-s",
            "",
            "--write-stats-path",
            &stats,
        ];
        let out = tmp.run(Some(&api), &args);
        assert_eq!(out.ok, !fail_second_task, "{}", out.stderr);

        let processed = api.requests_to("/v1/process");
        let files_per_task: Vec<_> = processed.iter().map(common::Request::n_files).collect();
        let expected = if fail_second_task {
            &[15][..]
        } else {
            &[15, 2]
        };
        assert_eq!(files_per_task, expected);
        // each task's outputs land on its own inputs, and a failed task writes nothing
        let n_done = if fail_second_task { 15 } else { 17 };
        for (idx, expected) in outputs.iter().enumerate() {
            let written = fs::read(format!("{outdir}/{idx:02}.pdf"));
            if idx < n_done {
                assert_eq!(&written.unwrap(), expected, "{idx}");
            } else {
                assert!(written.is_err(), "{idx}");
            }
        }
        // the files a finished task paid for are still reported and recorded
        assert_contains(&out.stdout, "[15/17] ");
        let stats_rows = fs::read_to_string(&stats).unwrap();
        let n_rows = stats_rows
            .lines()
            .filter(|line| line.contains(".pdf"))
            .count();
        assert_eq!(n_rows, n_done);
        if fail_second_task {
            assert_contains(&out.stderr, "stopped after 15 of 17 PDFs");
            assert_contains(&out.stderr, "used all your monthly credits");
        }
    }
}
