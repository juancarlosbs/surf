use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;

// Receipts (2026-11-27, M-series mac, headless Chrome): loopback discovery round trip <6ms.
// Limits sit >100x past it as tripwires.
const CDP_HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const CDP_HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
// Receipts: cold boot to first /json/version 867ms on an M-series mac; 0.56s to 26.2s on fresh
// GitHub ubuntu runners (cold disk, 16 samples, PR #36). ~2.3x the worst healthy boot.
const BROWSER_BOOT_TIMEOUT: Duration = Duration::from_secs(60);
// Receipt (2026-11-28, M-series mac, headless Chrome 158): Browser.close to port released 62-66ms.
const BROWSER_CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub id: String,
    pub title: String,
    pub url: String,
    #[serde(rename = "type")]
    pub target_type: String,
    pub web_socket_debugger_url: Option<String>,
    /// Focused tab of the focused window; only the extension bridge reports it.
    #[serde(default)]
    pub active: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BrowserVersion {
    #[serde(rename = "Browser")]
    pub browser: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub web_socket_debugger_url: Option<String>,
}

/// Closes the browser on `port` only if its browser process is `pid` (one surf launched).
pub async fn close_browser_if_launched(port: u16, pid: u32) -> Result<bool> {
    let Ok(ver) = get_version(port).await else {
        return Ok(false);
    };
    let ws_url = ver.web_socket_debugger_url.ok_or_else(|| {
        anyhow!("CDP /json/version on 127.0.0.1:{port} has no webSocketDebuggerUrl")
    })?;
    let client = crate::cdp::CdpClient::connect(&ws_url).await?;
    let info = client
        .call("SystemInfo.getProcessInfo", serde_json::json!({}))
        .await?;
    let browser_pid = info
        .get("processInfo")
        .and_then(|v| v.as_array())
        .and_then(|procs| {
            procs
                .iter()
                .find(|p| p.get("type").and_then(|t| t.as_str()) == Some("browser"))
        })
        .and_then(|p| p.get("id"))
        .and_then(|v| v.as_u64());
    if browser_pid != Some(pid as u64) {
        return Ok(false);
    }
    let _ = client.call("Browser.close", serde_json::json!({})).await;
    drop(client);

    let start = Instant::now();
    while start.elapsed() < BROWSER_CLOSE_TIMEOUT {
        if let Err(e) = get_version(port).await
            && io_error_kind(&e) == Some(std::io::ErrorKind::ConnectionRefused)
        {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!(
        "browser_close_timeout={}ms: browser (pid {pid}) still holds 127.0.0.1:{port} after Browser.close",
        BROWSER_CLOSE_TIMEOUT.as_millis()
    )
}

pub fn surf_home_dir() -> Result<PathBuf> {
    if let Ok(custom) = std::env::var("SURF_HOME") {
        return Ok(PathBuf::from(custom));
    }
    let home = std::env::var("HOME").context("HOME env var not set")?;
    Ok(PathBuf::from(home).join(".surf"))
}

pub fn find_browser_binary() -> Result<PathBuf> {
    if let Ok(custom) = std::env::var("SURF_BROWSER") {
        let p = PathBuf::from(&custom);
        if p.exists() {
            return Ok(p);
        }
        bail!("SURF_BROWSER={custom} does not exist");
    }

    let candidates: &[&str] = if cfg!(target_os = "macos") {
        &[
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Arc.app/Contents/MacOS/Arc",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Dia.app/Contents/MacOS/Dia",
        ]
    } else {
        &[
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/brave-browser",
            "/usr/bin/brave",
            "/usr/bin/microsoft-edge-stable",
            "/usr/bin/microsoft-edge",
            "/usr/bin/vivaldi-stable",
            "/snap/bin/chromium",
        ]
    };

    for path in candidates {
        let p = PathBuf::from(path);
        if p.exists() {
            return Ok(p);
        }
    }

    bail!(
        "No Chromium browser found. Checked {:?}. Set SURF_BROWSER=/path/to/chrome.",
        candidates
    )
}

pub async fn http_request(port: u16, method: &str, path: &str) -> Result<(u16, String)> {
    let addr = format!("127.0.0.1:{port}");
    let mut stream = tokio::time::timeout(CDP_HTTP_CONNECT_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "cdp_http_connect_timeout={}ms exceeded on {addr}",
                    CDP_HTTP_CONNECT_TIMEOUT.as_millis()
                ),
            )
        })?
        .with_context(|| format!("failed to connect to CDP at {addr}"))?;

    let req =
        format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await?;

    let raw = tokio::time::timeout(CDP_HTTP_READ_TIMEOUT, read_http_response(&mut stream))
        .await
        .map_err(|_| {
            anyhow!(
                "cdp_http_read_timeout={}ms exceeded for {method} {path}",
                CDP_HTTP_READ_TIMEOUT.as_millis()
            )
        })??;

    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from CDP"))?;

    let status_line = head.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let is_chunked = head.lines().any(|l| {
        l.to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
    });

    let decoded = if is_chunked {
        decode_chunked(body)
    } else {
        body.to_string()
    };

    Ok((status, decoded))
}

async fn read_http_response(stream: &mut TcpStream) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;

    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);

        if header_end.is_none()
            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let end = pos + 4;
            header_end = Some(end);
            let head = String::from_utf8_lossy(&buf[..pos]);
            for line in head.lines() {
                let lower = line.to_ascii_lowercase();
                if let Some(val) = lower.strip_prefix("content-length:") {
                    content_length = val.trim().parse().ok();
                } else if lower.contains("transfer-encoding: chunked") {
                    is_chunked = true;
                }
            }
        }

        if let Some(end) = header_end {
            if let Some(len) = content_length {
                if buf.len() >= end + len {
                    buf.truncate(end + len);
                    break;
                }
            } else if is_chunked && buf[end..].windows(5).any(|w| w == b"0\r\n\r\n") {
                break;
            }
        }
    }

    Ok(buf)
}

fn decode_chunked(input: &str) -> String {
    let mut out = String::new();
    let mut rest = input;
    while let Some((size_hex, after)) = rest.split_once("\r\n") {
        let size_str = size_hex.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_str, 16) else {
            break;
        };
        if size == 0 || after.len() < size {
            break;
        }
        out.push_str(&after[..size]);
        rest = after[size..].strip_prefix("\r\n").unwrap_or(&after[size..]);
    }
    out
}

pub async fn get_version(port: u16) -> Result<BrowserVersion> {
    let (status, body) = http_request(port, "GET", "/json/version").await?;
    if status != 200 {
        bail!("CDP /json/version returned HTTP {status}: {body}");
    }
    serde_json::from_str(&body).context("failed to parse /json/version JSON")
}

pub async fn list_page_targets(port: u16) -> Result<Vec<Target>> {
    let (status, body) = http_request(port, "GET", "/json/list").await?;
    if status != 200 {
        bail!("CDP /json/list returned HTTP {status}: {body}");
    }
    let targets: Vec<Target> = serde_json::from_str(&body).context("failed to parse /json/list")?;
    Ok(targets
        .into_iter()
        .filter(|t| t.target_type == "page" && t.web_socket_debugger_url.is_some())
        .collect())
}

pub async fn open_new_tab(port: u16, url: Option<&str>) -> Result<Target> {
    let path = match url {
        Some(u) if !u.is_empty() => format!("/json/new?{}", percent_encode_url(u)),
        _ => "/json/new".to_string(),
    };
    let (status, body) = http_request(port, "PUT", &path).await?;
    let (status, body) = if status == 405 {
        http_request(port, "GET", &path).await?
    } else {
        (status, body)
    };
    if status != 200 {
        bail!("CDP {path} returned HTTP {status}: {body}");
    }
    serde_json::from_str(&body).context("failed to parse new tab JSON")
}

pub async fn close_tab(port: u16, target_id: &str) -> Result<()> {
    let (status, body) = http_request(port, "GET", &format!("/json/close/{target_id}")).await?;
    if status != 200 {
        bail!("CDP /json/close/{target_id} returned HTTP {status}: {body}");
    }
    Ok(())
}

pub async fn activate_tab(port: u16, target_id: &str) -> Result<()> {
    let (status, body) = http_request(port, "GET", &format!("/json/activate/{target_id}")).await?;
    if status != 200 {
        bail!("CDP /json/activate/{target_id} returned HTTP {status}: {body}");
    }
    Ok(())
}

fn percent_encode_url(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'~' | b':' | b'/' | b'?' | b'&' | b'=' | b'#' | b'%'
            )
        {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn io_error_kind(err: &anyhow::Error) -> Option<std::io::ErrorKind> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        .map(std::io::Error::kind)
}

fn probe_failure_blocks_launch(port: u16, err: anyhow::Error) -> Option<anyhow::Error> {
    match io_error_kind(&err) {
        Some(std::io::ErrorKind::ConnectionRefused) => None,
        Some(std::io::ErrorKind::TimedOut) => Some(err.context(format!(
            "127.0.0.1:{port} did not accept a connection (port filtered or browser hung); refusing to launch another browser"
        ))),
        _ => Some(err.context(format!(
            "127.0.0.1:{port} accepts connections but is not a usable CDP endpoint; refusing to launch another browser on an occupied port"
        ))),
    }
}

pub struct LaunchPolicy<'a> {
    pub headless: bool,
    pub attach_only: bool,
    pub profile_dir: &'a Path,
    pub log_path: &'a Path,
}

pub fn log_tail(label: &str, path: &Path) -> String {
    const TAIL_BYTES: usize = 2000;
    let log = std::fs::read_to_string(path).unwrap_or_default();
    let log = log.trim();
    if log.is_empty() {
        return format!("{label} log {} is empty", path.display());
    }
    let start = log.floor_char_boundary(log.len().saturating_sub(TAIL_BYTES));
    format!("{label} log {}:\n{}", path.display(), &log[start..])
}

/// Returns the pid of the browser it launched, or `None` when one was already listening.
pub async fn ensure_browser(port: u16, policy: &LaunchPolicy<'_>) -> Result<Option<u32>> {
    match get_version(port).await {
        Ok(_) => return Ok(None),
        Err(e) => {
            if let Some(blocked) = probe_failure_blocks_launch(port, e) {
                return Err(blocked);
            }
        }
    }

    if policy.attach_only {
        bail!(
            "no CDP browser listening on 127.0.0.1:{port} (attach-only mode via --attach/SURF_ATTACH_ONLY; start your browser with --remote-debugging-port={port}; setup: https://github.com/juancarlosbs/surf#use-your-logged-in-browser)"
        );
    }

    let bin = find_browser_binary()?;
    let profile_dir = policy.profile_dir;
    std::fs::create_dir_all(profile_dir)
        .with_context(|| format!("failed to create profile dir {}", profile_dir.display()))?;

    let log = std::fs::File::create(policy.log_path)
        .with_context(|| format!("failed to create browser log {}", policy.log_path.display()))?;

    let mut cmd = Command::new(&bin);
    cmd.arg(format!("--remote-debugging-port={port}"))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-timer-throttling")
        .arg("--disable-renderer-backgrounding")
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);

    if policy.headless {
        cmd.arg("--headless=new");
    }
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to launch browser {}", bin.display()))?;
    let pid = child.id();

    let start = Instant::now();
    let mut last_err = None;
    while start.elapsed() < BROWSER_BOOT_TIMEOUT {
        match get_version(port).await {
            Ok(_) => return Ok(pid),
            Err(e) => last_err = Some(e),
        }
        if let Ok(Some(status)) = child.try_wait() {
            bail!(
                "browser exited ({status}) before CDP came up on 127.0.0.1:{port} (binary: {}). If that browser is already running with this profile, the launch may have been handed to it. {}",
                bin.display(),
                log_tail("browser", policy.log_path)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let last_err = last_err.map_or_else(|| "none".into(), |e| format!("{e:#}"));
    bail!(
        "browser_boot_timeout={}ms exceeded waiting for CDP on 127.0.0.1:{port} (binary: {}; last error: {last_err}). Set SURF_BROWSER=/path/to/browser to launch another binary, or start your browser with --remote-debugging-port={port} and pass --attach",
        BROWSER_BOOT_TIMEOUT.as_millis(),
        bin.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_timeout_is_not_reported_as_occupied_port() {
        let timeout = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "cdp_http_connect_timeout=2000ms exceeded",
        ))
        .context("failed to connect to CDP");
        let msg = format!("{:#}", probe_failure_blocks_launch(9222, timeout).unwrap());
        assert!(msg.contains("did not accept a connection"), "{msg}");
        assert!(!msg.contains("accepts connections"), "{msg}");

        let refused =
            anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert!(probe_failure_blocks_launch(9222, refused).is_none());
    }

    #[tokio::test]
    async fn attach_only_fails_fast_without_launching() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let dir = std::env::temp_dir();
        let policy = LaunchPolicy {
            headless: true,
            attach_only: true,
            profile_dir: &dir,
            log_path: &dir.join("surf-test-browser.log"),
        };
        let err = ensure_browser(port, &policy).await.unwrap_err().to_string();
        assert!(
            err.contains(&format!("no CDP browser listening on 127.0.0.1:{port}")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn occupied_non_cdp_port_is_not_treated_as_free() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let _ = sock
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        });
        let dir = std::env::temp_dir();
        let policy = LaunchPolicy {
            headless: true,
            attach_only: false,
            profile_dir: &dir,
            log_path: &dir.join("surf-test-browser.log"),
        };
        let err = format!("{:#}", ensure_browser(port, &policy).await.unwrap_err());
        assert!(err.contains("refusing to launch another browser"), "{err}");
        assert!(err.contains("HTTP 404"), "{err}");
    }
}
