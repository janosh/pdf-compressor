//! Minimal client for the iLovePDF REST API: https://developer.ilovepdf.com/docs/api-reference

use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use clap::ValueEnum;
use serde::de::DeserializeOwned;
use serde_json::Value;
use ureq::http::Response;
use ureq::{Agent, Body, RequestBuilder, SendBody};

use crate::{Result, io_err};

/// Environment variable overriding the iLovePDF API base URL.
const API_URL_ENV: &str = "ILOVEPDF_API_URL";
/// Concurrent uploads per task. Bounded so big batches don't open dozens of connections.
const PARALLEL_UPLOADS: usize = 4;
/// iLovePDF bills compression at 10 credits per file: https://developer.ilovepdf.com/pricing
const CREDITS_PER_FILE: i64 = 10;
/// Files per iLovePDF task. The limit is undocumented: a task with 217 files was rejected
/// ("Maximum number of files allowed per upload has exceeded") while 15 at a time worked.
pub const MAX_FILES_PER_TASK: usize = 15;

type Reply = std::result::Result<Response<Body>, ureq::Error>;

/// How hard iLovePDF squeezes. `Extreme` noticeably degrades embedded images.
#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub enum CompressionLevel {
    Low,
    #[default]
    Recommended,
    Extreme,
}

/// An authenticated iLovePDF session.
pub struct Client {
    agent: Agent,
    scheme: String,
    base_url: String,
    auth_header: String,
}

impl Client {
    /// Authenticate with an iLovePDF public key against `$ILOVEPDF_API_URL`, by default
    /// https://api.ilovepdf.com.
    pub fn new(public_key: &str) -> Result<Self> {
        let base_url = std::env::var(API_URL_ENV).unwrap_or_default();
        let base_url = match base_url.trim().trim_end_matches('/') {
            "" => "https://api.ilovepdf.com".to_owned(),
            url => url.to_owned(),
        };
        let Some((scheme, _)) = base_url.split_once("://") else {
            return Err(format!("{API_URL_ENV} needs a scheme, got {base_url:?}"));
        };
        let scheme = scheme.to_owned();
        // per-read rather than global timeouts: big uploads/downloads may take long overall
        let agent: Agent = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_per_read(Some(Duration::from_secs(300)))
            .build()
            .into();
        let url = format!("{base_url}/v1/auth");
        let resp = agent.post(&url).send_form([("public_key", public_key)]);
        let token: String = field(&read_json(&url, resp)?, "token")?;
        let auth_header = format!("Bearer {token}");
        Ok(Self {
            agent,
            scheme,
            base_url,
            auth_header,
        })
    }

    fn authed<B>(&self, req: RequestBuilder<B>) -> RequestBuilder<B> {
        req.header("Authorization", &self.auth_header)
    }

    /// Files the remaining credits of the current billing cycle can still compress.
    pub fn remaining_files(&self) -> Result<i64> {
        let url = format!("{}/v1/info", self.base_url);
        let resp = self.authed(self.agent.get(&url)).call();
        let credits: i64 = field(&read_json(&url, resp)?, "remaining_credits")?;
        Ok(credits / CREDITS_PER_FILE)
    }

    /// Compress `pdfs` (at most `MAX_FILES_PER_TASK`) in one iLovePDF task. Returns the
    /// compressed bytes of each input, in input order. The server-side task is deleted
    /// afterwards, also when a step fails. A failed deletion only warns on stderr (iLovePDF
    /// expires tasks anyway), so results that already used up quota aren't thrown away.
    pub fn compress(
        &self,
        pdfs: &[PathBuf],
        level: CompressionLevel,
        password: Option<&str>,
    ) -> Result<Vec<Vec<u8>>> {
        let url = format!("{}/v1/start/compress", self.base_url);
        let resp = self.authed(self.agent.get(&url)).call();
        let json = read_json(&url, resp)?;
        let (server, task): (String, String) = (field(&json, "server")?, field(&json, "task")?);
        let task_url = format!("{}://{server}/v1", self.scheme);

        let result = self.run_task(&task_url, &task, pdfs, level, password);
        let url = format!("{task_url}/task/{task}");
        if let Err(err) = check_status(&url, self.authed(self.agent.delete(&url)).call()) {
            eprintln!("warning: failed to delete iLovePDF task {task}: {err}");
        }
        result
    }

    fn run_task(
        &self,
        task_url: &str,
        task: &str,
        pdfs: &[PathBuf],
        level: CompressionLevel,
        password: Option<&str>,
    ) -> Result<Vec<Vec<u8>>> {
        // Name uploads by input index so outputs map back unambiguously and local paths
        // never leave the machine.
        let level = format!("{level:?}").to_lowercase();
        let mut form: Vec<(String, String)> = vec![
            ("task".into(), task.into()),
            ("tool".into(), "compress".into()),
            ("compression_level".into(), level),
            ("output_filename".into(), "{filename}".into()),
        ];
        let server_filenames = self.upload_all(task_url, task, pdfs)?;
        for (idx, server_filename) in server_filenames.into_iter().enumerate() {
            form.push((format!("files[{idx}][filename]"), format!("{idx}.pdf")));
            form.push((format!("files[{idx}][server_filename]"), server_filename));
            if let Some(password) = password {
                form.push((format!("files[{idx}][password]"), password.to_owned()));
            }
        }

        crate::status(format!("Compressing {} PDFs on iLovePDF...", pdfs.len()));
        let url = format!("{task_url}/process");
        let resp = self.authed(self.agent.post(&url)).send_form(form);
        let output_filenumber: usize = field(&read_json(&url, resp)?, "output_filenumber")?;
        if output_filenumber != pdfs.len() {
            return Err(format!(
                "iLovePDF processed {output_filenumber} files, expected {}",
                pdfs.len()
            ));
        }

        crate::status("Downloading compressed PDFs...");
        let url = format!("{task_url}/download/{task}");
        let resp = self.authed(self.agent.get(&url)).call();
        let bytes = check_status(&url, resp)?
            .body_mut()
            .with_config()
            .limit(u64::MAX)
            .read_to_vec()
            .map_err(transport_err(&url))?;
        match pdfs.len() {
            1 => Ok(vec![bytes]),
            n_files => unzip_by_index(bytes, n_files),
        }
    }

    /// Upload `pdfs` with up to `PARALLEL_UPLOADS` concurrent requests. Returns server
    /// file names in input order. After the first failure no new uploads start.
    fn upload_all(&self, task_url: &str, task: &str, pdfs: &[PathBuf]) -> Result<Vec<String>> {
        let queue = Mutex::new(pdfs.iter().enumerate());
        let results = Mutex::new(vec![None; pdfs.len()]);
        crate::status(format!("Uploading 0/{} PDFs...", pdfs.len()));
        thread::scope(|scope| {
            for _ in 0..PARALLEL_UPLOADS {
                scope.spawn(|| {
                    loop {
                        // a separate statement, unlike `while let`, unlocks the queue before
                        // uploading
                        let next = queue.lock().unwrap().next();
                        let Some((idx, pdf)) = next else { break };
                        let result = self.upload(task_url, task, pdf, idx);
                        if result.is_err() {
                            queue.lock().unwrap().by_ref().for_each(drop);
                        }
                        let mut results = results.lock().unwrap();
                        results[idx] = Some(result);
                        let n_done = results.iter().flatten().count();
                        crate::status(format!("Uploading {n_done}/{} PDFs...", pdfs.len()));
                    }
                });
            }
        });
        // slots of uploads skipped after a failure stay None, the failure itself is returned
        let results = results.into_inner().unwrap();
        results.into_iter().flatten().collect()
    }

    /// Stream one PDF as multipart/form-data without loading it into memory.
    fn upload(&self, task_url: &str, task: &str, pdf: &Path, idx: usize) -> Result<String> {
        let file = fs::File::open(pdf).map_err(io_err(pdf))?;
        let file_len = file.metadata().map_err(io_err(pdf))?.len();
        // 128 random bits: a collision with the PDF's bytes is practically impossible
        let random = || RandomState::new().hash_one(idx);
        let boundary = format!("pdf-compressor-{:016x}{:016x}", random(), random());
        let head = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"task\"\r\n\r\n{task}\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{idx}.pdf\"\r\n\
             Content-Type: application/pdf\r\n\r\n"
        );
        let tail = format!("\r\n--{boundary}--\r\n");
        let content_length = head.len() as u64 + file_len + tail.len() as u64;
        let body = Cursor::new(head).chain(file).chain(Cursor::new(tail));

        let url = format!("{task_url}/upload");
        let content_type = format!("multipart/form-data; boundary={boundary}");
        let resp = self
            .authed(self.agent.post(&url))
            .header("Content-Type", content_type)
            // explicit length stops ureq from using chunked encoding for a streamed body
            .header("Content-Length", content_length.to_string())
            .send(SendBody::from_owned_reader(body));
        field(&read_json(&url, resp)?, "server_filename")
    }
}

/// Multi-file downloads are a ZIP whose entries are named `{idx}.pdf` (see `run_task`).
fn unzip_by_index(bytes: Vec<u8>, n_files: usize) -> Result<Vec<Vec<u8>>> {
    let zip_err = |err: zip::result::ZipError| format!("bad ZIP from iLovePDF: {err}");
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(zip_err)?;
    let mut outputs = vec![None; n_files];
    for entry_idx in 0..archive.len() {
        let mut entry = archive.by_index(entry_idx).map_err(zip_err)?;
        let name = entry.name().map_err(zip_err)?;
        let name = name.rsplit('/').next().unwrap_or_default().to_owned();
        let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
        let idx: Option<usize> = digits.parse().ok();
        let Some(slot @ None) = idx.and_then(|idx| outputs.get_mut(idx)) else {
            return Err(format!("unexpected or duplicate ZIP entry {name:?}"));
        };
        let content = slot.insert(Vec::new());
        entry.read_to_end(content).map_err(io_err(&name))?;
    }
    if let Some(idx) = outputs.iter().position(Option::is_none) {
        return Err(format!("ZIP has no entry for file {idx}"));
    }
    Ok(outputs.into_iter().flatten().collect())
}

fn transport_err(url: &str) -> impl FnOnce(ureq::Error) -> String {
    move |err| format!("request to {url} failed: {err}")
}

fn check_status(url: &str, resp: Reply) -> Result<Response<Body>> {
    let mut resp = resp.map_err(transport_err(url))?;
    if resp.status().is_success() {
        return Ok(resp);
    }
    let body = resp
        .body_mut()
        .read_to_string()
        .unwrap_or_else(|err| format!("<unreadable response body: {err}>"));
    let status = resp.status().as_u16();
    Err(format!("{url} returned HTTP {status}: {body}"))
}

fn read_json(url: &str, resp: Reply) -> Result<Value> {
    let mut resp = check_status(url, resp)?;
    resp.body_mut().read_json().map_err(transport_err(url))
}

// Field `key` of an iLovePDF JSON reply, failing if it's missing or has the wrong type.
fn field<T: DeserializeOwned>(json: &Value, key: &str) -> Result<T> {
    T::deserialize(&json[key]).map_err(|err| format!("bad {key:?} in iLovePDF reply {json}: {err}"))
}
