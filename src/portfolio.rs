//! Multi-site portfolio onboarding wizard (`refreshagent portfolio init` / `status`).
//!
//! Fetches the user's connected Google Search Console sites from RefreshAgent Cloud,
//! deterministically matches them against local repositories under a workspace root
//! (e.g. `~/Active_Code`), detects installed local AI CLIs, and writes one central
//! `~/.config/refreshagent/portfolio.toml` with zero dirty git working trees and
//! zero hosted LLM calls.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::Command,
};

const DEFAULT_API_URL: &str = "https://refreshagent.com";
const MAX_OVERVIEW_BYTES: u64 = 5_000_000;
const MAX_HINT_FILE_BYTES: usize = 8192;

#[derive(Debug, Clone, Deserialize)]
pub struct PortfolioOverviewResponse {
    pub summary: PortfolioSummary,
    #[serde(default)]
    pub sites: Vec<CloudSite>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PortfolioSummary {
    pub total_sites: usize,
    #[serde(default)]
    pub sites_with_approved_contract: usize,
    #[serde(default)]
    pub verified_improvements_30d: i64,
    #[serde(default)]
    pub repairs_needed: usize,
    #[serde(default)]
    pub total_clicks_28d: f64,
    #[serde(default)]
    pub total_impressions_28d: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CloudSite {
    pub site_id: i32,
    pub name: String,
    pub canonical_host: String,
    #[serde(default)]
    pub gsc_site_url: Option<String>,
    #[serde(default)]
    pub clicks_28d: Option<f64>,
    #[serde(default)]
    pub impressions_28d: Option<f64>,
    #[serde(default)]
    pub traffic_period: Option<String>,
    #[serde(default)]
    pub contract_version: i32,
    #[serde(default)]
    pub contract_approved: bool,
    #[serde(default)]
    pub repairs_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LocalPoolConfig {
    /// Local coding-agent adapter: "codex" | "claude" | "antigravity"
    pub adapter: String,
    /// Optional explicit executable path on this machine (never supplied by Cloud).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
}

fn default_max_concurrent() -> usize {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PortfolioManifest {
    pub version: u32,
    pub generated_at: String,
    pub api_url: String,
    pub workspace_root: String,
    #[serde(default)]
    pub detected_agents: Vec<String>,
    /// Present only after the user approved recurring runs on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<ScheduleConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pools: BTreeMap<String, LocalPoolConfig>,
    #[serde(default)]
    pub sites: Vec<MappedSite>,
}

/// Local consent for unattended runs. Cloud decides what is due inside these limits, but
/// cannot add a site, add a pool or change how work is delivered.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScheduleConfig {
    pub approved_at: String,
    pub delivery: String,
    pub timeout_minutes: u64,
    #[serde(default)]
    pub paused: bool,
    pub sites: Vec<i32>,
    pub pools: Vec<String>,
    /// Start nothing when the disk has less free space than this. 0 turns the check off.
    #[serde(default = "default_min_free_gb")]
    pub min_free_gb: u64,
}

pub fn default_min_free_gb() -> u64 {
    10
}

pub fn validate_delivery(delivery: &str) -> Result<()> {
    if !["autopilot", "review", "commit", "pull_request"].contains(&delivery) {
        bail!("--delivery must be one of: autopilot, review, commit, pull_request");
    }
    Ok(())
}

impl PortfolioManifest {
    pub fn load(path: Option<PathBuf>) -> Result<(PathBuf, Self)> {
        let path = match path {
            Some(p) => p,
            None => default_portfolio_path()?,
        };
        let raw = fs::read_to_string(&path).with_context(|| {
            format!(
                "No portfolio manifest at {}. Run `refreshagent setup` first.",
                path.display()
            )
        })?;
        let manifest = toml::from_str(&raw)
            .with_context(|| format!("Invalid portfolio manifest at {}", path.display()))?;
        Ok((path, manifest))
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, toml::to_string_pretty(self)?)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MappedSite {
    pub site_id: i32,
    pub canonical_host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gsc_site_url: Option<String>,
    pub local_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    pub detected_stack: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_test_cmd: Option<String>,
    pub match_reason: String,
    /// Extra Claude Code tool rules for runs on this site, such as `Bash(cargo test *)`.
    /// Only the user adds these, on this machine. Cloud cannot supply them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tools: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LocalRepoCandidate {
    pub dir_name: String,
    pub path: PathBuf,
    pub git_remote_repo: Option<String>,
    pub default_branch: Option<String>,
    pub detected_stack: String,
    pub suggested_test_cmd: Option<String>,
    pub hint_text_lower: String,
    pub cname_host: Option<String>,
}

#[derive(Debug, Clone)]
pub struct InitOptions {
    pub root: PathBuf,
    pub output: Option<PathBuf>,
    pub api_url: Option<String>,
    pub exclude: Vec<String>,
    pub yes: bool,
    pub dry_run: bool,
}

pub fn default_config_dir() -> Result<PathBuf> {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME") {
        let p = PathBuf::from(xdg);
        if !p.as_os_str().is_empty() {
            return Ok(p.join("refreshagent"));
        }
    }
    let home = env::var_os("HOME").context("HOME environment variable is not set")?;
    Ok(PathBuf::from(home).join(".config").join("refreshagent"))
}

pub fn default_portfolio_path() -> Result<PathBuf> {
    Ok(default_config_dir()?.join("portfolio.toml"))
}

pub fn default_env_path() -> Result<PathBuf> {
    Ok(default_config_dir()?.join("env"))
}

pub fn parse_env_file(contents: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let mut val = v.trim().to_string();
        if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            val = val[1..val.len() - 1].to_string();
        }
        if !key.is_empty() && !val.is_empty() {
            map.insert(key.to_string(), val);
        }
    }
    map
}

pub(crate) fn load_credentials(
    api_url_override: Option<&str>,
    yes: bool,
    dry_run: bool,
) -> Result<(String, String)> {
    let env_path = default_env_path()?;
    let file_vars = fs::read_to_string(&env_path)
        .ok()
        .map(|s| parse_env_file(&s))
        .unwrap_or_default();

    let api_url = api_url_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            env::var("REFRESHAGENT_API_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            env::var("REFRESHAGENT_URL")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| file_vars.get("REFRESHAGENT_API_URL").cloned())
        .or_else(|| file_vars.get("REFRESHAGENT_URL").cloned())
        .unwrap_or_else(|| DEFAULT_API_URL.to_string());

    let api_url = api_url.trim_end_matches('/').to_string();

    if let Some(key) = env::var("REFRESHAGENT_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| file_vars.get("REFRESHAGENT_API_KEY").cloned())
    {
        return Ok((api_url, key));
    }

    if yes || !io::stdin().is_terminal() {
        bail!(
            "No REFRESHAGENT_API_KEY found in environment or {}. Set REFRESHAGENT_API_KEY or run interactively.",
            env_path.display()
        );
    }

    println!("RefreshAgent Portfolio Wizard");
    println!("Generate an API key at: {api_url}/app/settings");
    print!("Paste your REFRESHAGENT_API_KEY: ");
    io::stdout().flush()?;
    let mut entered = String::new();
    io::stdin().read_line(&mut entered)?;
    let key = entered.trim().to_string();
    if key.is_empty() {
        bail!("API key cannot be empty.");
    }

    if !dry_run {
        store_credentials(&api_url, &key)?;
        println!("Saved credentials to {} (chmod 600).", env_path.display());
    }

    Ok((api_url, key))
}

/// True when a background service, which does not see your shell variables, will sign in
/// with this same key. An older saved key must not be left for the service to use.
pub fn credentials_stored(key: &str) -> bool {
    default_env_path()
        .and_then(|p| Ok(fs::read_to_string(p)?))
        .is_ok_and(|raw| {
            parse_env_file(&raw)
                .get("REFRESHAGENT_API_KEY")
                .is_some_and(|saved| saved == key)
        })
}

/// Save the key with owner-only access, keeping any other settings already in the file.
pub fn store_credentials(api_url: &str, key: &str) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if [api_url, key].iter().any(|v| v.contains(['"', '\n', '\r'])) {
        bail!("API URL or key contains unsupported characters.");
    }
    let path = default_env_path()?;
    fs::create_dir_all(path.parent().context("Invalid config path")?)?;
    let mut body: String = fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter(|l| {
            let name = l.trim().trim_start_matches("export ").trim();
            !name.starts_with("REFRESHAGENT_API_KEY=") && !name.starts_with("REFRESHAGENT_API_URL=")
        })
        .map(|l| format!("{l}\n"))
        .collect();
    body.push_str(&format!(
        "REFRESHAGENT_API_URL=\"{api_url}\"\nREFRESHAGENT_API_KEY=\"{key}\"\n"
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(body.as_bytes())?;
    Ok(())
}

pub(crate) fn fetch_portfolio_overview(
    api_url: &str,
    api_key: &str,
) -> Result<PortfolioOverviewResponse> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()?;

    let endpoint = format!("{api_url}/api/external-agent/portfolio-overview");
    let response = client
        .get(&endpoint)
        .header("X-API-Key", api_key)
        .header("X-RefreshAgent-Client", "refreshagent-oss")
        .header("X-RefreshAgent-Client-Version", env!("CARGO_PKG_VERSION"))
        .send()
        .with_context(|| format!("Failed connecting to {endpoint}"))?;

    if !response.status().is_success() {
        bail!(
            "RefreshAgent API returned HTTP {} from {endpoint}. Check your API key.",
            response.status()
        );
    }

    let mut bytes = Vec::new();
    response
        .take(MAX_OVERVIEW_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_OVERVIEW_BYTES {
        bail!("Portfolio overview response exceeded safety limit.");
    }

    serde_json::from_slice(&bytes).context("Failed parsing portfolio overview JSON")
}

fn normalize_token(input: &str) -> String {
    input
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn read_prefix(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let mut buf = vec![0u8; MAX_HINT_FILE_BYTES];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn parse_git_remote_repo(dir: &Path) -> Option<String> {
    let cfg = read_prefix(&dir.join(".git/config"))?;
    for line in cfg.lines() {
        let t = line.trim();
        if let Some(url) = t.strip_prefix("url = ") {
            let trimmed = url.trim().trim_end_matches(".git");
            let repo = trimmed
                .rsplit(['/', ':'])
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if repo.is_some() {
                return repo.map(str::to_string);
            }
        }
    }
    None
}

fn detect_default_branch(dir: &Path) -> Option<String> {
    let head = fs::read_to_string(dir.join(".git/HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_string)
}

/// Runs in a fresh worktree, so dependencies must be installed first.
fn node_test_cmd(dir: &Path) -> Option<String> {
    let package: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("package.json")).ok()?).ok()?;
    package["scripts"]["build"].as_str()?;
    let cmd = if dir.join("pnpm-lock.yaml").exists() {
        "pnpm install --frozen-lockfile && pnpm run build"
    } else if dir.join("yarn.lock").exists() {
        "yarn install --immutable && yarn build"
    } else if dir.join("bun.lock").exists() || dir.join("bun.lockb").exists() {
        "bun install --frozen-lockfile && bun run build"
    } else if dir.join("package-lock.json").exists() {
        "npm ci && npm run build"
    } else {
        "npm install --no-package-lock && npm run build"
    };
    Some(cmd.into())
}

fn detect_stack(dir: &Path) -> (String, Option<String>) {
    let has = |names: &[&str]| names.iter().any(|n| dir.join(n).exists());
    if has(&["Cargo.toml"]) {
        ("rust".into(), Some("cargo test".into()))
    } else if has(&["astro.config.mjs", "astro.config.ts", "astro.config.js"]) {
        ("astro".into(), node_test_cmd(dir))
    } else if has(&["next.config.mjs", "next.config.ts", "next.config.js"]) {
        ("nextjs".into(), node_test_cmd(dir))
    } else if has(&["package.json"]) {
        ("node".into(), node_test_cmd(dir))
    } else if has(&["pyproject.toml", "requirements.txt"]) {
        ("python".into(), Some("pytest".into()))
    } else if has(&["index.html", "public/index.html"]) {
        ("static".into(), None)
    } else {
        ("unknown".into(), None)
    }
}

/// Read the facts about one repository that matching and validation need.
pub fn inspect_repo(path: &Path) -> Result<LocalRepoCandidate> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .with_context(|| format!("Unusable repository path: {}", path.display()))?;
    let cname_host = read_prefix(&path.join("CNAME"))
        .or_else(|| read_prefix(&path.join("public/CNAME")))
        .and_then(|s| s.lines().next().map(str::trim).map(str::to_ascii_lowercase))
        .map(|h| h.strip_prefix("www.").unwrap_or(&h).to_string())
        .filter(|s| !s.is_empty());

    let mut hints = String::new();
    for rel in [
        "SITE_GROWTH_PROFILE.yaml",
        "AGENTS.md",
        "README.md",
        "package.json",
        "astro.config.mjs",
        "astro.config.ts",
        "next.config.mjs",
        "next.config.ts",
        "wrangler.toml",
        "wrangler.jsonc",
        "Cargo.toml",
    ] {
        if let Some(txt) = read_prefix(&path.join(rel)) {
            hints.push('\n');
            hints.push_str(&txt.to_ascii_lowercase());
        }
    }

    let (detected_stack, suggested_test_cmd) = detect_stack(path);
    Ok(LocalRepoCandidate {
        dir_name: name.to_string(),
        path: path.to_path_buf(),
        git_remote_repo: parse_git_remote_repo(path),
        default_branch: detect_default_branch(path),
        detected_stack,
        suggested_test_cmd,
        hint_text_lower: hints,
        cname_host,
    })
}

pub fn scan_workspace(root: &Path) -> Result<Vec<LocalRepoCandidate>> {
    if !root.is_dir() {
        bail!(
            "Workspace root does not exist or is not a directory: {}",
            root.display()
        );
    }

    let mut candidates = Vec::new();
    let entries = fs::read_dir(root)
        .with_context(|| format!("Failed reading workspace directory {}", root.display()))?;

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with('.') || matches!(name, "node_modules" | "target" | "dist" | "build") {
            continue;
        }

        candidates.push(inspect_repo(&path)?);
    }

    candidates.sort_by(|a, b| a.dir_name.cmp(&b.dir_name));
    Ok(candidates)
}

pub fn match_site_to_repo<'a>(
    site: &CloudSite,
    candidates: &'a [LocalRepoCandidate],
) -> Option<(&'a LocalRepoCandidate, &'static str)> {
    let host = site.canonical_host.trim().to_ascii_lowercase();
    let host_no_www = host.strip_prefix("www.").unwrap_or(&host);
    let apex = host_no_www.split('.').next().unwrap_or(host_no_www);
    let norm_host = normalize_token(host_no_www);
    let norm_apex = normalize_token(apex);

    let mut best: Option<(u32, &'a LocalRepoCandidate, &'static str)> = None;

    for cand in candidates {
        let dir_lower = cand.dir_name.to_ascii_lowercase();
        let norm_dir = normalize_token(&cand.dir_name);
        let norm_remote = cand
            .git_remote_repo
            .as_deref()
            .map(normalize_token)
            .unwrap_or_default();

        let scored = if cand.cname_host.as_deref() == Some(host_no_www) {
            Some((100, "exact CNAME match"))
        } else if dir_lower == host_no_www || norm_dir == norm_host || norm_remote == norm_host {
            Some((98, "exact domain folder/repo match"))
        } else if !norm_apex.is_empty() && (norm_dir == norm_apex || norm_remote == norm_apex) {
            Some((90, "exact site name match"))
        } else if cand.hint_text_lower.contains(host_no_www) {
            Some((85, "domain found in repo config/docs"))
        } else if norm_apex.len() >= 6
            && (norm_dir.starts_with(&norm_apex) || norm_remote.starts_with(&norm_apex))
        {
            Some((70, "folder prefix match"))
        } else {
            None
        };

        if let Some((score, reason)) = scored {
            if best.is_none_or(|(b_score, _, _)| score > b_score) {
                best = Some((score, cand, reason));
            }
        }
    }

    best.map(|(_, cand, reason)| (cand, reason))
}

pub fn map_site(site: &CloudSite, repo: &LocalRepoCandidate, reason: &str) -> MappedSite {
    MappedSite {
        site_id: site.site_id,
        canonical_host: site.canonical_host.clone(),
        gsc_site_url: site.gsc_site_url.clone(),
        local_path: repo.path.display().to_string(),
        default_branch: repo.default_branch.clone(),
        detected_stack: repo.detected_stack.clone(),
        suggested_test_cmd: repo.suggested_test_cmd.clone(),
        match_reason: reason.to_string(),
        allowed_tools: vec![],
    }
}

/// Keep a mapping saved earlier, which the user may have corrected, over a new guess.
/// Only the old Node default is replaced: it could never pass in a fresh worktree.
pub fn keep_saved_mapping(saved: &MappedSite, detected: Option<&MappedSite>) -> MappedSite {
    let mut kept = saved.clone();
    if kept.suggested_test_cmd.as_deref() == Some("npm run build") {
        kept.suggested_test_cmd = node_test_cmd(Path::new(&kept.local_path));
    } else if kept.suggested_test_cmd.is_none() {
        kept.suggested_test_cmd = detected
            .filter(|d| d.local_path == kept.local_path)
            .and_then(|d| d.suggested_test_cmd.clone());
    }
    kept
}

pub fn detect_local_agents() -> Vec<String> {
    let mut found = Vec::new();
    for bin in ["codex", "claude", "agy", "cursor", "grok"] {
        let ok = Command::new("which")
            .arg(bin)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            found.push(bin.to_string());
        }
    }
    found
}

fn fmt_clicks(clicks: Option<f64>, impr: Option<f64>) -> String {
    match (clicks, impr) {
        (Some(c), Some(i)) => format!("{:.0} clicks / {:.0} impr", c, i),
        (Some(c), None) => format!("{:.0} clicks", c),
        _ => "unsynced".to_string(),
    }
}

pub fn run_init(opts: InitOptions) -> Result<()> {
    let workspace_root = fs::canonicalize(&opts.root)
        .with_context(|| format!("Cannot resolve workspace root: {}", opts.root.display()))?;
    let output_path = match opts.output {
        Some(p) => p,
        None => default_portfolio_path()?,
    };

    let (api_url, api_key) = load_credentials(opts.api_url.as_deref(), opts.yes, opts.dry_run)?;
    println!("Fetching connected Search Console sites from {api_url}...");
    let overview = fetch_portfolio_overview(&api_url, &api_key)?;
    println!(
        "Found {} connected site(s) ({:.0} clicks / {:.0} impr in latest snapshot).",
        overview.summary.total_sites,
        overview.summary.total_clicks_28d,
        overview.summary.total_impressions_28d
    );

    println!(
        "Scanning local repositories under {}...",
        workspace_root.display()
    );
    let candidates = scan_workspace(&workspace_root)?;
    let detected_agents = detect_local_agents();

    let exclude_set: BTreeSet<String> = opts
        .exclude
        .iter()
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let saved = PortfolioManifest::load(Some(output_path.clone()))
        .ok()
        .map(|(_, m)| m);
    let saved_sites = saved.as_ref().map(|m| m.sites.clone()).unwrap_or_default();

    struct MatchRow {
        site: CloudSite,
        mapped: MappedSite,
        selected: bool,
    }

    let mut matched_rows: Vec<MatchRow> = Vec::new();
    let mut unmatched_sites: Vec<CloudSite> = Vec::new();

    for site in overview.sites {
        let host_lower = site.canonical_host.to_ascii_lowercase();
        let excluded = exclude_set.contains(&host_lower);
        if let Some((cand, reason)) = match_site_to_repo(&site, &candidates) {
            let detected = map_site(&site, cand, reason);
            matched_rows.push(MatchRow {
                mapped: match saved_sites.iter().find(|s| s.site_id == site.site_id) {
                    Some(saved) => keep_saved_mapping(saved, Some(&detected)),
                    None => detected,
                },
                site,
                selected: !excluded,
            });
        } else {
            unmatched_sites.push(site);
        }
    }

    println!();
    println!(
        "Matched {} of {} site(s) to local repos:",
        matched_rows.len(),
        matched_rows.len() + unmatched_sites.len()
    );
    for (idx, row) in matched_rows.iter().enumerate() {
        let mark = if row.selected { "x" } else { " " };
        println!(
            "  {:>2}. [{}] {:<30} -> {} ({}, {}, {})",
            idx + 1,
            mark,
            row.mapped.canonical_host,
            row.mapped.local_path,
            row.mapped.detected_stack,
            fmt_clicks(row.site.clicks_28d, row.site.impressions_28d),
            row.mapped.match_reason
        );
    }

    if !unmatched_sites.is_empty() {
        println!();
        println!(
            "Unmatched sites ({} — skipped unless mapped later):",
            unmatched_sites.len()
        );
        for s in unmatched_sites.iter().take(10) {
            println!(
                "  - {:<32} ({})",
                s.canonical_host,
                fmt_clicks(s.clicks_28d, s.impressions_28d)
            );
        }
        if unmatched_sites.len() > 10 {
            println!("  ... and {} more", unmatched_sites.len() - 10);
        }
    }

    if !opts.yes && io::stdin().is_terminal() && !matched_rows.is_empty() {
        println!();
        print!(
            "Press Enter to accept selected sites, or enter comma-separated numbers to toggle (e.g. 1,4): "
        );
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        for tok in line.split(',') {
            if let Ok(n) = tok.trim().parse::<usize>() {
                if n >= 1 && n <= matched_rows.len() {
                    matched_rows[n - 1].selected = !matched_rows[n - 1].selected;
                }
            }
        }
    }

    let selected_sites: Vec<MappedSite> = matched_rows
        .iter()
        .filter(|r| r.selected)
        .map(|r| r.mapped.clone())
        .collect();

    let manifest = PortfolioManifest {
        version: 1,
        generated_at: Utc::now().to_rfc3339(),
        api_url: api_url.clone(),
        workspace_root: workspace_root.display().to_string(),
        detected_agents: detected_agents.clone(),
        schedule: saved.as_ref().and_then(|m| m.schedule.clone()),
        pools: saved.map(|m| m.pools).unwrap_or_default(),
        sites: selected_sites,
    };

    println!();
    println!(
        "Detected local AI CLIs on PATH: {}",
        if detected_agents.is_empty() {
            "none".to_string()
        } else {
            detected_agents.join(", ")
        }
    );

    if opts.dry_run {
        println!(
            "Dry run complete — would write {} mapped site(s) to {} (0 git repos modified).",
            manifest.sites.len(),
            output_path.display()
        );
    } else {
        manifest.save(&output_path)?;
        println!(
            "Wrote {} mapped site(s) to {} (0 git repos modified).",
            manifest.sites.len(),
            output_path.display()
        );
    }

    println!();
    println!("Next steps:");
    println!("  1. Set up recurring runs: refreshagent setup");
    println!("  2. Review & approve site contracts + AI pools: {api_url}/app/today");
    println!("  3. Connect MCP once in Codex / Claude Code / ChatGPT: {api_url}/mcp");

    Ok(())
}

pub fn set_paused(path: Option<PathBuf>, paused: bool) -> Result<()> {
    let (path, mut manifest) = PortfolioManifest::load(path)?;
    let schedule = manifest
        .schedule
        .as_mut()
        .context("Recurring runs are not set up. Run `refreshagent setup` first.")?;
    schedule.paused = paused;
    manifest.save(&path)?;
    println!(
        "{}",
        if paused {
            "Paused. A run that has already started will finish."
        } else {
            "Resumed. Due work starts at the next check."
        }
    );
    Ok(())
}

pub fn run_status(path_override: Option<PathBuf>) -> Result<()> {
    let (path, manifest) = PortfolioManifest::load(path_override)?;
    println!("RefreshAgent Portfolio Manifest: {}", path.display());
    println!("API: {}", manifest.api_url);
    println!("Workspace: {}", manifest.workspace_root);
    println!(
        "Detected local AI CLIs: {}",
        if manifest.detected_agents.is_empty() {
            "none".to_string()
        } else {
            manifest.detected_agents.join(", ")
        }
    );
    println!("Mapped sites ({}):", manifest.sites.len());
    for s in &manifest.sites {
        let exists = Path::new(&s.local_path).is_dir();
        println!(
            "  - [site_id={:>4}] {:<28} -> {} ({}, {})",
            s.site_id,
            s.canonical_host,
            s.local_path,
            s.detected_stack,
            if exists { "ok" } else { "MISSING" }
        );
    }
    print_readiness(&path, &manifest);
    Ok(())
}

pub fn print_readiness(path: &Path, manifest: &PortfolioManifest) {
    println!();
    let Some(schedule) = &manifest.schedule else {
        println!("Recurring runs: not set up. Run `refreshagent setup`.");
        return;
    };
    println!(
        "Recurring runs: {} | delivery: {} | background timer: {}",
        if schedule.paused {
            "paused"
        } else {
            "approved"
        },
        schedule.delivery,
        if crate::service::portfolio_active() {
            "active"
        } else {
            "NOT RUNNING (use `refreshagent portfolio service install`)"
        }
    );
    for slug in &schedule.pools {
        let state = match manifest.pools.get(slug) {
            None => "NOT MAPPED".to_string(),
            Some(cfg) => match crate::fleet::resolve_local_executable(cfg) {
                Ok(p) => p.display().to_string(),
                Err(e) => format!("NOT READY: {e}"),
            },
        };
        println!("  pool {slug}: {state}");
    }
    for id in &schedule.sites {
        let Some(site) = manifest.sites.iter().find(|s| s.site_id == *id) else {
            println!("  site {id}: NOT MAPPED");
            continue;
        };
        let state = match crate::fleet::local_blocker(site, None, true) {
            Ok(None) => "ready".to_string(),
            Ok(Some(reason)) => format!("waiting: {reason}"),
            Err(e) => format!("waiting: {e:#}"),
        };
        println!("  {}: {state}", site.canonical_host);
    }
    if let Some(tick) = fs::read(crate::fleet::tick_state_path(path))
        .ok()
        .and_then(|raw| serde_json::from_slice::<crate::fleet::TickState>(&raw).ok())
    {
        println!(
            "Last check: {} ({})",
            tick.checked_at,
            if tick.ok { "ok" } else { "ERRORS" }
        );
        for line in tick.results {
            println!("  {line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_env_file_with_quotes_and_exports() {
        let parsed = parse_env_file(
            "# comment\nexport REFRESHAGENT_API_URL=\"https://refreshagent.com\"\nREFRESHAGENT_API_KEY='ra_live_123'\n",
        );
        assert_eq!(
            parsed.get("REFRESHAGENT_API_URL").map(String::as_str),
            Some("https://refreshagent.com")
        );
        assert_eq!(
            parsed.get("REFRESHAGENT_API_KEY").map(String::as_str),
            Some("ra_live_123")
        );
    }

    #[test]
    fn matches_sites_deterministically_by_folder_cname_and_docs() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        // 1. Exact folder name match
        let d1 = root.join("winchesteruk");
        fs::create_dir_all(&d1).unwrap();
        fs::write(
            d1.join("Cargo.toml"),
            "[package]\nname = \"winchesteruk\"\n",
        )
        .unwrap();

        // 2. Non-obvious folder name matched via README domain hint
        let d2 = root.join("spain-driving-theory");
        fs::create_dir_all(&d2).unwrap();
        fs::write(
            d2.join("README.md"),
            "# DGT Test\nLive at https://dgttestinenglish.com\n",
        )
        .unwrap();
        fs::write(d2.join("package.json"), "{\"name\":\"dgt\"}").unwrap();

        // 3. CNAME exact match
        let d3 = root.join("custom-folder");
        fs::create_dir_all(&d3).unwrap();
        fs::write(d3.join("CNAME"), "snorkelforecast.com\n").unwrap();

        let candidates = scan_workspace(root).unwrap();
        assert_eq!(candidates.len(), 3);

        let s1 = CloudSite {
            site_id: 732,
            name: "winchesteruk.com".into(),
            canonical_host: "winchesteruk.com".into(),
            gsc_site_url: Some("sc-domain:winchesteruk.com".into()),
            clicks_28d: Some(129.0),
            impressions_28d: Some(11252.0),
            traffic_period: None,
            contract_version: 0,
            contract_approved: false,
            repairs_count: 0,
        };
        let (m1, r1) = match_site_to_repo(&s1, &candidates).unwrap();
        assert_eq!(m1.dir_name, "winchesteruk");
        assert_eq!(m1.detected_stack, "rust");
        assert_eq!(r1, "exact site name match");

        let s2 = CloudSite {
            site_id: 404,
            name: "dgttestinenglish.com".into(),
            canonical_host: "dgttestinenglish.com".into(),
            gsc_site_url: None,
            clicks_28d: Some(1.0),
            impressions_28d: Some(424.0),
            traffic_period: None,
            contract_version: 0,
            contract_approved: false,
            repairs_count: 0,
        };
        let (m2, r2) = match_site_to_repo(&s2, &candidates).unwrap();
        assert_eq!(m2.dir_name, "spain-driving-theory");
        assert_eq!(r2, "domain found in repo config/docs");

        let s3 = CloudSite {
            site_id: 1,
            name: "snorkelforecast.com".into(),
            canonical_host: "snorkelforecast.com".into(),
            gsc_site_url: None,
            clicks_28d: Some(852.0),
            impressions_28d: Some(35548.0),
            traffic_period: None,
            contract_version: 0,
            contract_approved: false,
            repairs_count: 0,
        };
        let (m3, r3) = match_site_to_repo(&s3, &candidates).unwrap();
        assert_eq!(m3.dir_name, "custom-folder");
        assert_eq!(r3, "exact CNAME match");
    }

    #[test]
    fn manifest_round_trips_cleanly_as_toml() {
        let m = PortfolioManifest {
            version: 1,
            generated_at: "2026-12-15T20:00:00Z".into(),
            api_url: "https://refreshagent.com".into(),
            workspace_root: "/home/dunc/Active_Code".into(),
            detected_agents: vec!["codex".into(), "claude".into()],
            schedule: Some(ScheduleConfig {
                approved_at: "2026-12-18T20:00:00Z".into(),
                delivery: "review".into(),
                timeout_minutes: 30,
                paused: false,
                sites: vec![732],
                pools: vec!["codex".into()],
                min_free_gb: 10,
            }),
            pools: BTreeMap::from([(
                "codex".to_string(),
                LocalPoolConfig {
                    adapter: "codex".into(),
                    executable: None,
                    max_concurrent: 1,
                },
            )]),
            sites: vec![MappedSite {
                site_id: 732,
                canonical_host: "winchesteruk.com".into(),
                gsc_site_url: Some("sc-domain:winchesteruk.com".into()),
                local_path: "/home/dunc/Active_Code/winchesteruk".into(),
                default_branch: Some("main".into()),
                detected_stack: "rust".into(),
                suggested_test_cmd: Some("cargo test".into()),
                match_reason: "exact site name match".into(),
                allowed_tools: vec!["Bash(cargo test *)".into()],
            }],
        };
        let raw = toml::to_string_pretty(&m).unwrap();
        let parsed: PortfolioManifest = toml::from_str(&raw).unwrap();
        assert_eq!(m, parsed);
    }

    #[test]
    fn manifest_written_before_schedules_existed_still_loads() {
        let old = "version = 1\ngenerated_at = \"x\"\napi_url = \"https://refreshagent.com\"\nworkspace_root = \"/w\"\n";
        let parsed: PortfolioManifest = toml::from_str(old).unwrap();
        assert!(parsed.schedule.is_none() && parsed.pools.is_empty());
    }

    #[test]
    fn node_validation_installs_dependencies_and_replaces_the_old_default() {
        let tmp = tempdir().unwrap();
        fs::write(
            tmp.path().join("package.json"),
            r#"{"scripts":{"build":"astro build"}}"#,
        )
        .unwrap();
        fs::write(tmp.path().join("package-lock.json"), "{}").unwrap();
        let expected = Some("npm ci && npm run build".to_string());
        assert_eq!(detect_stack(tmp.path()).1, expected);

        let mut saved = MappedSite {
            site_id: 1,
            canonical_host: "example.com".into(),
            gsc_site_url: None,
            local_path: tmp.path().display().to_string(),
            default_branch: Some("main".into()),
            detected_stack: "node".into(),
            suggested_test_cmd: Some("npm run build".into()),
            match_reason: "x".into(),
            allowed_tools: vec![],
        };
        assert_eq!(
            keep_saved_mapping(&saved, None).suggested_test_cmd,
            expected
        );
        saved.suggested_test_cmd = Some("make check".into());
        assert_eq!(keep_saved_mapping(&saved, None), saved);

        // Without a build script there is nothing we can honestly call validation.
        fs::write(tmp.path().join("package.json"), "{}").unwrap();
        assert_eq!(detect_stack(tmp.path()).1, None);
    }
}
