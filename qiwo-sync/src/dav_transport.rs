//! Shared WebDAV wire policy. Callers retain their own status and capability checks.
use anyhow::{Result, anyhow, ensure};
use reqwest::{Client, Method, RequestBuilder, Response, Url};
use sha2::{Digest, Sha256};
use std::time::Duration;

#[derive(Clone)]
pub(crate) struct DavEndpoint {
    root: Url,
    username: String,
}

impl DavEndpoint {
    pub(crate) fn new(root: &str, username: &str) -> Result<Self> {
        let mut root = validate_private_settings_url(root)?;
        if !root.path().ends_with('/') {
            root.path_segments_mut()
                .map_err(|_| anyhow!("Invalid WebDAV URL"))?
                .push("");
        }
        Ok(Self {
            root,
            username: username.into(),
        })
    }

    pub(crate) fn root(&self) -> &Url {
        &self.root
    }

    pub(crate) fn url_for(&self, path: &str, is_dir: bool) -> Result<Url> {
        let mut url = self.root.clone();
        if !path.is_empty() {
            ensure!(crate::inventory::valid_path(path), "远端路径无效");
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| anyhow!("远端地址无效"))?;
            segments.pop_if_empty().extend(path.split('/'));
            if is_dir {
                segments.push("");
            }
        }
        Ok(url)
    }

    // Preserve the on-disk cleanup plan identity.
    pub(crate) fn endpoint_id(&self) -> String {
        format!(
            "{:x}",
            Sha256::digest(format!("{}\n{}", self.root, self.username))
        )
    }

    pub(crate) fn managed_id(&self, state: &Url) -> String {
        format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(state.as_str(), &self.username))
                    .expect("serializable endpoint")
            )
        )
    }
}

pub(crate) fn validate_private_settings_url(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Invalid WebDAV URL"
    );
    Ok(url)
}

#[derive(Clone, Copy)]
pub(crate) enum TimeoutProfile {
    Metadata,
    Transfer,
}

impl TimeoutProfile {
    fn timeouts(self) -> (Duration, Option<Duration>, Option<Duration>) {
        let seconds = Duration::from_secs;
        match self {
            Self::Metadata => (seconds(10), Some(seconds(20)), None),
            Self::Transfer => (seconds(30), None, Some(seconds(60))),
        }
    }
}

#[derive(Clone)]
pub(crate) struct DavTransport {
    client: Client,
    credentials: Option<(String, String)>,
}
impl DavTransport {
    pub(crate) fn new(profile: TimeoutProfile, credentials: Option<(&str, &str)>) -> Result<Self> {
        let (connect, total, read) = profile.timeouts();
        let mut builder = Client::builder()
            .user_agent("QiwoSync/1.0")
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(connect);
        if let Some(total) = total {
            builder = builder.timeout(total);
        }
        if let Some(read) = read {
            builder = builder.read_timeout(read);
        }
        Ok(Self {
            client: builder.build()?,
            credentials: credentials.map(|(u, p)| (u.into(), p.into())),
        })
    }
    pub(crate) fn request(&self, method: Method, url: Url) -> RequestBuilder {
        let request = self.client.request(method, url);
        match &self.credentials {
            Some((user, password)) => request.basic_auth(user, Some(password)),
            None => request,
        }
    }
    #[cfg(test)]
    pub(crate) fn set_client(&mut self, client: Client) {
        self.client = client;
    }
}

#[derive(Debug)]
pub(crate) enum BodyError {
    TooLarge,
    Interrupted,
}

impl BodyError {
    pub(crate) fn message(&self, size: &str, read: &str) -> anyhow::Error {
        match self {
            Self::TooLarge => anyhow!("{size}"),
            Self::Interrupted => anyhow!("{read}"),
        }
    }
}

pub(crate) async fn read_bounded_body(
    mut response: Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BodyError> {
    if response
        .content_length()
        .is_some_and(|n| n > max_bytes as u64)
    {
        return Err(BodyError::TooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| BodyError::Interrupted)? {
        if chunk.len() > max_bytes - bytes.len() {
            return Err(BodyError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
pub(crate) async fn error_body(response: Response) -> String {
    match read_bounded_body(response, 16 * 1024).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(BodyError::TooLarge) => "response body exceeds 16 KiB".into(),
        Err(BodyError::Interrupted) => "response body interrupted".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn validates_endpoints_and_encodes_relative_segments() {
        for invalid in [
            "file:///tmp",
            "http://u:p@host/",
            "https://host/?q",
            "https://host/#f",
        ] {
            assert!(DavEndpoint::new(invalid, "").is_err());
        }
        let endpoint = DavEndpoint::new("https://host/dav%20root", "user").unwrap();
        assert_eq!(endpoint.root().path(), "/dav%20root/");
        for path in ["../a", "a/../b", "/a", "a//b", "a/./b", r"a\b", "C:/a"] {
            assert!(endpoint.url_for(path, false).is_err());
        }
        assert_eq!(
            endpoint.url_for("%2e%2e/#", true).unwrap().path(),
            "/dav%20root/%252e%252e/%23/"
        );
        assert_eq!(endpoint.url_for("", true).unwrap(), *endpoint.root());
    }

    #[test]
    fn timeout_profiles_distinguish_deadline_from_idle_read() {
        let secs = Duration::from_secs;
        assert_eq!(
            TimeoutProfile::Metadata.timeouts(),
            (secs(10), Some(secs(20)), None)
        );
        assert_eq!(
            TimeoutProfile::Transfer.timeouts(),
            (secs(30), None, Some(secs(60)))
        );
    }

    async fn fetch(reply: &'static [u8]) -> Response {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/dav", server.local_addr().unwrap())).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            let mut headers = String::new();
            let mut reader = BufReader::new(&socket);
            while !headers.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut headers).unwrap() > 0);
            }
            let headers = headers.to_ascii_lowercase();
            assert!(headers.contains("user-agent: qiwosync/1.0\r\n"));
            assert!(headers.contains("authorization: basic "));
            socket.write_all(reply).unwrap();
        });
        let response = DavTransport::new(TimeoutProfile::Transfer, Some(("user", "pass")))
            .unwrap()
            .request(Method::GET, url)
            .send()
            .await
            .unwrap();
        handle.join().unwrap();
        response
    }

    #[tokio::test]
    async fn redirect_is_returned_without_requesting_location() {
        let response =
            fetch(b"HTTP/1.1 302 Found\r\nLocation: /other\r\nContent-Length: 0\r\n\r\n").await;
        assert_eq!(response.status(), 302);
    }

    #[tokio::test]
    async fn checks_declared_length_and_chunked_body() {
        let known = fetch(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello").await;
        assert!(matches!(
            read_bounded_body(known, 4).await,
            Err(BodyError::TooLarge)
        ));
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhe\r\n3\r\nllo\r\n0\r\n\r\n";
        assert!(matches!(
            read_bounded_body(fetch(chunked).await, 4).await,
            Err(BodyError::TooLarge)
        ));
        assert_eq!(
            read_bounded_body(fetch(chunked).await, 5).await.unwrap(),
            b"hello"
        );
    }
}
