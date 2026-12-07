<p align="center">
  <img src="docs/banner.svg" alt="algae — Deterministic Persona Browsing Engine" width="100%" />
</p>

<h1 align="center">algae</h1>

<p align="center">
  <strong>An ultra-lightweight, deterministic persona browsing engine built with Tauri v2 and pure Rust.</strong><br/>
  Generate realistic, human-paced background web traffic in isolated native OS WebViews — with zero LLMs, zero Chromium bloat, and a ~4–5 MB standalone binary.
</p>

<p align="center">
  <a href="https://github.com/qp0nd/algae/releases/latest"><img src="https://img.shields.io/badge/release-v0.1.1-34d399?style=flat-square" alt="Release v0.1.1" /></a>
  <img src="https://img.shields.io/badge/tauri-v2-24C8DB?style=flat-square" alt="Tauri v2" />
  <img src="https://img.shields.io/badge/backend-pure%20Rust-dea584?style=flat-square" alt="Pure Rust" />
  <img src="https://img.shields.io/badge/binary-~4.1%20MB-38bdf8?style=flat-square" alt="Binary size ~4.1 MB" />
  <img src="https://img.shields.io/badge/LLMs-none-64748b?style=flat-square" alt="No LLMs" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-94a3b8?style=flat-square" alt="MIT License" /></a>
  <a href="https://ko-fi.com/qp0nd"><img src="https://img.shields.io/badge/Ko--fi-Support%20qp0nd-FF5E5B?style=flat-square&logo=ko-fi&logoColor=white" alt="Support on Ko-fi" /></a>
</p>

---

## What is algae?

**algae** is a tiny, cross-platform desktop application (Windows, macOS, Linux) that automates realistic, visible web browsing sessions using selectable **personas** — such as *Car Enthusiast*, *Window Shopper*, *PC Gamer*, or *Home Gardener*.

Instead of bundling a 250 MB headless Chromium browser or paying for LLM API calls, **algae** drives your operating system's native WebView (**WebView2** on Windows, **WKWebView** on macOS, **WebKitGTK** on Linux) directly from an async Rust state machine powered by local JSON wordlists, template combinators, and Rust `regex` filters.

### Why is it useful?

- **Privacy Noise & Tracker Obfuscation:** Periodically generates plausible, varied browsing traffic across isolated profiles to dilute behavioral profiling and network-level traffic fingerprinting.
- **Deterministic Traffic & QA Simulation:** Produces repeatable, realistic human browsing patterns (typing cadence, smooth scrolling, organic SERP clicks, multi-page site visits) for home labs, DNS/proxy/Pi-hole testing, and telemetry validation.
- **Featherweight Footprint:** Runs quietly from the system tray at a fraction of the RAM and disk footprint of Playwright/Puppeteer/Selenium stacks — with zero Node.js runtime and zero cloud dependencies.

---

## Download Ready-to-Run Releases

Pre-built binaries are published on the [**Releases page**](https://github.com/qp0nd/algae/releases/latest):

| Platform | Binary | Size | Notes |
| :--- | :--- | :--- | :--- |
| **Windows (x86_64)** | [`algae-windows-x86_64.exe`](https://github.com/qp0nd/algae/releases/latest) | ~4.1 MB | Standalone portable `.exe` (`WebView2LoaderStatic` linked in; uses built-in Edge WebView2 on Windows 10/11). |
| **Linux (x86_64)** | [`algae-linux-x86_64`](https://github.com/qp0nd/algae/releases/latest) | ~4.9 MB | Native ELF binary (`chmod +x algae-linux-x86_64 && ./algae-linux-x86_64`; requires WebKitGTK 4.1 & GTK3). |
| **macOS** | Build from source | — | Uses native `WKWebView` with `profile_identifier` cookie isolation on macOS 14+. |

Checksums are included in `SHA256SUMS.txt` on each release.

---

## How It Works

```mermaid
flowchart TD
    UI["Control Dashboard (src/index.html)<br/>Start/Stop · Live Browser Toggle · Persona · Speed · Auto-Rotate"]
    Engine["Async Tokio Macro Engine (macro_engine.rs)<br/>watch cancellation · monotonic page-load sync"]
    Personas["Persona Store (personas.rs)<br/>Local JSON wordlists · {var} combinators · regex filters"]

    UI <-->|"Tauri v2 IPC + Events<br/>(main window only)"| Engine
    Personas -->|"Seed URL + Expanded Query<br/>+ Compiled Regex Filters"| Engine

    Engine -->|"Create / Switch Persona"| Isolation["Isolated Native WebviewWindow<br/>Dedicated data_directory + 16-byte profile_identifier"]

    subgraph Loop["Human-Like Markov Browsing Loop"]
        direction TB
        S1["1. Navigate to Seed URL<br/>(DuckDuckGo / Bing / Wikipedia)"]
        S2["2. Type Query Char-by-Char<br/>React/Preact native setter + Gaussian cadence"]
        S3["3. Wait for Results & Smooth Scroll<br/>requestAnimationFrame cubic ease-in-out"]
        S4["4. Extract Visible Links<br/>Nonce-authenticated title bridge (zero IPC exposure)"]
        S5["5. Rust Regex & Safety Filter<br/>Unwrap redirects · block ads/logins/downloads"]
        S6["6. Visit Organic Destination<br/>Browse 1–3 internal links with smooth reading pauses"]
        S7{"Auto-Rotate<br/>after N cycles?"}

        S1 --> S2 --> S3 --> S4 --> S5 --> S6 --> S7
        S7 -->|"No"| S1
    end

    Isolation --> S1
    S7 -->|"Yes — Destroy & Recreate WebView"| Isolation
```

---

## Core Features

- **Ultra-Lightweight Architecture:** Pure Rust backend + single-file vanilla HTML/CSS/JS frontend (`src/index.html`). Compiled with LTO (`opt-level = "z"`, `strip = true`) to stay well under 10 MB.
- **Zero LLMs, 100% Deterministic:** Queries are expanded locally from editable JSON template combinators (thousands of unique search queries per persona) and links are filtered strictly in Rust via `regex` and `url`.
- **Real-Time Live Browser View:** Click **Watch Live Browser** to watch the bot type queries, scroll smoothly, and navigate in real time — or hide/close the live window at any time while the macro continues uninterrupted in the background.
- **Strict Per-Persona Cookie & Storage Isolation:** Every persona gets its own dedicated `data_directory` inside `<app_local_data_dir>/profiles/<persona-id>` and a deterministic 16-byte `profile_identifier` so cookies, `localStorage`, IndexedDB, and tracking profiles never bleed across personas.
- **Human-Like Pacing & Smooth Controls:** Box-Muller Gaussian delays, `requestAnimationFrame` cubic-eased scrolling, live **Brisk / Normal / Chill** pacing profiles, instant cancellation when stopping or switching personas, and configurable **Auto-Rotate** after *N* cycles.
- **System Tray Integration:** Minimize the dashboard to the system tray with quick actions for **Show Dashboard**, **Toggle Live Browser**, **Pause / Resume**, and **Quit**.

---

## Security & Isolation Design

Because the live browser visits arbitrary external websites, **algae** enforces strict separation between the control dashboard and external web content:

- **Zero IPC Exposure on External Pages:** [capabilities/default.json](src-tauri/capabilities/default.json) scopes Tauri IPC permissions exclusively to `"windows": ["main"]`. The live browser window never receives Tauri IPC privileges.
- **Nonce-Authenticated Link Extraction:** DOM link extraction uses a per-request random 64-bit hex nonce over `on_document_title_changed` — completely immune to external page CSP policies while keeping external sites isolated from backend commands.
- **Hardened External WebView:** Blocks unsolicited file downloads (`on_download -> false`), denies OS permission prompts (`on_permission_request -> Deny` for camera/mic/geolocation/notifications), and restricts navigation to `http://`, `https://`, and `about:`.
- **Safe Dashboard Rendering:** Strict Content Security Policy (`object-src 'none'; frame-ancestors 'none'`, no `unsafe-inline` or `unsafe-eval`) and XSS-safe DOM updates (`createElement` / `textContent` / `replaceChildren`, zero `innerHTML`).

---

## Customizing Personas

On first launch, **algae** seeds four editable JSON files (`car-enthusiast.json`, `window-shopper.json`, `pc-gamer.json`, `home-gardener.json`) into your OS app config directory (existing edits are never overwritten):

- **Windows:** `%APPDATA%\app.algae.browser\personas\`
- **Linux:** `~/.config/app.algae.browser/personas/`
- **macOS:** `~/Library/Application Support/app.algae.browser/personas/`

Edit any file or drop in your own `.json` persona, then click **Reload JSON** in the dashboard:

```json
{
  "name": "Home Gardener",
  "description": "Explores heirloom vegetables, composting, and patio gardening.",
  "templates": [
    "how to grow {adjective} {item} {action}",
    "best {item} under {price}",
    "{brand} {item} review"
  ],
  "variables": {
    "adjective": ["heirloom", "drought-tolerant", "organic", "container"],
    "brand": ["Fiskars", "Felco", "Burpee", "Vego Garden"],
    "item": ["tomatoes", "basil", "lavender", "pruning shears"],
    "action": ["from seed", "in containers", "for beginners"],
    "price": ["$25", "$50", "$100"]
  },
  "seed_urls": [
    "https://duckduckgo.com/",
    "https://www.bing.com/",
    "https://en.wikipedia.org/wiki/Vegetable_farming"
  ],
  "allowed_link_regex": "^https://[a-zA-Z0-9.-]+\\.[a-zA-Z]{2,}/.{2,}$",
  "blocked_link_regex": "(?i)(^mailto:|^javascript:|/login|/logout|\\.(pdf|zip|exe)(\\?|$))"
}
```

---

## Building from Source

Requires [Rust](https://rustup.rs/) (1.77+) and [Tauri v2 platform prerequisites](https://v2.tauri.app/start/prerequisites/). No Node.js or npm toolchain is required.

```bash
git clone https://github.com/qp0nd/algae.git
cd algae/src-tauri

# Run unit tests & lints
cargo test
cargo clippy --all-targets -- -D warnings

# Build stripped release binary
cargo build --release
```

### Cross-Compiling Windows `.exe` from Linux

```bash
rustup target add x86_64-pc-windows-msvc
cargo install --locked cargo-xwin
cargo xwin build --release --target x86_64-pc-windows-msvc
```

---

## Project Layout

```text
algae/
├── docs/
│   └── banner.svg                  # Repository hero artwork
├── src/
│   └── index.html                  # Single-file dark-mode vanilla HTML/CSS/JS dashboard
├── src-tauri/
│   ├── Cargo.toml                  # Rust dependencies & size-optimized release profile
│   ├── tauri.conf.json             # Tauri v2 config, CSP, and window metadata
│   ├── capabilities/default.json   # IPC permissions restricted strictly to "main"
│   ├── icons/                      # Cross-platform PNG, ICO, and ICNS assets
│   └── src/
│       ├── main.rs                 # Entry point (Windows GUI subsystem)
│       ├── lib.rs                  # Tauri commands, lifecycle hooks, system tray
│       ├── personas.rs             # JSON seeder, template combinator, regex URL filters
│       └── macro_engine.rs         # Async Markov runner & isolated WebviewWindow controller
└── LICENSE                         # MIT License
```
