use crate::frame::{FrameLimit, read_frame, write_frame};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, mpsc};

pub const EXTENSION_ORIGIN: &str = "chrome-extension://elffondciampojbpefpinaphlkglnihl/";

// Receipt: Chrome native messaging docs cap host->extension messages at 1 MiB.
pub const TO_EXTENSION: FrameLimit = FrameLimit {
    name: "bridge_frame_bytes_to_extension",
    bytes: 1024 * 1024,
};
// Receipt: Chrome caps extension->host messages at 64 MiB.
pub const FROM_EXTENSION: FrameLimit = FrameLimit {
    name: "bridge_frame_bytes_from_extension",
    bytes: 64 * 1024 * 1024,
};

// Receipt: sizeof(sockaddr_un.sun_path) in sys/un.h, including the trailing NUL.
#[cfg(target_os = "macos")]
const SUN_PATH_BYTES: usize = 104;
#[cfg(not(target_os = "macos"))]
const SUN_PATH_BYTES: usize = 108;

/// Entry point when the browser spawns `surf native-host <origin>`. Failures go to
/// `SURF_HOME/bridge/<browser>.log` because the browser swallows our stderr.
pub async fn run(home: &Path, origin: Option<&str>) -> Result<()> {
    let browser = browser_name_from_exe(&parent_exe()?);
    let dir = home.join("bridge");
    let result = async {
        check_origin(origin, EXTENSION_ORIGIN)?;
        let socket = dir.join(format!("{browser}.sock"));
        let listener = bind_socket(&socket).await?;
        relay(listener, &socket, tokio::io::stdin(), tokio::io::stdout()).await
    }
    .await;
    if let Err(err) = &result {
        log_failure(&dir.join(format!("{browser}.log")), err);
    }
    result
}

fn parent_exe() -> Result<String> {
    let ppid = std::os::unix::process::parent_id();
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "comm=", "-p", &ppid.to_string()])
        .output()
        .context("failed to run ps to identify the browser that started the native host")?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn log_failure(path: &Path, err: &anyhow::Error) {
    use std::io::Write;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(dir) = path.parent() {
        let _ = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
    {
        let _ = writeln!(file, "{secs} native-host failed: {err:#}");
    }
}

type Routes = Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<Value>>>>;

/// Dia and Chrome both read Chrome's NativeMessagingHosts dir (Phase 0 receipt), so the host
/// names its socket after the browser that spawned it. Known browsers get the same short name on
/// macOS and Linux (`ps -o comm=` gives the executable's file name, cut to 15 bytes on Linux).
pub fn browser_name_from_exe(exe: &str) -> String {
    let base = Path::new(exe.trim())
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("browser")
        .to_lowercase();
    let slug = base
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    match slug.as_str() {
        "google-chrome" | "chrome" => "chrome",
        "chromium" | "chromium-browser" => "chromium",
        "brave" | "brave-browser" => "brave",
        "msedge" | "microsoft-edge" => "edge",
        "vivaldi" | "vivaldi-bin" => "vivaldi",
        _ => return slug,
    }
    .into()
}

pub fn check_origin(origin: Option<&str>, expected: &str) -> Result<()> {
    match origin {
        Some(o) if o == expected => Ok(()),
        Some(o) => bail!("native host called by origin {o:?}, expected {expected}"),
        None => bail!("native host called without an origin argument, expected {expected}"),
    }
}

pub async fn bind_socket(path: &Path) -> Result<UnixListener> {
    let len = path.as_os_str().len();
    if len >= SUN_PATH_BYTES {
        bail!(
            "unix_socket_path_bytes={} exceeded: {} is {len} bytes; set SURF_HOME to a shorter path",
            SUN_PATH_BYTES - 1,
            path.display()
        );
    }
    let dir = path
        .parent()
        .with_context(|| format!("socket path {} has no parent dir", path.display()))?;
    std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    if path.exists() {
        if UnixStream::connect(path).await.is_ok() {
            bail!(
                "another surf native-host already serves {}: a second browser profile with the extension? only the first one is driven",
                path.display()
            );
        }
        std::fs::remove_file(path)
            .with_context(|| format!("failed to remove stale socket {}", path.display()))?;
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("failed to bind {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Relays frames between CLI connections on `listener` and the extension on stdio until the
/// extension disconnects, then removes the socket.
pub async fn relay<R, W>(
    listener: UnixListener,
    socket: &Path,
    from_ext: R,
    to_ext: W,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let routes: Routes = Arc::new(Mutex::new(HashMap::new()));
    let (ext_tx, ext_rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(write_to_extension(to_ext, ext_rx));
    let result = tokio::select! {
        r = route_from_extension(from_ext, Arc::clone(&routes)) => r,
        r = accept_clients(listener, routes, ext_tx) => r,
    };
    writer.abort();
    let _ = std::fs::remove_file(socket);
    result
}

async fn write_to_extension<W: AsyncWrite + Unpin>(
    mut to_ext: W,
    mut rx: mpsc::UnboundedReceiver<Value>,
) {
    while let Some(frame) = rx.recv().await {
        if write_frame(&mut to_ext, &frame, &TO_EXTENSION)
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn route_from_extension<R: AsyncRead + Unpin>(mut from_ext: R, routes: Routes) -> Result<()> {
    while let Some(mut frame) = read_frame(&mut from_ext, &FROM_EXTENSION).await? {
        let conn = frame
            .as_object_mut()
            .and_then(|obj| obj.remove("conn"))
            .and_then(|c| c.as_u64());
        if let Some(c) = conn
            && let Some(tx) = routes.lock().await.get(&c)
        {
            let _ = tx.send(frame);
        }
    }
    Ok(())
}

async fn accept_clients(
    listener: UnixListener,
    routes: Routes,
    ext_tx: mpsc::UnboundedSender<Value>,
) -> Result<()> {
    let mut next_conn: u64 = 1;
    loop {
        let (stream, _) = listener.accept().await?;
        let conn = next_conn;
        next_conn += 1;
        let (reply_tx, reply_rx) = mpsc::unbounded_channel::<Value>();
        routes.lock().await.insert(conn, reply_tx.clone());
        tokio::spawn(serve_client(
            stream,
            conn,
            reply_tx,
            reply_rx,
            ext_tx.clone(),
            Arc::clone(&routes),
        ));
    }
}

struct Rejected {
    id: Value,
    reason: anyhow::Error,
    /// The stream position is unknown after a bad header or body, so the connection must close.
    fatal: bool,
}

async fn next_request<R: AsyncRead + Unpin>(
    rd: &mut R,
    conn: u64,
) -> Result<Option<Value>, Rejected> {
    let frame = read_frame(rd, &TO_EXTENSION)
        .await
        .map_err(|reason| Rejected {
            id: Value::Null,
            reason,
            fatal: true,
        })?;
    let Some(mut frame) = frame else {
        return Ok(None);
    };
    let Some(obj) = frame.as_object_mut() else {
        return Err(Rejected {
            id: Value::Null,
            reason: anyhow::anyhow!("bridge request must be a JSON object"),
            fatal: false,
        });
    };
    obj.insert("conn".into(), Value::from(conn));
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    let bytes = serde_json::to_vec(&frame)
        .map(|b| b.len())
        .unwrap_or(usize::MAX);
    TO_EXTENSION.check(bytes).map_err(|reason| Rejected {
        id,
        reason,
        fatal: false,
    })?;
    Ok(Some(frame))
}

async fn serve_client(
    stream: UnixStream,
    conn: u64,
    reply_tx: mpsc::UnboundedSender<Value>,
    mut replies: mpsc::UnboundedReceiver<Value>,
    ext_tx: mpsc::UnboundedSender<Value>,
    routes: Routes,
) {
    let (mut rd, mut wr) = stream.into_split();
    let writer = tokio::spawn(async move {
        while let Some(frame) = replies.recv().await {
            if write_frame(&mut wr, &frame, &FROM_EXTENSION).await.is_err() {
                break;
            }
        }
    });
    loop {
        match next_request(&mut rd, conn).await {
            Ok(Some(frame)) => {
                if ext_tx.send(frame).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(rejected) => {
                let message = format!("{:#}", rejected.reason);
                let _ = reply_tx.send(json!({"id": rejected.id, "error": {"message": message}}));
                if rejected.fatal {
                    break;
                }
            }
        }
    }
    routes.lock().await.remove(&conn);
    drop(reply_tx);
    let _ = writer.await;
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::frame::{FrameLimit, read_frame, write_frame};
    use serde_json::{Value, json};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use tokio::net::UnixStream;

    const ANY: FrameLimit = FrameLimit {
        name: "test",
        bytes: 1 << 20,
    };

    /// Leaves a socket file nobody listens on. On macOS a process forked by a parallel test can
    /// briefly inherit the listener (no atomic SOCK_CLOEXEC), so wait until it is really dead.
    pub(crate) async fn make_stale_socket(path: &Path) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).unwrap();
        }
        drop(std::os::unix::net::UnixListener::bind(path).unwrap());
        for _ in 0..200 {
            if UnixStream::connect(path).await.is_err() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!(
            "stale socket {} still accepts connections after 2s",
            path.display()
        );
    }

    fn temp_socket(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("surf-nh-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("b.sock")
    }

    const REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    async fn ask(sock: &Path, id: u64) -> Value {
        tokio::time::timeout(REPLY_TIMEOUT, ask_inner(sock, id))
            .await
            .expect("host stopped answering")
    }

    async fn ask_inner(sock: &Path, id: u64) -> Value {
        let mut s = UnixStream::connect(sock).await.unwrap();
        write_frame(
            &mut s,
            &json!({"id": id, "method": "Runtime.evaluate"}),
            &ANY,
        )
        .await
        .unwrap();
        read_frame(&mut s, &ANY).await.unwrap().unwrap()
    }

    /// Fake extension: answers every request with `result = id * 10`, echoing `conn`.
    fn fake_extension() -> (tokio::io::DuplexStream, tokio::io::DuplexStream) {
        let (host_in, mut ext_out) = tokio::io::duplex(1 << 16);
        let (mut ext_in, host_out) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            while let Ok(Some(req)) = read_frame(&mut ext_in, &ANY).await {
                let id = req["id"].as_u64().unwrap();
                let reply = json!({"conn": req["conn"], "id": id, "result": id * 10});
                write_frame(&mut ext_out, &reply, &ANY).await.unwrap();
            }
        });
        (host_in, host_out)
    }

    #[tokio::test]
    async fn routes_each_reply_to_the_cli_connection_that_asked() {
        let sock = temp_socket("route");
        let listener = bind_socket(&sock).await.unwrap();
        let (from_ext, to_ext) = fake_extension();
        let s = sock.clone();
        tokio::spawn(async move { relay(listener, &s, from_ext, to_ext).await });

        let (a, b) = tokio::join!(ask(&sock, 1), ask(&sock, 2));
        assert_eq!(
            (a["id"].clone(), a["result"].clone()),
            (json!(1), json!(10))
        );
        assert_eq!(
            (b["id"].clone(), b["result"].clone()),
            (json!(2), json!(20))
        );
        assert!(a.get("conn").is_none(), "conn is host-internal: {a}");
    }

    #[tokio::test]
    async fn removes_socket_and_returns_when_extension_disconnects() {
        let sock = temp_socket("eof");
        let listener = bind_socket(&sock).await.unwrap();
        let (from_ext, ext_side) = tokio::io::duplex(64);
        let (_unused, to_ext) = tokio::io::duplex(64);
        drop(ext_side);
        relay(listener, &sock, from_ext, to_ext).await.unwrap();
        assert!(!sock.exists());
    }

    #[tokio::test]
    async fn replaces_a_stale_socket_file() {
        let sock = temp_socket("stale");
        make_stale_socket(&sock).await;
        assert!(sock.exists(), "dropped listener leaves the file behind");
        bind_socket(&sock).await.unwrap();
    }

    #[tokio::test]
    async fn refuses_to_start_when_a_live_host_owns_the_socket() {
        let sock = temp_socket("live");
        let _live = bind_socket(&sock).await.unwrap();
        let err = bind_socket(&sock).await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("another surf native-host already serves"),
            "{msg}"
        );
        assert!(msg.contains(&sock.display().to_string()), "{msg}");
    }

    #[tokio::test]
    async fn socket_dir_and_file_are_private_to_the_user() {
        let sock = temp_socket("perms");
        let _l = bind_socket(&sock).await.unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(sock.parent().unwrap()), 0o700);
        assert_eq!(mode(&sock), 0o600);
    }

    #[tokio::test]
    async fn rejects_a_socket_path_longer_than_sun_path() {
        let long = std::env::temp_dir().join("x".repeat(120)).join("b.sock");
        let err = bind_socket(&long).await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unix_socket_path_bytes="), "{msg}");
        assert!(msg.contains(&long.as_os_str().len().to_string()), "{msg}");
    }

    #[test]
    fn names_the_browser_from_its_executable() {
        assert_eq!(
            browser_name_from_exe("/Applications/Dia.app/Contents/MacOS/Dia"),
            "dia"
        );
        assert_eq!(
            browser_name_from_exe("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            "chrome"
        );
        assert_eq!(browser_name_from_exe("/opt/google/chrome/chrome"), "chrome");
        assert_eq!(
            browser_name_from_exe("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
            "brave"
        );
        assert_eq!(browser_name_from_exe("brave"), "brave");
        assert_eq!(browser_name_from_exe("chromium"), "chromium");
        assert_eq!(browser_name_from_exe("msedge"), "edge");
        assert_eq!(browser_name_from_exe("Microsoft Edge"), "edge");
        assert_eq!(browser_name_from_exe("vivaldi-bin"), "vivaldi");
        assert_eq!(browser_name_from_exe("Arc"), "arc");
    }

    async fn start_host(name: &str) -> PathBuf {
        let sock = temp_socket(name);
        let listener = bind_socket(&sock).await.unwrap();
        let (from_ext, to_ext) = fake_extension();
        let s = sock.clone();
        tokio::spawn(async move { relay(listener, &s, from_ext, to_ext).await });
        sock
    }

    async fn send_raw(sock: &Path, body: &[u8], declared_len: u32) -> Value {
        use tokio::io::AsyncWriteExt;
        let mut s = UnixStream::connect(sock).await.unwrap();
        s.write_all(&declared_len.to_le_bytes()).await.unwrap();
        s.write_all(body).await.unwrap();
        tokio::time::timeout(REPLY_TIMEOUT, read_frame(&mut s, &ANY))
            .await
            .expect("no reply within timeout")
            .unwrap()
            .expect("error reply, not bare EOF")
    }

    #[tokio::test]
    async fn oversize_cli_frame_gets_the_budget_error_and_host_keeps_serving() {
        let sock = start_host("oversize").await;
        let reply = send_raw(&sock, b"", TO_EXTENSION.bytes as u32 + 1).await;
        let msg = reply["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            msg.contains("bridge_frame_bytes_to_extension=1048576"),
            "{reply}"
        );
        assert_eq!(ask(&sock, 3).await["result"], json!(30));
    }

    #[tokio::test]
    async fn frame_pushed_over_the_limit_by_conn_id_gets_an_error_and_host_keeps_serving() {
        let sock = start_host("nearlimit").await;
        let prefix = br#"{"id":5,"s":""#;
        let pad = TO_EXTENSION.bytes - prefix.len() - 2;
        let mut body = prefix.to_vec();
        body.extend(std::iter::repeat_n(b'x', pad));
        body.extend_from_slice(br#""}"#);
        assert_eq!(body.len(), TO_EXTENSION.bytes);
        let reply = send_raw(&sock, &body, body.len() as u32).await;
        assert_eq!(reply["id"], json!(5), "{reply}");
        let msg = reply["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            msg.contains("bridge_frame_bytes_to_extension=1048576"),
            "{reply}"
        );
        assert_eq!(ask(&sock, 4).await["result"], json!(40));
    }

    #[tokio::test]
    async fn non_object_frame_gets_an_error_and_host_keeps_serving() {
        let sock = start_host("nonobject").await;
        let reply = send_raw(&sock, b"[1]", 3).await;
        let msg = reply["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(msg.contains("must be a JSON object"), "{reply}");
        assert_eq!(ask(&sock, 6).await["result"], json!(60));
    }

    #[test]
    fn accepts_only_the_pinned_extension_origin() {
        let pinned = "chrome-extension://abc/";
        check_origin(Some(pinned), pinned).unwrap();
        let err = check_origin(Some("chrome-extension://evil/"), pinned).unwrap_err();
        assert!(
            format!("{err}").contains("chrome-extension://evil/"),
            "{err}"
        );
        assert!(check_origin(None, pinned).is_err());
    }
}
