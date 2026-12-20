use crate::browser::Target;
use crate::frame::{read_frame, write_frame};
use crate::native_host::{FROM_EXTENSION, TO_EXTENSION};
use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::UnixStream;

// Tripwire: tab ops answered in <2ms in the Phase 0 spike (Dia 1.59); matches cdp_call_timeout.
const BRIDGE_CALL_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, PartialEq)]
pub enum Selection {
    /// `SURF_BRIDGE` unset: the bridge when a browser is connected, else the CDP port.
    Prefer,
    Cdp,
    Browser(String),
    Auto,
}

pub fn parse_selection(raw: Option<&str>) -> Result<Selection> {
    match raw.map(str::trim) {
        None | Some("") => Ok(Selection::Prefer),
        Some("0" | "false") => Ok(Selection::Cdp),
        Some("1" | "true" | "auto") => Ok(Selection::Auto),
        Some(name)
            if name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') =>
        {
            Ok(Selection::Browser(name.to_string()))
        }
        Some(other) => {
            bail!("SURF_BRIDGE={other:?} is not 0, 1, auto or a browser name like dia or chrome")
        }
    }
}

pub struct Bridge {
    pub browser: String,
    pub socket: PathBuf,
}

/// Finds the live socket for `browser` (or the only live one when `None`) under `home/bridge`.
pub async fn resolve(home: &Path, browser: Option<&str>) -> Result<Bridge> {
    let dir = home.join("bridge");
    let ext_dir = home.join("extension");
    let Some(browser) = browser else {
        return resolve_auto(&dir, &ext_dir).await;
    };
    let socket = dir.join(format!("{browser}.sock"));
    if !socket.exists() {
        bail!(
            "extension bridge for {browser} not connected (no socket at {}): run `surf extension install`, load {} in {browser} (chrome://extensions > Developer mode > Load unpacked), and keep {browser} open",
            socket.display(),
            ext_dir.display()
        );
    }
    if let Err(err) = UnixStream::connect(&socket).await {
        bail!(
            "extension bridge for {browser}: host not running (stale socket) at {} ({err}); is {browser} open with the surf bridge extension enabled?",
            socket.display()
        );
    }
    Ok(Bridge {
        browser: browser.to_string(),
        socket,
    })
}

/// Whether any browser's native host answers under `home/bridge`.
pub async fn any_connected(home: &Path) -> bool {
    !live_sockets(&home.join("bridge")).await.is_empty()
}

async fn live_sockets(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut live = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "sock")
            && let Some(name) = path.file_stem().and_then(|n| n.to_str())
            && UnixStream::connect(&path).await.is_ok()
        {
            live.push((name.to_string(), path));
        }
    }
    live.sort();
    live
}

async fn resolve_auto(dir: &Path, ext_dir: &Path) -> Result<Bridge> {
    let mut live = live_sockets(dir).await;
    match live.len() {
        0 => bail!(
            "no extension bridge connected (no live socket in {}): run `surf extension install`, load {} in your browser (chrome://extensions > Developer mode > Load unpacked), and keep the browser open",
            dir.display(),
            ext_dir.display()
        ),
        1 => {
            let (browser, socket) = live.remove(0);
            Ok(Bridge { browser, socket })
        }
        _ => {
            let names: Vec<&str> = live.iter().map(|(n, _)| n.as_str()).collect();
            bail!(
                "several browsers connected ({}): set SURF_BRIDGE=<name> to pick one",
                names.join(", ")
            )
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TabInfo {
    id: u64,
    url: String,
    title: String,
    active: bool,
}

impl Bridge {
    /// One request on a fresh connection; for tab ops, not CDP traffic (see `CdpClient`).
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        tokio::time::timeout(BRIDGE_CALL_TIMEOUT, self.call_inner(method, params))
            .await
            .map_err(|_| {
                anyhow!(
                    "bridge_call_timeout={}ms exceeded for {method} ({} bridge)",
                    BRIDGE_CALL_TIMEOUT.as_millis(),
                    self.browser
                )
            })?
    }

    async fn call_inner(&self, method: &str, params: Value) -> Result<Value> {
        let mut stream = UnixStream::connect(&self.socket)
            .await
            .with_context(|| format!("failed to connect {}", self.socket.display()))?;
        let request = json!({"id": 1, "method": method, "params": params});
        write_frame(&mut stream, &request, &TO_EXTENSION)
            .await
            .with_context(|| format!("failed to send {method}"))?;
        let reply = read_frame(&mut stream, &FROM_EXTENSION)
            .await?
            .ok_or_else(|| {
                anyhow!(
                    "{} bridge closed the connection during {method}",
                    self.browser
                )
            })?;
        if let Some(err) = reply.get("error") {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            bail!("{method}: {message}");
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn list_tabs(&self) -> Result<Vec<Target>> {
        let tabs: Vec<TabInfo> =
            serde_json::from_value(self.call("surf.tabs.list", json!({})).await?)
                .context("unexpected surf.tabs.list reply")?;
        Ok(tabs.into_iter().map(tab_to_target).collect())
    }
}

pub fn target_from_tab(tab: Value) -> Result<Target> {
    let info: TabInfo = serde_json::from_value(tab).context("unexpected tab in bridge reply")?;
    Ok(tab_to_target(info))
}

fn tab_to_target(tab: TabInfo) -> Target {
    Target {
        id: tab.id.to_string(),
        title: tab.title,
        url: tab.url,
        target_type: "page".into(),
        web_socket_debugger_url: None,
        active: tab.active,
    }
}

pub fn check_extension_version(extension: &str, surf: &str) -> Result<()> {
    if extension.is_empty() {
        bail!(
            "an outdated surf bridge extension is connected (it reports no version): remove it on chrome://extensions, run `surf extension install`, and Load unpacked the folder it prints"
        );
    }
    if extension != surf {
        bail!(
            "extension v{extension} != surf v{surf}: rerun `surf extension install` and click Reload on the surf bridge extension (chrome://extensions)"
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::frame::{FrameLimit, read_frame, write_frame};
    use crate::native_host::tests::make_stale_socket;
    use serde_json::json;
    use tokio::net::UnixListener;

    const ANY: FrameLimit = FrameLimit {
        name: "test",
        bytes: 1 << 20,
    };

    pub(crate) fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("surf-br-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bridge")).unwrap();
        dir
    }

    /// Fake native host: answers each request with `respond(request)`; records requests.
    pub(crate) fn fake_host(
        socket: &Path,
        respond: fn(&Value) -> Value,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<Value>>> {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = UnixListener::bind(socket).unwrap();
        let log = std::sync::Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let log = std::sync::Arc::clone(&log);
                tokio::spawn(async move {
                    while let Ok(Some(req)) = read_frame(&mut s, &ANY).await {
                        log.lock().unwrap().push(req.clone());
                        let mut reply = respond(&req);
                        reply["id"] = req["id"].clone();
                        write_frame(&mut s, &reply, &ANY).await.unwrap();
                    }
                });
            }
        });
        seen
    }

    #[test]
    fn parses_bridge_selection_from_env_value() {
        assert_eq!(parse_selection(None).unwrap(), Selection::Prefer);
        assert_eq!(parse_selection(Some("")).unwrap(), Selection::Prefer);
        assert_eq!(parse_selection(Some("false")).unwrap(), Selection::Cdp);
        assert_eq!(parse_selection(Some("0")).unwrap(), Selection::Cdp);
        assert_eq!(parse_selection(Some("1")).unwrap(), Selection::Auto);
        assert_eq!(parse_selection(Some("auto")).unwrap(), Selection::Auto);
        assert_eq!(
            parse_selection(Some("dia")).unwrap(),
            Selection::Browser("dia".into())
        );
        let err = parse_selection(Some("../x")).unwrap_err();
        assert!(format!("{err}").contains("SURF_BRIDGE"), "{err}");
    }

    #[tokio::test]
    async fn missing_socket_says_how_to_install_and_load_the_extension() {
        let home = temp_home("missing");
        let err = resolve(&home, Some("dia")).await.err().unwrap();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("extension bridge for dia not connected"),
            "{msg}"
        );
        assert!(msg.contains("surf extension install"), "{msg}");
        assert!(
            msg.contains(&home.join("bridge/dia.sock").display().to_string()),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn stale_socket_says_host_not_running() {
        let home = temp_home("stale");
        make_stale_socket(&home.join("bridge/dia.sock")).await;
        let err = resolve(&home, Some("dia")).await.err().unwrap();
        assert!(
            format!("{err:#}").contains("host not running (stale socket)"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn auto_picks_the_only_live_browser_and_refuses_to_guess_between_two() {
        let home = temp_home("auto");
        assert!(!any_connected(&home).await);
        let err = resolve(&home, None).await.err().unwrap();
        assert!(
            format!("{err:#}").contains("no extension bridge connected"),
            "{err:#}"
        );

        fake_host(&home.join("bridge/dia.sock"), |_| json!({"result": {}}));
        make_stale_socket(&home.join("bridge/old.sock")).await;
        assert_eq!(resolve(&home, None).await.unwrap().browser, "dia");

        assert!(any_connected(&home).await);

        fake_host(&home.join("bridge/chrome.sock"), |_| json!({"result": {}}));
        let err = resolve(&home, None).await.err().unwrap();
        let msg = format!("{err:#}");
        assert!(msg.contains("chrome, dia"), "{msg}");
        assert!(msg.contains("SURF_BRIDGE=<name>"), "{msg}");
    }

    #[tokio::test]
    async fn call_returns_result_and_surfaces_extension_errors() {
        let home = temp_home("call");
        fake_host(&home.join("bridge/dia.sock"), |req| {
            match req["method"].as_str() {
                Some("surf.hello") => json!({"result": {"version": "9.9.9"}}),
                _ => json!({"error": {"message": "No tab with id: 5."}}),
            }
        });
        let bridge = resolve(&home, Some("dia")).await.unwrap();
        assert_eq!(
            bridge.call("surf.hello", json!({})).await.unwrap(),
            json!({"version": "9.9.9"})
        );
        let err = bridge
            .call("surf.tabs.close", json!({"tabId": 5}))
            .await
            .unwrap_err();
        assert!(
            format!("{err}").contains("surf.tabs.close: No tab with id: 5."),
            "{err}"
        );
    }

    #[tokio::test]
    async fn lists_tabs_as_targets_with_the_focused_tab_marked_active() {
        let home = temp_home("tabs");
        fake_host(&home.join("bridge/dia.sock"), |_| {
            json!({"result": [
                {"id": 11, "windowId": 1, "index": 0, "url": "https://a.test/", "title": "A", "active": false},
                {"id": 12, "windowId": 1, "index": 1, "url": "https://b.test/", "title": "B", "active": true}
            ]})
        });
        let tabs = resolve(&home, Some("dia"))
            .await
            .unwrap()
            .list_tabs()
            .await
            .unwrap();
        assert_eq!(tabs.len(), 2);
        assert_eq!((tabs[1].id.as_str(), tabs[1].active), ("12", true));
        assert_eq!(tabs[0].url, "https://a.test/");
        assert!(tabs[0].web_socket_debugger_url.is_none());
    }

    #[test]
    fn missing_version_points_at_an_outdated_extension() {
        let err = check_extension_version("", "0.3.0").unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("outdated surf bridge extension"), "{msg}");
        assert!(msg.contains("Load unpacked"), "{msg}");
    }

    #[test]
    fn version_mismatch_says_to_reinstall_and_reload() {
        check_extension_version("0.3.0", "0.3.0").unwrap();
        let err = check_extension_version("0.2.0", "0.3.0").unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("extension v0.2.0 != surf v0.3.0"), "{msg}");
        assert!(msg.contains("surf extension install"), "{msg}");
        assert!(msg.contains("Reload"), "{msg}");
    }
}
