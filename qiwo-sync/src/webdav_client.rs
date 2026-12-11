use crate::dav_transport::{
    DavEndpoint, DavTransport, TimeoutProfile, error_body, read_bounded_body,
};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use reqwest::Method;
use reqwest::StatusCode;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

/// Validate a private-settings URL without including credentials in diagnostics.
pub fn validate_private_settings_url(value: &str) -> Result<()> {
    crate::dav_transport::validate_private_settings_url(value).map(drop)
}

fn propfind() -> Method {
    Method::from_bytes(b"PROPFIND").expect("PROPFIND is a valid method name")
}

fn mkcol() -> Method {
    Method::from_bytes(b"MKCOL").expect("MKCOL is a valid method name")
}

#[derive(Clone)]
pub struct WebDavClient {
    transport: DavTransport,
    endpoint: DavEndpoint,
    known_collections: Arc<Mutex<HashSet<String>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CollectionProbe {
    Exists,
    Missing,
}

impl WebDavClient {
    pub fn new(base_url: &str, username: Option<&str>, password: Option<&str>) -> Result<Self> {
        let endpoint = DavEndpoint::new(base_url, username.unwrap_or(""))?;
        Ok(Self {
            endpoint,
            transport: DavTransport::new(TimeoutProfile::Transfer, username.zip(password))?,
            known_collections: Arc::default(),
        })
    }

    pub async fn ensure_root(&self) -> Result<()> {
        self.ensure_collection("").await
    }

    /// Upload a local file, streamed from disk.
    ///
    /// The body used to be `fs::read`, i.e. the whole file in memory before the
    /// first byte went out. The synced set is dominated by `sync/<device>/`
    /// dictionary snapshots — one set per device, growing with use — so that is
    /// not a handful of small YAML files. Streaming keeps the footprint at one
    /// buffer regardless of file size, which matters most on the Android side.
    pub async fn put_file(&self, relative_path: &str, local_path: &Path) -> Result<()> {
        let url = self.build_url(relative_path)?;
        self.ensure_parent_collection(relative_path).await?;

        let file = fs::File::open(local_path)
            .await
            .with_context(|| format!("opening {}", local_path.display()))?;
        // Content-Length lets servers reject an oversized body up front and stops
        // reqwest falling back to chunked encoding, which some WebDAV hosts refuse.
        let length = file.metadata().await?.len();

        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(file));
        let resp = self
            .transport
            .request(Method::PUT, url.clone())
            .header(reqwest::header::CONTENT_LENGTH, length)
            .body(body)
            .send()
            .await?;

        ensure_success(resp, url.as_str())
    }

    /// Upload bytes.
    pub async fn put_bytes(&self, relative_path: &str, bytes: Vec<u8>) -> Result<()> {
        let url = self.build_url(relative_path)?;
        self.ensure_parent_collection(relative_path).await?;
        let resp = self
            .transport
            .request(Method::PUT, url.clone())
            .body(bytes)
            .send()
            .await?;

        ensure_success(resp, url.as_str())
    }

    /// Download up to 64 MiB into memory. Returns None if 404.
    /// Use `download_file` to stream larger files to disk.
    pub async fn get_bytes(&self, relative_path: &str) -> Result<Option<Vec<u8>>> {
        let url = self.build_url(relative_path)?;
        let resp = self
            .transport
            .request(Method::GET, url.clone())
            .send()
            .await?;

        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }

        if !resp.status().is_success() {
            let status = resp.status();
            let body = error_body(resp).await;
            return Err(HttpFailure(format!(
                "GET {} failed: HTTP {} {}",
                url,
                status.as_u16(),
                body
            ))
            .into());
        }

        Ok(Some(
            read_bounded_body(resp, crate::lifecycle::store::MAX_OBJECT_BYTES)
                .await
                .map_err(|e| e.message("下载对象超过大小限制", "下载对象读取中断"))?,
        ))
    }

    /// Download a remote file to local path.
    ///
    /// The body lands in a sibling temp file that is renamed into place only
    /// after it is fully written and flushed. A dropped connection mid-download
    /// would otherwise leave a truncated `default.custom.yaml` — or a truncated
    /// user dictionary snapshot — in the live Rime directory.
    pub async fn download_file(&self, relative_path: &str, target: &Path) -> Result<()> {
        let url = self.build_url(relative_path)?;
        let resp = self
            .transport
            .request(Method::GET, url.clone())
            .send()
            .await?;

        if !resp.status().is_success() {
            return Err(HttpFailure(format!(
                "GET {} failed: HTTP {}",
                url,
                resp.status().as_u16()
            ))
            .into());
        }

        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).await?;
        }

        let staging = staging_path(target);

        stream_then_rename(resp, &staging, target)
            .await
            .with_context(|| format!("writing {}", target.display()))
    }

    // ---- internal helpers ----

    /// Creates the collections leading up to `relative_path`, if any.
    ///
    /// Both upload paths go through this. `put_bytes` used to skip it, which
    /// only worked because the one thing it uploads lives at the root.
    async fn ensure_parent_collection(&self, relative_path: &str) -> Result<()> {
        let normalized = crate::paths::normalize_relative(relative_path);
        let Some((parent, _)) = normalized.rsplit_once('/') else {
            return Ok(());
        };

        if parent.is_empty() {
            return Ok(());
        }

        self.ensure_collection(parent).await
    }

    fn build_url(&self, relative_path: &str) -> Result<reqwest::Url> {
        self.endpoint
            .url_for(&crate::paths::normalize_relative(relative_path), false)
    }

    async fn ensure_collection(&self, relative_path: &str) -> Result<()> {
        let normalized = crate::paths::normalize_relative(relative_path);
        let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();

        if segments.is_empty() {
            self.ensure_collection_exists("").await?;
            return Ok(());
        }

        let mut current = String::new();
        for seg in &segments {
            if !current.is_empty() {
                current.push('/');
            }
            current.push_str(seg);
            self.ensure_collection_exists(&current).await?;
        }

        Ok(())
    }

    async fn ensure_collection_exists(&self, relative_path: &str) -> Result<()> {
        let normalized = crate::paths::normalize_relative(relative_path);

        // The lock is deliberately held across the probe. Transfers run
        // concurrently, so releasing it first would let every file under
        // `sync/<device>/` race to PROPFIND and MKCOL the same collection —
        // spending more round trips than the concurrency saves. Serialising
        // collection creation costs nothing: it happens once per directory.
        let mut known = self.known_collections.lock().await;
        if known.contains(&normalized) {
            return Ok(());
        }

        match self.probe_collection(&normalized).await? {
            CollectionProbe::Exists => {}
            CollectionProbe::Missing => self.mkcol(&normalized).await?,
        }

        known.insert(normalized);
        Ok(())
    }

    async fn probe_collection(&self, relative_path: &str) -> Result<CollectionProbe> {
        let url = self.build_url(relative_path)?;

        let resp = self
            .transport
            .request(propfind(), url.clone())
            .header("Depth", "0")
            .send()
            .await?;

        let status_code = resp.status();
        match status_code {
            StatusCode::OK | StatusCode::MULTI_STATUS => Ok(CollectionProbe::Exists),
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::CONFLICT => {
                Ok(CollectionProbe::Missing)
            }
            _ => {
                let body = error_body(resp).await;
                Err(HttpFailure(format!(
                    "PROPFIND {} failed: HTTP {} {}",
                    url,
                    status_code.as_u16(),
                    body
                ))
                .into())
            }
        }
    }

    async fn mkcol(&self, relative_path: &str) -> Result<()> {
        let url = self.build_url(relative_path)?;

        let resp = self.transport.request(mkcol(), url.clone()).send().await?;

        let status_code = resp.status();
        match status_code {
            StatusCode::CREATED | StatusCode::OK | StatusCode::NO_CONTENT => Ok(()),
            StatusCode::METHOD_NOT_ALLOWED => Ok(()),
            _ => {
                let body = error_body(resp).await;
                Err(HttpFailure(format!(
                    "MKCOL {} failed: HTTP {} {}",
                    url,
                    status_code.as_u16(),
                    body
                ))
                .into())
            }
        }
    }
}

/// Sibling staging path used by [`WebDavClient::download_file`].
///
/// Kept next to the target so the rename stays on one filesystem; the leading
/// dot keeps it out of Rime's way if a crash leaves one behind, and the suffix
/// is excluded by [`crate::file_selector::FileSelector`].
fn staging_path(target: &Path) -> std::path::PathBuf {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_string());

    match target.parent() {
        Some(parent) => parent.join(format!(".{name}.qiwo-part")),
        None => std::path::PathBuf::from(format!(".{name}.qiwo-part")),
    }
}

/// Streams a response body into `staging`, then renames it onto `target`.
///
/// Chunked rather than `Response::bytes()` so a multi-megabyte dictionary
/// snapshot never has to exist in memory in one piece.
async fn stream_then_rename(
    mut resp: reqwest::Response,
    staging: &Path,
    target: &Path,
) -> Result<()> {
    // Synchronous open/rename keep file ownership unambiguous if the transfer
    // future is cancelled. The large writes and flush still use async I/O.
    struct Partial<'a>(&'a Path);
    impl Drop for Partial<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0);
        }
    }
    let file = std::fs::File::create(staging)?;
    let _partial = Partial(staging);
    let mut file = fs::File::from_std(file);
    while let Some(chunk) = resp.chunk().await? {
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);

    std::fs::rename(staging, target)?;
    Ok(())
}

#[derive(Debug)]
struct HttpFailure(String);
impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for HttpFailure {}

/// Diagnostics safe for the private-settings CLI (HTTP bodies may contain secrets).
pub fn private_diagnostic(error: &anyhow::Error) -> String {
    if error.is::<HttpFailure>() || error.is::<reqwest::Error>() {
        "WebDAV sync failed; check connectivity and credentials".into()
    } else if error.is::<serde_json::Error>() {
        "Invalid sync manifest or state file".into()
    } else {
        error.to_string()
    }
}

fn ensure_success(resp: reqwest::Response, url: &str) -> Result<()> {
    let status = resp.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(HttpFailure(format!(
            "Request to {} failed: HTTP {}",
            url,
            status.as_u16()
        ))
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread;

    #[derive(Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
    }

    // Current-thread on purpose: the library must not need `rt-multi-thread`, and
    // a workspace build would otherwise hide that via feature unification.
    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn start_server<F>(
        expected_requests: usize,
        responder: F,
    ) -> (
        String,
        Arc<StdMutex<Vec<RecordedRequest>>>,
        thread::JoinHandle<()>,
    )
    where
        F: Fn(&RecordedRequest) -> u16 + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let base_url = format!("http://{}/dav", address);
        let requests = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let responder = Arc::new(responder);

        let handle = thread::spawn(move || {
            for _ in 0..expected_requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0_u8; 4096];
                let read = stream.read(&mut buffer).unwrap();
                let request_text = String::from_utf8_lossy(&buffer[..read]);
                let request_line = request_text.lines().next().unwrap_or_default();
                let mut parts = request_line.split_whitespace();
                let request = RecordedRequest {
                    method: parts.next().unwrap_or_default().to_string(),
                    path: parts.next().unwrap_or_default().to_string(),
                };
                let status = responder(&request);
                recorded.lock().unwrap().push(request);

                let reason = match status {
                    200 => "OK",
                    201 => "Created",
                    204 => "No Content",
                    207 => "Multi-Status",
                    404 => "Not Found",
                    405 => "Method Not Allowed",
                    409 => "Conflict",
                    _ => "Error",
                };
                let body = "";
                write!(
                    stream,
                    "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    reason,
                    body.len(),
                    body
                )
                .unwrap();
            }
        });

        (base_url, requests, handle)
    }

    #[test]
    fn conflicting_collection_is_reprobed() {
        let (url, _, server) = start_server(4, |r| if r.method == "PROPFIND" { 404 } else { 409 });
        let client = WebDavClient::new(&url, None, None).unwrap();
        block_on(async {
            for _ in 0..2 {
                assert!(
                    client
                        .ensure_root()
                        .await
                        .unwrap_err()
                        .to_string()
                        .contains("409")
                );
            }
        });
        server.join().unwrap();
    }

    #[test]
    fn ensure_root_probes_existing_collection_once() {
        let (base_url, requests, server) = start_server(1, |request| {
            assert_eq!(request.method, "PROPFIND");
            207
        });
        let client = WebDavClient::new(&base_url, None, None).unwrap();

        block_on(async {
            client.ensure_root().await.unwrap();
            client.ensure_root().await.unwrap();
        });
        server.join().unwrap();

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PROPFIND");
        assert_eq!(requests[0].path, "/dav/");
    }

    #[test]
    fn ensure_collection_creates_missing_segments_once() {
        let (base_url, requests, server) =
            start_server(4, |request| match request.method.as_str() {
                "PROPFIND" => 404,
                "MKCOL" => 201,
                _ => 500,
            });
        let client = WebDavClient::new(&base_url, None, None).unwrap();

        block_on(async {
            client.ensure_collection("sync/android").await.unwrap();
            client.ensure_collection("sync/android").await.unwrap();
        });
        server.join().unwrap();

        let requests = requests.lock().unwrap();
        let observed = requests
            .iter()
            .map(|request| (request.method.as_str(), request.path.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            observed,
            vec![
                ("PROPFIND", "/dav/sync"),
                ("MKCOL", "/dav/sync"),
                ("PROPFIND", "/dav/sync/android"),
                ("MKCOL", "/dav/sync/android"),
            ]
        );
    }
}
