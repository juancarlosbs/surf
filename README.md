# surf

Fast, ultra-low-token browser automation CLI for AI agents (Claude Code, Codex, Antigravity, etc.), written in Rust over raw Chrome DevTools Protocol (CDP).

## Why surf?

| Bottleneck in typical browser MCPs | How `surf` solves it |
|---|---|
| Screenshot every step (~2k vision tokens) | Text-only compact `@ref` snapshots (~300 tokens); screenshots opt-in |
| Full DOM / A11y tree dump (10k–40k tokens) | Visible interactive elements + loud truncation budgets + `--filter` |
| Re-sending entire page after each click | `--diff` mode returns only added/removed lines (~40 tokens) |
| 1 LLM turn per click/type | `surf run` executes multi-step batches in 1 turn |
| Cold browser boot / MCP prompt bloat | Persistent browser + ~4ms per-command CLI (no daemon) + short `SKILL.md` |

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/juancarlosbs/surf/main/scripts/install.sh | sh
```

Claude Code: install the plugin (skill + a startup check that offers to install the CLI when it is missing):

```
/plugin install surf --marketplace juancarlosbs/surf
```

Other agents: copy [`skills/surf/SKILL.md`](skills/surf/SKILL.md) into the agent's skills or instructions.

Prebuilt for macOS (arm64, x64) and Linux (x64, arm64; static musl; e2e-tested on Arch Linux ARM). Installs to `~/.local/bin` (`SURF_INSTALL_DIR` to change, `SURF_VERSION=v0.1.0` to pin). From source: `cargo install --git https://github.com/juancarlosbs/surf`.

## Quick Start

```bash
# Auto-launches a browser with a persistent profile (~/.surf/profile)
surf open https://news.ycombinator.com

# Batch multiple actions in 1 command
surf run 'click @3' 'wait idle' 'snap --diff'
```

## Use Your Logged-In Browser

surf drives a Chromium browser over CDP. Pick one setup:

### A. Your everyday browser, via the surf bridge extension (recommended)

Drives the browser you already use (Dia, Chrome, Chromium, Brave, Edge, Vivaldi), with its logins and tabs. No debug flag, no second profile, no `chrome://inspect` toggle, no extra window.

```bash
surf extension install          # writes ~/.surf/extension and registers the native host
```

Then, once per browser: open `chrome://extensions`, turn on **Developer mode**, click **Load unpacked** and pick `~/.surf/extension`. The folder picker hides dot folders: on macOS press ⌘⇧G and paste the path; on Linux press Ctrl+L and paste it. Keep the browser open:

```bash
surf open https://github.com    # uses the connected browser
export SURF_BRIDGE=chrome       # only to pick one when several are connected (dia, chromium, brave, edge, ...)
```

After upgrading surf, rerun `surf extension install` and click **Reload** on the extension; surf refuses to run against a mismatched extension version and says so.

How it works: the extension uses `chrome.debugger` on the tabs surf drives. The browser starts `surf native-host` through native messaging, and each `surf` command talks to it over a unix socket (`~/.surf/bridge/<browser>.sock`). `surf extension install` registers the host in Chrome's `NativeMessagingHosts` dir (Dia reads it too) and in that of every other browser it finds installed (`~/Library/Application Support/<browser>` on macOS, `$XDG_CONFIG_HOME/<browser>` on Linux, default `~/.config`); install a browser later, rerun it.

- With `SURF_BRIDGE` unset, surf uses the bridge whenever a browser is connected and the CDP port otherwise. `SURF_BRIDGE=0` (or `--attach`) forces the CDP port.
- Tabs surf opens land in the focused window, in a cyan tab group named **surf**, next to your own tabs.

- The browser shows a "surf bridge started debugging this browser" bar while surf is attached. Clicking Cancel detaches; the next command reattaches.
- The default session drives the focused tab of the focused window. Other sessions (`SURF_SESSION`) open their own background tab.
- Browsers block extensions on internal pages (`chrome://`, the new tab page, the Web Store). `surf open <url>` navigates such a tab first; other commands fail with `cannot debug tab ...`.
- Closing every browser window drops the bridge and surf reports `no extension bridge connected`. If it stays down after you reopen a window, click Reload on the extension.
- `surf stop` never closes your browser in bridge mode, and `surf tab close` without an index only closes the session's own tab.
- Security: the socket is `0600` in a `0700` dir and the native host only answers the pinned extension ID. Any process running as your user can drive your logged-in browser through it, the same trust boundary as a local debug port (which any local user can reach).

Receipts (Dia 1.59, M-series mac, 200 runs): `surf eval 1` p50 3.64ms over the bridge vs 3.92ms over a direct CDP port; `surf snap` 4.36ms vs 4.04ms. First `chrome.debugger.attach` 1.3ms, then one attach per tab.

### B. surf profile

surf launches its own browser with a persistent profile (`~/.surf/profile`). Sign in once, with a window:

```bash
surf login https://github.com/login   # opens a window; sign in, then close it or keep it
surf open https://github.com          # later runs reuse the cookies, headless included
```

If `surf login` shows no window, a headless browser from an earlier run already owns the port: run `surf stop` and rerun.

### C. Your everyday browser over a debug port

Start it with remote debugging, then attach:

```bash
# Chrome / Brave / Edge: since Chrome 136, --remote-debugging-port is ignored on the
# default profile, so it needs a separate --user-data-dir (sign in there once).
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
  --remote-debugging-port=9222 --user-data-dir="$HOME/.chrome-surf"

# Dia, Arc and other Chromium browsers: quit it, then relaunch with the flag.
"/Applications/Dia.app/Contents/MacOS/Dia" --remote-debugging-port=9222

# Linux: same rule, quit the browser first.
google-chrome-stable --remote-debugging-port=9222 --user-data-dir="$HOME/.chrome-surf"
chromium --remote-debugging-port=9222 --user-data-dir="$HOME/.chrome-surf"
# Arch reads ~/.config/chromium-flags.conf (chrome-flags.conf for Chrome): put flags there to keep them.

export SURF_ATTACH_ONLY=1 SURF_PORT=9222   # never launch a second browser
surf tabs
```

`surf` attaches to any CDP listener on `SURF_PORT` (default `9222`). With `--attach` (or `SURF_ATTACH_ONLY=1`) it never launches one and fails fast with `no CDP browser listening on 127.0.0.1:<port>`. If the port accepts connections but is not a CDP endpoint, surf fails with the original error rather than launching a browser that cannot bind it. Flags apply per command, so agents should set the env vars once.

## How it works

No daemon. Each `surf` command connects to the browser over CDP (a debug port, or the bridge extension's socket), runs, and exits (~1ms more than a warm daemon, see #14). The active tab and diff baselines live in `SURF_HOME/sessions/<name>.json`; a per-session file lock serializes commands of one session. `surf stop` closes the browser surf launched and never one it only attached to.

## Parallel agents

Give each agent its own session so they do not switch each other's tab or diff baselines:

```bash
SURF_SESSION=research surf open https://example.com
SURF_SESSION=checkout surf open https://shop.example.com   # gets its own tab
surf status                                                # lists sessions
```

`default` keeps using the browser's current tab, which is what you want when attaching to your everyday browser. Other sessions open a dedicated tab on first use and reopen one if it was closed. All sessions share one browser.

## Benchmarks

Same agent, same model, same task, two browser tools: surf (bridge mode) vs Claude in Chrome, both driving the same logged-in Dia 1.59. Each run is `claude -p --model sonnet --output-format json` with only one browser tool allowed; numbers are medians of 3 runs, read from the JSON (`duration_ms`, `num_turns`, `usage`, `total_cost_usd`). All 12 runs answered correctly.

| Task | Tool | Time | Turns | Total tokens | Output tokens | Cost |
|---|---|---|---|---|---|---|
| Form: type "hello", click Go, read the changed text | **surf** | **3.4s** | **2** | **64k** | **149** | **$0.019** |
| | Claude in Chrome | 18.3s | 11 | 192k | 1,046 | $0.139 |
| Hacker News: open the 2nd story's comments, read the first author | **surf** | **10.8s** | **6** | **195k** | **798** | **$0.033** |
| | Claude in Chrome | 21.9s | 10 | 299k | 1,246 | $0.163 |

Where the gap comes from: turns. `surf run` did open + fill + click + read in one command; a tool-per-action interface pays one model turn per step, and every turn resends the context. The gap shrinks on dense pages, because a full snapshot is large there too:

| Page read (chars) | Claude in Chrome `read_page` | surf |
|---|---|---|
| Hacker News, everything | 19,141 | 12,789 (`snap`: 8,708 refs + 4,081 text) |
| Hacker News, interactive only | 8,910 | 8,708 refs (150-element cap) |
| Hacker News, one story | `find` | 318 (`snap --filter Nix`) |
| After an action | page re-read | 13 (`scroll down`), ~40 typical (`--diff`) |

Caveats: measured with this feature's spike prototype (same CLI surface and transport); n=3 per cell; dollar cost swings with prompt-cache state (the first run per tool pays the cache write), so total tokens is the steadier metric. Transport latency is not the difference: both tools use native messaging + `chrome.debugger`, and surf measures ~4ms per command either way.

## Environment Variables

- `SURF_BRIDGE` — drive your everyday browser through the bridge extension: a browser name (`dia`, `chrome`, `chromium`, `brave`, `edge`, `vivaldi`), `1`/`auto` for the only connected one, `0` for the CDP port; unset uses the bridge when a browser is connected, else the CDP port
- `SURF_PORT` — CDP port (default: `9222`)
- `SURF_HEADLESS` — launch headless when auto-starting (`1`/`0`, `true`/`false`)
- `SURF_ATTACH_ONLY` — never launch a browser, only attach (`1`/`0`)
- `SURF_BROWSER` — custom Chromium binary path (default: the first of Chrome, Brave, Chromium, Arc, Edge, Dia on macOS; Chrome, Chromium, Brave, Edge, Vivaldi in `/usr/bin` on Linux)
- `SURF_HOME` — session state (`sessions/`), launched-browser record (`browser.json`), `browser.log` and persistent profile directory (default: `~/.surf`)
- `SURF_SESSION` — session name (default `default`); see below
- `SURF_TIMEOUT_MS` — per-CDP-call timeout in ms (default: `15000`)

## Development

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
cargo build && scripts/e2e.sh   # headless browser on an isolated port/profile (SURF_E2E_PORT, default 9444)
```

CI runs both on every PR.

## License

MIT — see [LICENSE](LICENSE).
