use crate::native_host::EXTENSION_ORIGIN;
use anyhow::{Context, Result};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const MANIFEST_JSON: &str = include_str!("../extension/manifest.json");
const BACKGROUND_JS: &str = include_str!("../extension/background.js");
pub const HOST_NAME: &str = "com.surf.bridge";

pub struct Installed {
    pub extension_dir: PathBuf,
    pub host_manifests: Vec<PathBuf>,
}

/// Writes the unpacked extension and the native host wrapper under `home`, and registers the
/// host in each of `host_dirs`. Safe to rerun: every file is overwritten with the same content.
pub fn install(home: &Path, exe: &Path, host_dirs: &[PathBuf]) -> Result<Installed> {
    let extension_dir = home.join("extension");
    write(
        &extension_dir.join("manifest.json"),
        MANIFEST_JSON.as_bytes(),
    )?;

    write(
        &extension_dir.join("background.js"),
        BACKGROUND_JS.as_bytes(),
    )?;

    let wrapper = home.join("bridge").join("host.sh");
    let script = format!(
        "#!/bin/sh\nSURF_HOME={} exec {} native-host \"$@\"\n",
        shell_quote(&home.to_string_lossy()),
        shell_quote(&exe.to_string_lossy())
    );
    write_executable(&wrapper, script.as_bytes())?;
    let bridge_dir = home.join("bridge");
    std::fs::set_permissions(&bridge_dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to restrict {}", bridge_dir.display()))?;

    let host_manifest = json!({
        "name": HOST_NAME,
        "description": "surf extension bridge",
        "path": wrapper,
        "type": "stdio",
        "allowed_origins": [EXTENSION_ORIGIN],
    });
    let bytes = serde_json::to_vec_pretty(&host_manifest)?;
    let mut host_manifests = Vec::new();
    for dir in host_dirs {
        let path = dir.join(format!("{HOST_NAME}.json"));
        write(&path, &bytes)?;
        host_manifests.push(path);
    }
    Ok(Installed {
        extension_dir,
        host_manifests,
    })
}

/// Per-user browser data dirs, relative to `~/Library/Application Support` on macOS and to
/// `$XDG_CONFIG_HOME` (default `~/.config`) on Linux. Each browser reads only
/// `<data dir>/NativeMessagingHosts`; Dia reads Chrome's (Phase 0 receipt: Dia 1.59 spawned the
/// host registered there), so Chrome's comes first and is always written.
const MACOS_BROWSERS: &[&str] = &[
    "Google/Chrome",
    "Google/Chrome Beta",
    "Google/Chrome Dev",
    "Google/Chrome Canary",
    "Chromium",
    "BraveSoftware/Brave-Browser",
    "BraveSoftware/Brave-Browser-Beta",
    "BraveSoftware/Brave-Browser-Nightly",
    "Microsoft Edge",
    "Microsoft Edge Beta",
    "Microsoft Edge Dev",
    "Vivaldi",
];
const LINUX_BROWSERS: &[&str] = &[
    "google-chrome",
    "google-chrome-beta",
    "google-chrome-unstable",
    "chromium",
    "BraveSoftware/Brave-Browser",
    "BraveSoftware/Brave-Browser-Beta",
    "BraveSoftware/Brave-Browser-Nightly",
    "microsoft-edge",
    "microsoft-edge-beta",
    "microsoft-edge-dev",
    "vivaldi",
    "vivaldi-snapshot",
];

/// Chrome's host dir, plus the dir of every other known browser whose data dir `exists`.
pub fn default_host_dirs(
    user_home: &Path,
    xdg_config_home: Option<&Path>,
    macos: bool,
    exists: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let (root, browsers) = if macos {
        (
            user_home.join("Library/Application Support"),
            MACOS_BROWSERS,
        )
    } else {
        let root = xdg_config_home
            .filter(|p| p.is_absolute())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| user_home.join(".config"));
        (root, LINUX_BROWSERS)
    };
    browsers
        .iter()
        .enumerate()
        .map(|(i, b)| (i, root.join(b)))
        .filter(|(i, data_dir)| *i == 0 || exists(data_dir))
        .map(|(_, data_dir)| data_dir.join("NativeMessagingHosts"))
        .collect()
}

pub fn run_install(home: &Path, host_dirs: Vec<PathBuf>) -> Result<String> {
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("failed to resolve the surf executable path")?;
    let macos = cfg!(target_os = "macos");
    let host_dirs = if host_dirs.is_empty() {
        let user_home = std::env::var("HOME").context("HOME env var not set")?;
        let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        default_host_dirs(Path::new(&user_home), xdg.as_deref(), macos, Path::is_dir)
    } else {
        host_dirs
    };
    let out = install(home, &exe, &host_dirs)?;
    let manifests: Vec<String> = out
        .host_manifests
        .iter()
        .map(|p| format!("  native host: {}", p.display()))
        .collect();
    let (browsers, picker_hint, example) = if macos {
        (
            "Dia, Chrome, Brave, Edge",
            "\n     (the folder picker hides dot folders: press Cmd+Shift+G and paste the path)",
            "surf open https://example.com   (uses the connected browser; SURF_BRIDGE=dia to pick one)",
        )
    } else {
        (
            "Chrome, Chromium, Brave, Edge",
            "\n     (the folder picker hides dot folders: press Ctrl+L or Ctrl+H)",
            "surf open https://example.com   (uses the connected browser; SURF_BRIDGE=chrome to pick one)",
        )
    };
    Ok(format!(
        "surf bridge installed\n  extension: {ext}\n{manifests}\n\
         next, once per browser ({browsers}):\n  \
         1. open chrome://extensions and turn on Developer mode\n  \
         2. click Load unpacked and pick {ext}{picker_hint}\n  \
         3. after upgrading surf, rerun `surf extension install` and click Reload on the extension\n\
         then: {example}\n",
        ext = out.extension_dir.display(),
        manifests = manifests.join("\n"),
    ))
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
    }
    std::fs::write(path, bytes).with_context(|| format!("failed to write {}", path.display()))
}

fn write_executable(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .open(path)
        .with_context(|| format!("failed to write {}", path.display()))?;
    file.write_all(bytes)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_host::EXTENSION_ORIGIN;
    use serde_json::Value;
    use std::os::unix::fs::PermissionsExt;

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("surf-ext-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn repo_extension_manifest_version_matches_cargo() {
        let manifest: Value = serde_json::from_str(MANIFEST_JSON).unwrap();
        assert_eq!(
            manifest["version"],
            env!("CARGO_PKG_VERSION"),
            "bump extension/manifest.json together with Cargo.toml"
        );
    }

    #[test]
    fn writes_the_extension_stamped_with_the_surf_version() {
        let root = temp_root("files");
        let out = install(&root.join("home"), Path::new("/bin/surf"), &[]).unwrap();
        let manifest = read_json(&out.extension_dir.join("manifest.json"));
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
        assert!(manifest["key"].as_str().is_some_and(|k| !k.is_empty()));
        assert!(out.extension_dir.join("background.js").is_file());
        assert_eq!(out.extension_dir, root.join("home/extension"));
    }

    #[test]
    fn registers_the_native_host_for_the_pinned_extension_only() {
        let root = temp_root("manifests");
        let dirs = [
            root.join("chrome/NativeMessagingHosts"),
            root.join("other/NMH"),
        ];
        let out = install(&root.join("home"), Path::new("/bin/surf"), &dirs).unwrap();
        assert_eq!(out.host_manifests.len(), 2);
        for dir in &dirs {
            let m = read_json(&dir.join("com.surf.bridge.json"));
            assert_eq!(m["name"], "com.surf.bridge");
            assert_eq!(m["type"], "stdio");
            assert_eq!(m["allowed_origins"], serde_json::json!([EXTENSION_ORIGIN]));
            assert_eq!(
                m["path"],
                root.join("home/bridge/host.sh").to_str().unwrap()
            );
        }
    }

    #[test]
    fn host_wrapper_runs_surf_native_host_with_surf_home_baked_in() {
        let root = temp_root("wrapper it's");
        let fake_exe = root.join("fake surf");
        std::fs::write(
            &fake_exe,
            "#!/bin/sh\nprintf '%s|%s|%s' \"$SURF_HOME\" \"$1\" \"$2\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = root.join("home");
        install(&home, &fake_exe, &[]).unwrap();

        let wrapper = home.join("bridge/host.sh");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&wrapper), 0o700);
        assert_eq!(mode(&home.join("bridge")), 0o700);
        let out = std::process::Command::new(&wrapper)
            .arg("chrome-extension://x/")
            .env_remove("SURF_HOME")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{}|native-host|chrome-extension://x/", home.display())
        );
    }

    #[test]
    fn default_host_dirs_always_include_chromes() {
        let home = Path::new("/home/u");
        let none = |_: &Path| false;
        assert_eq!(
            default_host_dirs(home, None, true, none),
            [home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts")]
        );
        assert_eq!(
            default_host_dirs(home, None, false, none),
            [home.join(".config/google-chrome/NativeMessagingHosts")]
        );
    }

    #[test]
    fn default_host_dirs_add_each_installed_browser_on_linux() {
        let home = Path::new("/home/u");
        let installed =
            |p: &Path| p.ends_with("chromium") || p.ends_with("BraveSoftware/Brave-Browser");
        assert_eq!(
            default_host_dirs(home, None, false, installed),
            [
                home.join(".config/google-chrome/NativeMessagingHosts"),
                home.join(".config/chromium/NativeMessagingHosts"),
                home.join(".config/BraveSoftware/Brave-Browser/NativeMessagingHosts"),
            ]
        );
    }

    #[test]
    fn default_host_dirs_follow_xdg_config_home_when_absolute() {
        let home = Path::new("/home/u");
        let all = |_: &Path| true;
        let dirs = default_host_dirs(home, Some(Path::new("/cfg")), false, all);
        assert_eq!(
            dirs[0],
            Path::new("/cfg/google-chrome/NativeMessagingHosts")
        );
        assert_eq!(dirs.len(), LINUX_BROWSERS.len());
        let relative = default_host_dirs(home, Some(Path::new("cfg")), false, |_| false);
        assert_eq!(
            relative,
            [home.join(".config/google-chrome/NativeMessagingHosts")]
        );
    }

    #[test]
    fn default_host_dirs_add_each_installed_browser_on_macos() {
        let home = Path::new("/Users/u");
        let installed = |p: &Path| p.ends_with("Microsoft Edge");
        assert_eq!(
            default_host_dirs(home, None, true, installed),
            [
                home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts"),
                home.join("Library/Application Support/Microsoft Edge/NativeMessagingHosts"),
            ]
        );
    }

    #[test]
    fn rerunning_install_succeeds_and_keeps_the_same_files() {
        let root = temp_root("again");
        let dirs = [root.join("nmh")];
        install(&root.join("home"), Path::new("/bin/surf"), &dirs).unwrap();
        let first = std::fs::read(dirs[0].join("com.surf.bridge.json")).unwrap();
        install(&root.join("home"), Path::new("/bin/surf"), &dirs).unwrap();
        assert_eq!(
            std::fs::read(dirs[0].join("com.surf.bridge.json")).unwrap(),
            first
        );
    }
}
