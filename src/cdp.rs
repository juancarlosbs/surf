use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

pub struct CdpClient {
    tx: mpsc::UnboundedSender<Value>,
    pending: PendingMap,
    next_id: AtomicU64,
    timeout: Duration,
    alive: Arc<AtomicBool>,
    /// Set when CDP runs through the extension bridge, which routes each call by tab.
    bridge_tab: Option<u64>,
}

fn call_timeout() -> Duration {
    let ms = std::env::var("SURF_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15_000);
    Duration::from_millis(ms)
}

async fn dispatch_reply(pending: &PendingMap, val: Value) {
    let Some(id) = val.get("id").and_then(Value::as_u64) else {
        return;
    };
    let Some(waiter) = pending.lock().await.remove(&id) else {
        return;
    };
    let _ = match val.get("error") {
        Some(err) => waiter.send(Err(anyhow!("CDP error: {err}"))),
        None => waiter.send(Ok(val.get("result").cloned().unwrap_or(Value::Null))),
    };
}

async fn fail_pending(pending: &PendingMap, alive: &AtomicBool, why: &str) {
    alive.store(false, Ordering::Relaxed);
    for (_, waiter) in pending.lock().await.drain() {
        let _ = waiter.send(Err(anyhow!("{why}")));
    }
}

impl CdpClient {
    fn new(
        tx: mpsc::UnboundedSender<Value>,
        pending: PendingMap,
        alive: Arc<AtomicBool>,
        bridge_tab: Option<u64>,
    ) -> Self {
        Self {
            tx,
            pending,
            next_id: AtomicU64::new(1),
            timeout: call_timeout(),
            alive,
            bridge_tab,
        }
    }

    pub async fn connect(ws_url: &str) -> Result<Self> {
        let (ws_stream, _) = tokio::time::timeout(
            Duration::from_secs(5),
            tokio_tungstenite::connect_async(ws_url),
        )
        .await
        .map_err(|_| anyhow!("cdp_ws_connect_timeout=5000ms for {ws_url}"))?
        .with_context(|| format!("failed to connect CDP WebSocket at {ws_url}"))?;

        let (mut sink, mut stream) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));

        let alive_writer = Arc::clone(&alive);
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if sink
                    .send(Message::Text(msg.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            alive_writer.store(false, Ordering::Relaxed);
        });

        let pending_reader = Arc::clone(&pending);
        let alive_reader = Arc::clone(&alive);
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                if let Message::Text(text) = msg
                    && let Ok(val) = serde_json::from_str::<Value>(&text)
                {
                    dispatch_reply(&pending_reader, val).await;
                }
            }
            fail_pending(&pending_reader, &alive_reader, "CDP WebSocket closed").await;
        });

        Ok(Self::new(tx, pending, alive, None))
    }

    /// CDP for one tab through the extension bridge socket (see `native_host`).
    pub async fn connect_bridge(socket: &std::path::Path, tab_id: u64) -> Result<Self> {
        use crate::frame::{read_frame, write_frame};
        use crate::native_host::{FROM_EXTENSION, TO_EXTENSION};

        let stream = tokio::net::UnixStream::connect(socket)
            .await
            .with_context(|| format!("failed to connect bridge socket {}", socket.display()))?;
        let (mut rd, mut wr) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));

        let pending_writer = Arc::clone(&pending);
        let alive_writer = Arc::clone(&alive);
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if let Err(err) = write_frame(&mut wr, &msg, &TO_EXTENSION).await {
                    let id = msg.get("id").and_then(Value::as_u64);
                    let waiter = match id {
                        Some(id) => pending_writer.lock().await.remove(&id),
                        None => None,
                    };
                    if let Some(waiter) = waiter {
                        let _ = waiter.send(Err(err));
                        continue;
                    }
                    break;
                }
            }
            alive_writer.store(false, Ordering::Relaxed);
        });

        let pending_reader = Arc::clone(&pending);
        let alive_reader = Arc::clone(&alive);
        tokio::spawn(async move {
            while let Ok(Some(val)) = read_frame(&mut rd, &FROM_EXTENSION).await {
                dispatch_reply(&pending_reader, val).await;
            }
            fail_pending(
                &pending_reader,
                &alive_reader,
                "extension bridge socket closed",
            )
            .await;
        });

        Ok(Self::new(tx, pending, alive, Some(tab_id)))
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let result = self.call_raw(method, params).await;
        match (result, self.bridge_tab) {
            (Err(err), Some(tab)) if is_blocked_page_error(&err) => Err(err.context(format!(
                "cannot debug tab {tab}: browsers block extensions on internal pages (chrome://, new tab, web store); navigate it with `surf open <url>`"
            ))),
            (result, _) => result,
        }
    }

    async fn call_raw(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        self.pending.lock().await.insert(id, resp_tx);

        let mut payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(tab) = self.bridge_tab {
            payload["tabId"] = json!(tab);
        }

        if self.tx.send(payload).is_err() {
            self.pending.lock().await.remove(&id);
            bail!("CDP connection closed before sending {method}");
        }

        match tokio::time::timeout(self.timeout, resp_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => bail!("CDP channel dropped while awaiting {method}"),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                bail!(
                    "cdp_call_timeout={}ms exceeded for {method}",
                    self.timeout.as_millis()
                )
            }
        }
    }

    pub async fn eval_value(&self, expression: &str) -> Result<Value> {
        let res = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            let desc = exc
                .pointer("/exception/description")
                .or_else(|| exc.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("JS exception");
            bail!("JS error: {desc}");
        }

        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    pub async fn navigate(&self, url: &str) -> Result<()> {
        let res = self.call("Page.navigate", json!({ "url": url })).await?;
        if let Some(err) = res.get("errorText").and_then(|v| v.as_str()) {
            bail!("Navigation failed for {url}: {err}");
        }
        self.wait_ready(10_000).await?;
        Ok(())
    }

    pub async fn wait_ready(&self, timeout_ms: u64) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Value::String(state)) = self.eval_value("document.readyState").await
                && (state == "complete" || state == "interactive")
            {
                tokio::time::sleep(Duration::from_millis(80)).await;
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    pub async fn click_point(&self, x: f64, y: f64) -> Result<()> {
        self.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": x, "y": y }),
        )
        .await?;
        self.call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1
            }),
        )
        .await?;
        self.call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn insert_text(&self, text: &str) -> Result<()> {
        self.call("Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    pub async fn dispatch_key(&self, key: &str) -> Result<()> {
        let (key_name, code, vk) = map_key(key);
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": key_name,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
            }),
        )
        .await?;
        if key_name == "Enter" {
            self.call(
                "Input.dispatchKeyEvent",
                json!({ "type": "char", "text": "\r" }),
            )
            .await?;
        }
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key_name,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn screenshot_png_base64(&self) -> Result<String> {
        let res = self
            .call("Page.captureScreenshot", json!({ "format": "png" }))
            .await?;
        res.get("data")
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .ok_or_else(|| anyhow!("CDP captureScreenshot returned no data"))
    }
}

pub fn is_blocked_page_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("Cannot access") || msg.contains("Cannot attach")
}

fn map_key(input: &str) -> (&str, &str, u32) {
    match input.to_ascii_lowercase().as_str() {
        "enter" | "return" => ("Enter", "Enter", 13),
        "tab" => ("Tab", "Tab", 9),
        "escape" | "esc" => ("Escape", "Escape", 27),
        "backspace" => ("Backspace", "Backspace", 8),
        "delete" => ("Delete", "Delete", 46),
        "space" => (" ", "Space", 32),
        "arrowup" | "up" => ("ArrowUp", "ArrowUp", 38),
        "arrowdown" | "down" => ("ArrowDown", "ArrowDown", 40),
        "arrowleft" | "left" => ("ArrowLeft", "ArrowLeft", 37),
        "arrowright" | "right" => ("ArrowRight", "ArrowRight", 39),
        "home" => ("Home", "Home", 36),
        "end" => ("End", "End", 35),
        "pageup" => ("PageUp", "PageUp", 33),
        "pagedown" => ("PageDown", "PageDown", 34),
        _ => (input, input, 0),
    }
}

#[cfg(test)]
mod bridge_tests {
    use super::*;
    use crate::bridge::tests::{fake_host, temp_home};

    #[tokio::test]
    async fn bridge_client_tags_every_call_with_its_tab() {
        let home = temp_home("cdp-tag");
        let sock = home.join("bridge/dia.sock");
        let seen = fake_host(
            &sock,
            |req| json!({"result": {"result": {"value": req["tabId"]}}}),
        );
        let client = CdpClient::connect_bridge(&sock, 7).await.unwrap();
        assert_eq!(client.eval_value("1").await.unwrap(), json!(7));
        assert_eq!(client.eval_value("2").await.unwrap(), json!(7));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["method"], "Runtime.evaluate");
        assert_eq!(seen[1]["params"]["expression"], "2");
    }

    #[tokio::test]
    async fn bridge_client_explains_tabs_the_browser_will_not_let_it_debug() {
        let home = temp_home("cdp-internal");
        let sock = home.join("bridge/dia.sock");
        fake_host(
            &sock,
            |_| json!({"error": {"message": "Cannot access a chrome:// URL"}}),
        );
        let client = CdpClient::connect_bridge(&sock, 7).await.unwrap();
        let err = client.eval_value("1").await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("cannot debug tab 7"), "{msg}");
        assert!(msg.contains("Cannot access a chrome:// URL"), "{msg}");
        assert!(msg.contains("surf open"), "{msg}");
    }
}
