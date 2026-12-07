use rand::seq::SliceRandom;
use rand::Rng;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use url::Url;

/// Maximum compiled regex size (bytes) to guard against malformed/catastrophic user regexes.
const REGEX_SIZE_LIMIT: usize = 1 << 20; // 1 MiB

/// Raw JSON representation stored in `<app_config_dir>/personas/<id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonaConfig {
    /// Display name shown in the UI (e.g., "Car Enthusiast").
    pub name: String,
    /// Optional short summary of the persona's browsing profile.
    #[serde(default)]
    pub description: String,
    /// Query template strings containing `{variable}` placeholders.
    pub templates: Vec<String>,
    /// Wordlists keyed by placeholder name (e.g., `adjective`, `item`, `brand`, `action`, `price`).
    pub variables: HashMap<String, Vec<String>>,
    /// Starting search or discovery URLs.
    pub seed_urls: Vec<String>,
    /// Regex pattern matching acceptable organic result URLs.
    pub allowed_link_regex: String,
    /// Regex pattern matching links to reject (ads, auth traps, downloads, dangerous schemes).
    pub blocked_link_regex: String,
}

/// Validated, compiled persona ready for runtime use by the macro engine.
#[derive(Debug, Clone)]
pub struct Persona {
    /// Sanitized filesystem-safe slug derived from the JSON filename / name.
    pub id: String,
    pub config: PersonaConfig,
    allowed_regex: Regex,
    blocked_regex: Regex,
}

/// Lightweight summary sent to the frontend dashboard over Tauri IPC.
#[derive(Debug, Clone, Serialize)]
pub struct PersonaSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub template_count: usize,
    pub seed_url_count: usize,
    pub estimated_queries: u64,
}

fn placeholder_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{([a-zA-Z0-9_]+)\}").expect("valid static placeholder regex"))
}

impl Persona {
    /// Compiles and validates a `PersonaConfig` into a runtime `Persona`.
    pub fn compile(raw_id: &str, config: PersonaConfig) -> Result<Self, String> {
        let id = sanitize_persona_id(raw_id);
        if config.name.trim().is_empty() {
            return Err(format!("persona '{id}' has an empty name"));
        }
        if config.templates.is_empty() {
            return Err(format!("persona '{id}' must define at least one template"));
        }
        if config.seed_urls.is_empty() {
            return Err(format!("persona '{id}' must define at least one seed_url"));
        }
        for seed in &config.seed_urls {
            validate_http_url(seed)
                .map_err(|e| format!("persona '{id}' has invalid seed_url '{seed}': {e}"))?;
        }

        let allowed_regex = RegexBuilder::new(&config.allowed_link_regex)
            .size_limit(REGEX_SIZE_LIMIT)
            .build()
            .map_err(|e| format!("persona '{id}' invalid allowed_link_regex: {e}"))?;

        let blocked_regex = RegexBuilder::new(&config.blocked_link_regex)
            .size_limit(REGEX_SIZE_LIMIT)
            .build()
            .map_err(|e| format!("persona '{id}' invalid blocked_link_regex: {e}"))?;

        Ok(Self {
            id,
            config,
            allowed_regex,
            blocked_regex,
        })
    }

    /// Generates a deterministic-structure query by picking a template and expanding all `{var}` slots.
    pub fn generate_query<R: Rng + ?Sized>(&self, rng: &mut R) -> String {
        let Some(template) = self.config.templates.choose(rng) else {
            return self.config.name.clone();
        };

        let expanded = placeholder_regex().replace_all(template, |caps: &regex::Captures<'_>| {
            let key = &caps[1];
            self.config
                .variables
                .get(key)
                .and_then(|values| values.choose(rng))
                .map(String::as_str)
                .unwrap_or("")
        });

        // Collapse duplicate spaces created by any empty substitution.
        expanded
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Picks a random starting seed URL for this persona.
    pub fn pick_seed_url<R: Rng + ?Sized>(&self, rng: &mut R) -> String {
        self.config
            .seed_urls
            .choose(rng)
            .cloned()
            .unwrap_or_else(|| "https://duckduckgo.com/".to_string())
    }

    /// Returns whether a candidate URL is allowed by safety rules and persona regexes.
    pub fn is_link_allowed(&self, raw_url: &str) -> bool {
        let Ok(parsed) = validate_http_url(raw_url) else {
            return false;
        };
        let normalized = parsed.as_str();

        if self.blocked_regex.is_match(normalized) {
            return false;
        }
        self.allowed_regex.is_match(normalized)
    }

    /// Filters a list of extracted href strings into deduplicated organic candidate URLs.
    /// When `exclude_hosts` is non-empty (e.g., leaving a search engine results page),
    /// URLs pointing back to those search-engine hosts are filtered out.
    pub fn filter_organic_links(
        &self,
        candidates: &[String],
        current_url: &str,
        exclude_hosts: &[&str],
    ) -> Vec<String> {
        let current_normalized = normalize_for_dedup(current_url);
        let mut seen = HashSet::new();
        let mut out = Vec::new();

        for raw in candidates {
            let unwrapped = unwrap_search_redirect(raw);
            let Ok(parsed) = validate_http_url(&unwrapped) else {
                continue;
            };
            let normalized = parsed.as_str();
            if normalize_for_dedup(normalized) == current_normalized {
                continue;
            }
            if let Some(host) = parsed.host_str() {
                let host_lower = host.to_ascii_lowercase();
                if exclude_hosts.iter().any(|h| {
                    host_lower == *h || host_lower.ends_with(&format!(".{h}"))
                }) {
                    continue;
                }
            }
            if !self.is_link_allowed(normalized) {
                continue;
            }
            if seen.insert(normalized.to_string()) {
                out.push(normalized.to_string());
            }
        }
        out
    }

    /// Filters extracted hrefs to internal links staying on the same site as `current_url`.
    pub fn filter_internal_links(&self, candidates: &[String], current_url: &str) -> Vec<String> {
        let Ok(current) = Url::parse(current_url) else {
            return Vec::new();
        };
        let Some(current_host) = current.host_str().map(str::to_ascii_lowercase) else {
            return Vec::new();
        };
        let current_root = registrable_suffix(&current_host);
        let current_dedup = normalize_for_dedup(current_url);

        let mut seen = HashSet::new();
        let mut out = Vec::new();

        for raw in candidates {
            let unwrapped = unwrap_search_redirect(raw);
            let Ok(parsed) = validate_http_url(&unwrapped) else {
                continue;
            };
            let Some(host) = parsed.host_str().map(str::to_ascii_lowercase) else {
                continue;
            };
            if registrable_suffix(&host) != current_root {
                continue;
            }
            let normalized = parsed.as_str();
            if normalize_for_dedup(normalized) == current_dedup {
                continue;
            }
            if !self.is_link_allowed(normalized) {
                continue;
            }
            if seen.insert(normalized.to_string()) {
                out.push(normalized.to_string());
            }
        }
        out
    }

    /// Computes total combinatorial query space (capped at `u64::MAX`).
    pub fn estimated_query_count(&self) -> u64 {
        let mut total: u128 = 0;
        for tpl in &self.config.templates {
            let mut combos: u128 = 1;
            for caps in placeholder_regex().captures_iter(tpl) {
                let key = &caps[1];
                let count = self
                    .config
                    .variables
                    .get(key)
                    .map(|v| v.len().max(1) as u128)
                    .unwrap_or(1);
                combos = combos.saturating_mul(count);
            }
            total = total.saturating_add(combos);
        }
        u64::try_from(total).unwrap_or(u64::MAX)
    }

    /// Returns a UI-friendly summary struct.
    pub fn summary(&self) -> PersonaSummary {
        PersonaSummary {
            id: self.id.clone(),
            name: self.config.name.clone(),
            description: self.config.description.clone(),
            template_count: self.config.templates.len(),
            seed_url_count: self.config.seed_urls.len(),
            estimated_queries: self.estimated_query_count(),
        }
    }

    /// Returns the strictly-contained, per-persona WebView data directory inside `local_data_dir/profiles/`.
    pub fn profile_data_dir(&self, local_data_dir: &Path) -> Result<PathBuf, String> {
        let profiles_root = local_data_dir.join("profiles");
        fs::create_dir_all(&profiles_root)
            .map_err(|e| format!("failed to create profiles directory: {e}"))?;

        let safe_id = sanitize_persona_id(&self.id);
        let candidate = profiles_root.join(&safe_id);
        fs::create_dir_all(&candidate)
            .map_err(|e| format!("failed to create persona profile directory: {e}"))?;

        let canonical_root = profiles_root
            .canonicalize()
            .map_err(|e| format!("failed to canonicalize profiles root: {e}"))?;
        let canonical_profile = candidate
            .canonicalize()
            .map_err(|e| format!("failed to canonicalize persona profile dir: {e}"))?;

        if !canonical_profile.starts_with(&canonical_root) || canonical_profile == canonical_root {
            return Err("persona profile directory escaped sandbox root".to_string());
        }

        Ok(canonical_profile)
    }

    /// Derives a deterministic 16-byte UUIDv4-formatted profile identifier from the persona ID.
    /// Used by Tauri v2's `WebviewWindowBuilder::profile_identifier` for strict WKWebView/WebView2 isolation.
    pub fn profile_uuid_bytes(&self) -> [u8; 16] {
        // Two independent 64-bit FNV-1a hashes with distinct domain-separation salts.
        let h1 = fnv1a_64(b"algae-persona-profile-hi-v1:", self.id.as_bytes());
        let h2 = fnv1a_64(b"algae-persona-profile-lo-v1:", self.id.as_bytes());

        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&h1.to_be_bytes());
        bytes[8..].copy_from_slice(&h2.to_be_bytes());
        // Stamp RFC 4122 version 4 and variant bits.
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        bytes
    }
}

fn fnv1a_64(domain: &[u8], data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in domain.iter().chain(data.iter()) {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Strictly sanitizes any string into a safe ASCII lowercase slug (`[a-z0-9_-]`), max 48 chars.
/// Prevents path traversal (`../`, `..\\`, absolute paths, NUL bytes).
pub fn sanitize_persona_id(raw: &str) -> String {
    let mut slug = String::with_capacity(raw.len().min(48));
    let mut prev_dash = false;
    for ch in raw.chars() {
        if slug.len() >= 48 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch == '-' || ch == '_' || ch == ' ') && !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "persona".to_string()
    } else {
        trimmed
    }
}

/// Unwraps search-engine outbound redirect links (such as DuckDuckGo's `/l/?uddg=...`)
/// into their clean destination URL when valid.
pub fn unwrap_search_redirect(raw: &str) -> String {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return raw.to_string();
    };
    if let Some(host) = parsed.host_str().map(str::to_ascii_lowercase) {
        if host.ends_with("duckduckgo.com") && parsed.path().starts_with("/l/") {
            for (k, v) in parsed.query_pairs() {
                if k == "uddg" && (v.starts_with("http://") || v.starts_with("https://")) {
                    return v.into_owned();
                }
            }
        }
    }
    raw.to_string()
}

/// Validates that a URL uses strictly `http://` or `https://` with a valid host and no embedded credentials.
pub fn validate_http_url(raw: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw.trim()).map_err(|e| e.to_string())?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(format!("disallowed scheme '{other}'")),
    }
    if parsed.host_str().is_none() {
        return Err("missing host".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URLs with embedded credentials are not allowed".to_string());
    }
    Ok(parsed)
}

fn normalize_for_dedup(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(mut u) => {
            u.set_fragment(None);
            u.as_str().trim_end_matches('/').to_string()
        }
        Err(_) => raw.trim().to_string(),
    }
}

fn registrable_suffix(host: &str) -> String {
    let parts: Vec<&str> = host.split('.').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        host.to_string()
    }
}

/// Seeds built-in persona JSON files into `<config_dir>/personas/` on first launch
/// (preserving any user-edited files) and loads all valid `.json` persona definitions.
pub fn seed_and_load_personas(config_dir: &Path) -> Result<(PathBuf, Vec<Persona>), String> {
    let personas_dir = config_dir.join("personas");
    fs::create_dir_all(&personas_dir)
        .map_err(|e| format!("failed to create personas config dir: {e}"))?;

    for (slug, config) in builtin_personas() {
        let file_path = personas_dir.join(format!("{slug}.json"));
        if !file_path.exists() {
            let json = serde_json::to_string_pretty(&config)
                .map_err(|e| format!("failed to serialize built-in persona '{slug}': {e}"))?;
            fs::write(&file_path, json)
                .map_err(|e| format!("failed to write built-in persona '{slug}': {e}"))?;
        }
    }

    let personas = load_personas_from_dir(&personas_dir)?;
    Ok((personas_dir, personas))
}

/// Loads all valid `.json` persona files from `personas_dir` sorted alphabetically by display name.
pub fn load_personas_from_dir(personas_dir: &Path) -> Result<Vec<Persona>, String> {
    let canonical_dir = personas_dir
        .canonicalize()
        .map_err(|e| format!("failed to resolve personas directory: {e}"))?;

    let entries = fs::read_dir(&canonical_dir)
        .map_err(|e| format!("failed to read personas directory: {e}"))?;

    let mut loaded = Vec::new();
    let mut seen_ids = HashSet::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        // Ensure symlinks cannot escape the personas config directory.
        let Ok(canonical_file) = path.canonicalize() else {
            continue;
        };
        if !canonical_file.starts_with(&canonical_dir) {
            continue;
        }

        // Guard against excessively large config files (1 MiB cap).
        let Ok(meta) = fs::metadata(&canonical_file) else {
            continue;
        };
        if meta.len() > 1_048_576 {
            continue;
        }

        let Ok(raw) = fs::read_to_string(&canonical_file) else {
            continue;
        };
        let Ok(cfg) = serde_json::from_str::<PersonaConfig>(&raw) else {
            continue;
        };

        let stem = canonical_file
            .file_stem()
            .and_then(|s| s.to_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| cfg.name.clone());

        if let Ok(persona) = Persona::compile(&stem, cfg) {
            if seen_ids.insert(persona.id.clone()) {
                loaded.push(persona);
            }
        }
    }

    if loaded.is_empty() {
        // Fallback to in-memory built-ins if user deleted all JSON files.
        for (slug, cfg) in builtin_personas() {
            if let Ok(p) = Persona::compile(slug, cfg) {
                loaded.push(p);
            }
        }
    }

    loaded.sort_by_key(|a| a.config.name.to_lowercase());
    Ok(loaded)
}

/// Shared blocked-link regex rejecting ads, auth traps, tracking redirects, and file downloads.
const DEFAULT_BLOCKED_REGEX: &str = r"(?i)(^mailto:|^javascript:|^tel:|^data:|/login|/signin|/sign-in|/logout|/signout|/register|/signup|/account|/checkout|/cart|/oauth|/auth/|doubleclick\.net|googleadservices\.com|googlesyndication\.com|adservice\.|adclick|bing\.com/aclick|duckduckgo\.com/y\.js|\.(pdf|zip|tar|gz|rar|7z|exe|msi|dmg|pkg|deb|rpm|apk|iso|mp4|mov|mp3)(\?|$))";

/// Built-in default personas seeded on first launch.
pub fn builtin_personas() -> Vec<(&'static str, PersonaConfig)> {
    vec![
        (
            "car-enthusiast",
            PersonaConfig {
                name: "Car Enthusiast".to_string(),
                description: "Researches sports cars, tuning mods, maintenance guides, and track-day gear."
                    .to_string(),
                templates: vec![
                    "{adjective} {brand} {item} {action}".to_string(),
                    "best {item} under {price}".to_string(),
                    "{brand} {item} review".to_string(),
                    "{adjective} {item} comparison 2025".to_string(),
                    "how to upgrade {brand} {item}".to_string(),
                ],
                variables: HashMap::from([
                    (
                        "adjective".to_string(),
                        vec![
                            "reliable", "track-ready", "turbocharged", "lightweight", "daily-driver",
                            "manual", "classic", "aftermarket", "forged", "budget",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "brand".to_string(),
                        vec![
                            "Porsche", "Mazda", "Subaru", "Honda", "BMW", "Toyota", "Ford",
                            "Brembo", "Bilstein", "Michelin",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "item".to_string(),
                        vec![
                            "coilovers", "cat-back exhaust", "summer tires", "brake pads",
                            "sports coupe", "hot hatch", "intake kit", "OBD2 scanner",
                            "torque wrench", "dash cam",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "action".to_string(),
                        vec![
                            "review", "dyno test", "install guide", "buyers guide", "reliability",
                            "long term test", "forum discussion", "specs",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "price".to_string(),
                        vec!["$300", "$500", "$1000", "$15000", "$25000", "$40000"]
                            .into_iter()
                            .map(String::from)
                            .collect(),
                    ),
                ]),
                seed_urls: vec![
                    "https://duckduckgo.com/".to_string(),
                    "https://www.bing.com/".to_string(),
                    "https://en.wikipedia.org/wiki/Sports_car".to_string(),
                ],
                allowed_link_regex: r"^https://[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}/.{2,}$".to_string(),
                blocked_link_regex: DEFAULT_BLOCKED_REGEX.to_string(),
            },
        ),
        (
            "window-shopper",
            PersonaConfig {
                name: "Window Shopper".to_string(),
                description: "Compares everyday consumer gear, home essentials, apparel, and seasonal deals."
                    .to_string(),
                templates: vec![
                    "best {adjective} {item} under {price}".to_string(),
                    "{brand} {item} review".to_string(),
                    "{adjective} {item} {action}".to_string(),
                    "top rated {brand} {item} for home".to_string(),
                    "{item} buying guide {price}".to_string(),
                ],
                variables: HashMap::from([
                    (
                        "adjective".to_string(),
                        vec![
                            "minimalist", "durable", "portable", "compact", "ergonomic",
                            "insulated", "waterproof", "wireless", "eco-friendly", "everyday",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "brand".to_string(),
                        vec![
                            "Patagonia", "Sony", "Breville", "Anker", "Yeti", "Seiko", "OXO",
                            "Bose", "Allbirds", "Lodge",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "item".to_string(),
                        vec![
                            "espresso machine", "travel backpack", "noise cancelling headphones",
                            "cast iron skillet", "desk lamp", "running shoes", "air purifier",
                            "insulated mug", "carry-on luggage", "electric kettle",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "action".to_string(),
                        vec![
                            "comparison", "pros and cons", "review", "alternatives", "deals",
                            "worth it", "sizing guide", "best sellers",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "price".to_string(),
                        vec!["$50", "$100", "$150", "$250", "$500"]
                            .into_iter()
                            .map(String::from)
                            .collect(),
                    ),
                ]),
                seed_urls: vec![
                    "https://duckduckgo.com/".to_string(),
                    "https://www.bing.com/".to_string(),
                    "https://en.wikipedia.org/wiki/Consumer_electronics".to_string(),
                ],
                allowed_link_regex: r"^https://[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}/.{2,}$".to_string(),
                blocked_link_regex: DEFAULT_BLOCKED_REGEX.to_string(),
            },
        ),
        (
            "pc-gamer",
            PersonaConfig {
                name: "PC Gamer".to_string(),
                description: "Tracks GPU benchmarks, mechanical keyboards, indie releases, and PC builds."
                    .to_string(),
                templates: vec![
                    "best {item} under {price}".to_string(),
                    "{brand} {item} {action}".to_string(),
                    "{adjective} {item} review".to_string(),
                    "{adjective} PC build {price} benchmarks".to_string(),
                    "{brand} {item} vs alternatives".to_string(),
                ],
                variables: HashMap::from([
                    (
                        "adjective".to_string(),
                        vec![
                            "1440p", "4K", "low-latency", "silent", "small form factor",
                            "high-refresh", "OLED", "tactile", "mid-range", "competitive",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "brand".to_string(),
                        vec![
                            "AMD", "NVIDIA", "Noctua", "Corsair", "Logitech", "Keychron",
                            "ASUS", "MSI", "Fractal Design", "SteelSeries",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "item".to_string(),
                        vec![
                            "graphics card", "gaming monitor", "mechanical keyboard",
                            "wireless mouse", "NVMe SSD", "CPU cooler", "PC case",
                            "gaming headset", "power supply", "motherboard",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "action".to_string(),
                        vec![
                            "benchmark", "review", "teardown", "thermal test", "settings guide",
                            "fps comparison", "tier list", "build guide",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "price".to_string(),
                        vec!["$100", "$200", "$400", "$800", "$1200", "$1800"]
                            .into_iter()
                            .map(String::from)
                            .collect(),
                    ),
                ]),
                seed_urls: vec![
                    "https://duckduckgo.com/".to_string(),
                    "https://www.bing.com/".to_string(),
                    "https://en.wikipedia.org/wiki/PC_game".to_string(),
                ],
                allowed_link_regex: r"^https://[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}/.{2,}$".to_string(),
                blocked_link_regex: DEFAULT_BLOCKED_REGEX.to_string(),
            },
        ),
        (
            "home-gardener",
            PersonaConfig {
                name: "Home Gardener".to_string(),
                description: "Explores heirloom vegetables, composting, native perennials, and patio gardening."
                    .to_string(),
                templates: vec![
                    "how to grow {adjective} {item} {action}".to_string(),
                    "best {item} under {price}".to_string(),
                    "{brand} {item} review".to_string(),
                    "{adjective} {item} companion planting guide".to_string(),
                    "organic {item} soil care {action}".to_string(),
                ],
                variables: HashMap::from([
                    (
                        "adjective".to_string(),
                        vec![
                            "heirloom", "drought-tolerant", "shade-loving", "perennial", "organic",
                            "raised-bed", "container", "pollinator-friendly", "cold-hardy",
                            "aromatic",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "brand".to_string(),
                        vec![
                            "Fiskars", "Felco", "Burpee", "Espoma", "Gardena", "Johnny's Seeds",
                            "Miracle-Gro", "Corona", "Dramm", "Vego Garden",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "item".to_string(),
                        vec![
                            "tomatoes", "basil", "lavender", "pruning shears", "raised garden bed",
                            "compost tumbler", "drip irrigation kit", "blueberries",
                            "native wildflowers", "strawberries",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "action".to_string(),
                        vec![
                            "from seed", "in containers", "pruning tips", "watering schedule",
                            "for beginners", "pest control", "overwintering", "harvest guide",
                        ]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                    ),
                    (
                        "price".to_string(),
                        vec!["$25", "$50", "$100", "$200", "$350"]
                            .into_iter()
                            .map(String::from)
                            .collect(),
                    ),
                ]),
                seed_urls: vec![
                    "https://duckduckgo.com/".to_string(),
                    "https://www.bing.com/".to_string(),
                    "https://en.wikipedia.org/wiki/Vegetable_farming".to_string(),
                ],
                allowed_link_regex: r"^https://[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}/.{2,}$".to_string(),
                blocked_link_regex: DEFAULT_BLOCKED_REGEX.to_string(),
            },
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    #[test]
    fn builtin_personas_compile_and_expand_cleanly() {
        let mut rng = StdRng::seed_from_u64(42);
        for (slug, cfg) in builtin_personas() {
            let persona = Persona::compile(slug, cfg).expect("built-in persona should compile");
            assert!(persona.estimated_query_count() >= 50);
            for _ in 0..25 {
                let query = persona.generate_query(&mut rng);
                assert!(!query.is_empty());
                assert!(
                    !query.contains('{') && !query.contains('}'),
                    "unexpanded placeholder in query: {query}"
                );
            }
        }
    }

    #[test]
    fn link_filter_blocks_unsafe_and_ads_and_keeps_organic() {
        let (slug, cfg) = builtin_personas().into_iter().next().unwrap();
        let persona = Persona::compile(slug, cfg).unwrap();

        let candidates = vec![
            "javascript:void(0)".to_string(),
            "mailto:test@example.com".to_string(),
            "https://example.com/login?next=/".to_string(),
            "https://example.com/manual.pdf".to_string(),
            "https://googleadservices.com/pagead/aclk?sa=L".to_string(),
            "https://duckduckgo.com/settings".to_string(),
            "https://en.wikipedia.org/wiki/Porsche_911".to_string(),
            "https://duckduckgo.com/l/?uddg=https%3A%2F%2Fjalopnik.com%2Fporsche-911-review".to_string(),
            "https://www.caranddriver.com/reviews/a1234/mazda-miata".to_string(),
            "https://user:pass@evil.example.com/path".to_string(),
        ];

        let organic = persona.filter_organic_links(
            &candidates,
            "https://duckduckgo.com/?q=porsche",
            &["duckduckgo.com", "bing.com"],
        );

        assert_eq!(
            organic,
            vec![
                "https://en.wikipedia.org/wiki/Porsche_911".to_string(),
                "https://jalopnik.com/porsche-911-review".to_string(),
                "https://www.caranddriver.com/reviews/a1234/mazda-miata".to_string(),
            ]
        );
    }

    #[test]
    fn internal_link_filter_stays_on_same_site() {
        let (slug, cfg) = builtin_personas().into_iter().next().unwrap();
        let persona = Persona::compile(slug, cfg).unwrap();

        let candidates = vec![
            "https://en.wikipedia.org/wiki/Porsche_911#History".to_string(),
            "https://en.wikipedia.org/wiki/Flat-six_engine".to_string(),
            "https://commons.wikipedia.org/wiki/Category:Porsche".to_string(),
            "https://external-site.org/article/something".to_string(),
        ];

        let internal =
            persona.filter_internal_links(&candidates, "https://en.wikipedia.org/wiki/Porsche_911");

        assert_eq!(
            internal,
            vec![
                "https://en.wikipedia.org/wiki/Flat-six_engine".to_string(),
                "https://commons.wikipedia.org/wiki/Category:Porsche".to_string(),
            ]
        );
    }

    #[test]
    fn unwrap_duckduckgo_redirect_extracts_organic_url() {
        let wrapped = "https://duckduckgo.com/l/?uddg=https%3A%2F%2Fen.wikipedia.org%2Fwiki%2FPorsche_911&rut=abc";
        assert_eq!(
            unwrap_search_redirect(wrapped),
            "https://en.wikipedia.org/wiki/Porsche_911"
        );
    }

    #[test]
    fn sanitize_persona_id_blocks_path_traversal() {
        assert_eq!(sanitize_persona_id("../../etc/passwd"), "etcpasswd");
        assert_eq!(sanitize_persona_id("Car Enthusiast!"), "car-enthusiast");
        assert_eq!(sanitize_persona_id("...///\\\\"), "persona");
    }

    #[test]
    fn seed_and_load_preserves_existing_edits() {
        let tmp = std::env::temp_dir().join(format!("algae-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);

        let (dir, personas) = seed_and_load_personas(&tmp).expect("initial seed should work");
        assert_eq!(personas.len(), 4);

        // Customize one file and verify re-seeding preserves it.
        let custom_file = dir.join("car-enthusiast.json");
        let original = fs::read_to_string(&custom_file).unwrap();
        let edited = original.replace("Car Enthusiast", "Track Day Fanatic");
        fs::write(&custom_file, edited).unwrap();

        let (_, reloaded) = seed_and_load_personas(&tmp).expect("reload should work");
        assert!(reloaded
            .iter()
            .any(|p| p.config.name == "Track Day Fanatic"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn profile_uuid_is_deterministic_and_unique_per_persona() {
        let personas: Vec<Persona> = builtin_personas()
            .into_iter()
            .map(|(s, c)| Persona::compile(s, c).unwrap())
            .collect();
        let uuids: HashSet<[u8; 16]> = personas.iter().map(|p| p.profile_uuid_bytes()).collect();
        assert_eq!(uuids.len(), personas.len());
        assert_eq!(
            personas[0].profile_uuid_bytes(),
            personas[0].profile_uuid_bytes()
        );
    }
}
