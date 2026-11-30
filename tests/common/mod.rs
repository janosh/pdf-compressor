// Test helpers: a scratch dir and a tiny in-process HTTP server mocking the iLovePDF API.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;

// nothing listens here, so tests without a mock API fail fast if they make a request
const UNREACHABLE: &str = "http://127.0.0.1:9";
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

    // CLI command with this dir as isolated HOME/config dir and (optionally) a mock API + key.
    pub fn cmd(&self, api: Option<&MockServer>) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pdf-compressor"));
        cmd.env_remove("ILOVEPDF_PUBLIC_KEY")
            .env("HOME", &self.0)
            .env("XDG_DATA_HOME", self.0.join(".local/share"))
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("APPDATA", self.0.join("config"))
            .env("ILOVEPDF_API_URL", api.map_or(UNREACHABLE, |api| &api.url));
        if api.is_some() {
            cmd.env("ILOVEPDF_PUBLIC_KEY", "project_public_test");
        }
        cmd
    }

    pub fn run(&self, api: Option<&MockServer>, args: &[&str]) -> Run {
        run(self.cmd(api).args(args))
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

pub fn run(cmd: &mut Command) -> Run {
    run_with_stdin(cmd, "")
}

// Run `cmd` with `input` piped to its stdin.
pub fn run_with_stdin(cmd: &mut Command, input: &str) -> Run {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pdf-compressor");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    let out = child.wait_with_output().expect("run pdf-compressor");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    Run {
        ok: out.status.success(),
        stdout: text(&out.stdout),
        stderr: text(&out.stderr),
    }
}

// Assert `haystack` contains `needle`, showing both on failure.
#[track_caller]
pub fn assert_contains(haystack: &str, needle: &str) {
    assert!(haystack.contains(needle), "{needle:?} not in:\n{haystack}");
}

#[derive(Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    // Decoded application/x-www-form-urlencoded body.
    pub fn form(&self) -> HashMap<String, String> {
        let decode = |text: &str| {
            let unplus = |byte| if byte == b'+' { b' ' } else { byte };
            let mut bytes = text.bytes().map(unplus);
            let mut out = Vec::new();
            while let Some(byte) = bytes.next() {
                if byte != b'%' {
                    out.push(byte);
                    continue;
                }
                let hex = [bytes.next().expect("hex"), bytes.next().expect("hex")];
                let hex = std::str::from_utf8(&hex).expect("hex");
                out.push(u8::from_str_radix(hex, 16).expect("hex"));
            }
            String::from_utf8(out).expect("utf8 form")
        };
        let body = String::from_utf8_lossy(&self.body);
        let pairs = body.split('&').filter_map(|pair| pair.split_once('='));
        pairs.map(|(key, val)| (decode(key), decode(val))).collect()
    }

    // Number of files a /v1/process request asks to process.
    pub fn n_files(&self) -> usize {
        self.form()
            .keys()
            .filter(|key| key.ends_with("[server_filename]"))
            .count()
    }
}

pub struct MockServer {
    pub url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

type Reply = (u16, Vec<u8>);

impl MockServer {
    // Mock of a well-behaved iLovePDF: compresses input `idx` to `outputs[idx]`. Successive
    // tasks are T1, T2, ... and each takes the next outputs after those of earlier tasks.
    // Multi-file downloads are ZIPs with entries in reverse order to exercise index mapping.
    pub fn ilovepdf(outputs: Vec<Vec<u8>>) -> Self {
        Self::ilovepdf_with(outputs, |_| None)
    }

    // Like `ilovepdf` but `override_fn` can answer any request first.
    pub fn ilovepdf_with(
        outputs: Vec<Vec<u8>>,
        override_fn: impl Fn(&Request) -> Option<Reply> + Send + Sync + 'static,
    ) -> Self {
        let n_tasks = AtomicUsize::new(0);
        // outputs used so far, and the slice of `outputs` each processed task gets
        let task_outputs = Mutex::new((0, HashMap::<String, Range<usize>>::new()));
        let handler = move |req: &Request| {
            if let Some(resp) = override_fn(req) {
                return resp;
            }
            let ok = |val: serde_json::Value| (200, val.to_string().into_bytes());
            let path = req.path.as_str();
            if path == "/v1/auth" {
                ok(json!({"token": "tok"}))
            } else if path == "/v1/info" {
                ok(json!({"remaining_credits": 2105}))
            } else if path == "/v1/start/compress" {
                let task = format!("T{}", n_tasks.fetch_add(1, Ordering::SeqCst) + 1);
                ok(json!({"server": req.headers["host"], "task": task}))
            } else if path == "/v1/upload" {
                // name the server file after the uploaded part's `{idx}.pdf` so the test can
                // check uploads finishing out of order still map back to the right input
                let body = String::from_utf8_lossy(&req.body);
                let name = body.split("filename=\"").nth(1).expect("file part");
                let idx: String = name.chars().take_while(char::is_ascii_digit).collect();
                ok(json!({"server_filename": format!("srv{idx}")}))
            } else if path == "/v1/process" {
                let n_files = req.n_files();
                let (used, tasks) = &mut *task_outputs.lock().expect("lock");
                tasks.insert(req.form()["task"].clone(), *used..*used + n_files);
                *used += n_files;
                ok(json!({"output_filenumber": n_files, "download_filename": "x"}))
            } else if let Some(task) = path.strip_prefix("/v1/download/") {
                let range = task_outputs.lock().expect("lock").1[task].clone();
                match &outputs[range] {
                    [single] => (200, single.clone()),
                    many => {
                        let entries = many.iter().enumerate().rev();
                        let entries = entries.map(|(idx, out)| (format!("{idx}.pdf"), out));
                        (200, zip_entries(entries))
                    }
                }
            } else if path.starts_with("/v1/task/T") && req.method == "DELETE" {
                ok(json!({}))
            } else {
                let msg = format!("no mock for {} {path}", req.method);
                (404, msg.into_bytes())
            }
        };

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (recorded, handler) = (Arc::clone(&requests), Arc::new(handler));
        // one thread per connection so concurrent client requests really overlap
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let (handler, recorded) = (Arc::clone(&handler), Arc::clone(&recorded));
                std::thread::spawn(move || serve(stream, &*handler, &recorded));
            }
        });
        Self { url, requests }
    }

    // "{method} {path}" of every request so far, in order.
    pub fn paths(&self) -> Vec<String> {
        let requests = self.requests.lock().expect("lock");
        let path = |req: &Request| format!("{} {}", req.method, req.path);
        requests.iter().map(path).collect()
    }

    pub fn requests_to(&self, path: &str) -> Vec<Request> {
        let requests = self.requests.lock().expect("lock");
        requests
            .iter()
            .filter(|req| req.path == path)
            .cloned()
            .collect()
    }

    pub fn request(&self, path: &str) -> Request {
        let first = self.requests_to(path).into_iter().next();
        first.unwrap_or_else(|| panic!("no request to {path}"))
    }
}

fn serve(
    mut stream: TcpStream,
    handler: &dyn Fn(&Request) -> Reply,
    recorded: &Mutex<Vec<Request>>,
) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace().map(str::to_owned);
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).expect("read header");
        let Some((key, val)) = header.split_once(':') else {
            break;
        }; // blank line ends headers
        headers.insert(key.trim().to_lowercase(), val.trim().to_owned());
    }
    let chunked = headers.contains_key("transfer-encoding");
    assert!(!chunked, "chunked bodies unsupported");
    let len = headers.get("content-length").map_or("0", String::as_str);
    let mut body = vec![0; len.parse().expect("content length")];
    reader.read_exact(&mut body).expect("read body");
    let request = Request {
        method,
        path,
        headers,
        body,
    };
    let (status, resp_body) = handler(&request);
    recorded.lock().expect("lock").push(request);
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp_body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&resp_body);
}

pub fn zip_entries(
    entries: impl IntoIterator<Item = (impl Into<String>, impl AsRef<[u8]>)>,
) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, content) in entries {
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file(name.into(), options).expect("zip entry");
        writer.write_all(content.as_ref()).expect("zip write");
    }
    writer.finish().expect("zip finish").into_inner()
}
