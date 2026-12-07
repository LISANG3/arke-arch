//! HTTPS client (update checks & downloads) and WebDAV HTTP [`Transport`] on Linux via `ureq`
//! (`rustls` + system certificate verifier + environment/explicit proxy).

use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::OnceLock;
use std::time::Duration;

use arke_remote::dav::{Body, Progress, Request, Transport};
use arke_remote::{RemoteError, RemoteResult};

use crate::http::HttpError;

/// Builds a `ureq::Agent` honoring system TLS roots, environment proxies, and an optional
/// explicit proxy (`host:port` or URL).
fn build_agent(user_agent: &str, proxy: Option<&str>) -> Result<ureq::Agent, HttpError> {
    let mut cfg = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(Duration::from_secs(120)))
        .http_status_as_error(false)
        .user_agent(user_agent);

    if let Some(p) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
        let proxy_url = if p.contains("://") {
            p.to_owned()
        } else {
            format!("http://{p}")
        };
        let parsed = ureq::Proxy::new(&proxy_url)
            .map_err(|e| HttpError::System(format!("invalid proxy {proxy_url}: {e}")))?;
        cfg = cfg.proxy(Some(parsed));
    }

    Ok(cfg.build().into())
}

fn check_https(url: &str) -> Result<(), HttpError> {
    if !url.starts_with("https://") {
        return Err(HttpError::NotHttps {
            url: url.to_owned(),
        });
    }
    let parsed = url::Url::parse(url).map_err(|_| HttpError::BadUrl {
        url: url.to_owned(),
    })?;
    if parsed.host_str().is_none() {
        return Err(HttpError::BadUrl {
            url: url.to_owned(),
        });
    }
    Ok(())
}

/// HTTPS GET returning response body as UTF-8 text.
pub fn get_text(user_agent: &str, url: &str, headers: &[&str]) -> Result<String, HttpError> {
    get_text_via(user_agent, url, headers, None)
}

/// HTTPS GET through optional `proxy`, returning UTF-8 text.
pub fn get_text_via(
    user_agent: &str,
    url: &str,
    headers: &[&str],
    proxy: Option<&str>,
) -> Result<String, HttpError> {
    check_https(url)?;
    let agent = build_agent(user_agent, proxy)?;
    let mut req = agent.get(url);
    for h in headers {
        if let Some((k, v)) = h.split_once(':') {
            req = req.header(k.trim(), v.trim());
        }
    }
    let mut resp = req
        .call()
        .map_err(|e| HttpError::System(e.to_string()))?;
    let status = u32::from(resp.status().as_u16());
    if status != 200 {
        return Err(HttpError::Status(status));
    }
    let bytes = resp
        .body_mut()
        .read_to_vec()
        .map_err(|e| HttpError::System(e.to_string()))?;
    Ok(String::from_utf8(bytes)?)
}

/// Resumable HTTPS GET writing directly to `file` with byte progress and cancellation.
pub fn get_resumed_via(
    user_agent: &str,
    url: &str,
    file: &mut std::fs::File,
    progress: &mut dyn FnMut(u64, Option<u64>) -> bool,
    proxy: Option<&str>,
) -> Result<(), HttpError> {
    check_https(url)?;
    let existing = file.metadata().map_err(HttpError::Write)?.len();
    let agent = build_agent(user_agent, proxy)?;
    let mut req = agent.get(url);
    if existing > 0 {
        req = req.header("Range", &format!("bytes={existing}-"));
    }
    let mut resp = req
        .call()
        .map_err(|e| HttpError::System(e.to_string()))?;
    let status = u32::from(resp.status().as_u16());

    let (mut done, total) = match status {
        206 => {
            file.seek(SeekFrom::End(0)).map_err(HttpError::Write)?;
            let remaining = resp
                .headers()
                .get("Content-Length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            (existing, remaining.map(|r| existing + r))
        }
        200 => {
            file.set_len(0).map_err(HttpError::Write)?;
            file.seek(SeekFrom::Start(0)).map_err(HttpError::Write)?;
            let total = resp
                .headers()
                .get("Content-Length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            (0, total)
        }
        416 if existing > 0 => {
            let _ = progress(existing, Some(existing));
            return Ok(());
        }
        other => return Err(HttpError::Status(other)),
    };

    if !progress(done, total) {
        return Err(HttpError::Stopped);
    }

    let mut reader = resp.body_mut().as_reader();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| HttpError::System(e.to_string()))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(HttpError::Write)?;
        done += n as u64;
        if !progress(done, total) {
            return Err(HttpError::Stopped);
        }
    }
    file.flush().map_err(HttpError::Write)?;
    Ok(())
}

/// WebDAV HTTP transport implemented with `ureq` (supports `PROPFIND`, `MKCOL`, `MOVE`,
/// `DELETE`, `GET`, `PUT`). The `ureq::Agent` and TLS verifier initialize lazily on first request.
pub struct LinuxDavTransport {
    user_agent: String,
    agent: OnceLock<ureq::Agent>,
}

impl LinuxDavTransport {
    /// Creates a new WebDAV transport using system TLS roots and environment proxies.
    #[must_use]
    pub fn new(user_agent: &str) -> Self {
        Self {
            user_agent: user_agent.to_owned(),
            agent: OnceLock::new(),
        }
    }

    fn agent(&self) -> &ureq::Agent {
        self.agent.get_or_init(|| {
            ureq::Agent::config_builder()
                .timeout_connect(Some(Duration::from_secs(15)))
                .http_status_as_error(false)
                .user_agent(&self.user_agent)
                .build()
                .into()
        })
    }
}

impl Transport for LinuxDavTransport {
    fn send(
        &self,
        request: Request<'_>,
        out: &mut dyn Write,
        progress: Progress<'_>,
    ) -> RemoteResult<u16> {
        let method = ureq::http::Method::from_bytes(request.method.as_bytes())
            .map_err(|e| RemoteError::Local(std::io::Error::other(e.to_string())))?;
        let mut builder = ureq::http::Request::builder()
            .method(method)
            .uri(&request.url);
        for (k, v) in &request.headers {
            builder = builder.header(*k, v.as_str());
        }

        let agent = self.agent();
        let mut resp = match request.body {
            Body::Empty => {
                let req = builder
                    .body(())
                    .map_err(|e| RemoteError::Local(std::io::Error::other(e.to_string())))?;
                agent.run(req).map_err(map_ureq_err)?
            }
            Body::Bytes(bytes) => {
                let req = builder
                    .body(bytes)
                    .map_err(|e| RemoteError::Local(std::io::Error::other(e.to_string())))?;
                agent.run(req).map_err(map_ureq_err)?
            }
            Body::Stream { reader, len } => {
                let mut tracking = ProgressReader {
                    inner: reader,
                    sent: 0,
                    progress,
                    cancelled: false,
                };
                builder = builder.header("Content-Length", len.to_string());
                let req = builder
                    .body(ureq::SendBody::from_reader(&mut tracking))
                    .map_err(|e| RemoteError::Local(std::io::Error::other(e.to_string())))?;
                let res = agent.run(req);
                if tracking.cancelled {
                    return Err(RemoteError::Cancelled);
                }
                res.map_err(map_ureq_err)?
            }
        };

        let status = resp.status().as_u16();
        let mut reader = resp.body_mut().as_reader();
        let mut buf = vec![0u8; 64 * 1024];
        let mut received = 0u64;
        loop {
            let n = reader.read(&mut buf).map_err(RemoteError::Local)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).map_err(RemoteError::Local)?;
            received += n as u64;
            if !progress(received) {
                return Err(RemoteError::Cancelled);
            }
        }
        Ok(status)
    }
}

struct ProgressReader<'a> {
    inner: &'a mut dyn Read,
    sent: u64,
    progress: Progress<'a>,
    cancelled: bool,
}

impl Read for ProgressReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.sent += n as u64;
            if !(self.progress)(self.sent) {
                self.cancelled = true;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cancelled",
                ));
            }
        }
        Ok(n)
    }
}

fn map_ureq_err(err: ureq::Error) -> RemoteError {
    match err {
        ureq::Error::Timeout(_) => RemoteError::Timeout,
        ureq::Error::Tls(_) => RemoteError::Certificate,
        ureq::Error::HostNotFound => RemoteError::NoSuchHost(String::new()),
        ureq::Error::Io(io_err) => RemoteError::Local(io_err),
        other => RemoteError::Server(other.to_string()),
    }
}
