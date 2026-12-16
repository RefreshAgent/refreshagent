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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pools: BTreeMap<String, LocalPoolConfig>,
    #[serde(default)]
    pub sites: Vec<MappedSite>,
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
        if let Some(parent) = env_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = format!("REFRESHAGENT_API_URL=\"{api_url}\"\nREFRESHAGENT_API_KEY=\"{key}\"\n");
        fs::write(&env_path, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600))?;
        }
        println!("Saved credentials to {} (chmod 600).", env_path.display());
    }

    Ok((api_url, key))
}

fn fetch_portfolio_overview(api_url: &str, api_key: &str) -> Result<PortfolioOverviewResponse> {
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

fn detect_stack(dir: &Path) -> (String, Option<String>) {
    if dir.join("Cargo.toml").exists() {
        return ("rust".to_string(), Some("cargo test".to_string()));
    }
    if dir.join("astro.config.mjs").exists()
        || dir.join("astro.config.ts").exists()
        || dir.join("astro.config.js").exists()
    {
        return ("astro".to_string(), Some("npm run build".to_string()));
    }
    if dir.join("next.config.mjs").exists()
        || dir.join("next.config.ts").exists()
        || dir.join("next.config.js").exists()
    {
        return ("nextjs".to_string(), Some("npm run build".to_string()));
    }
    if dir.join("package.json").exists() {
        return ("node".to_string(), Some("npm run build".to_string()));
    }
    if dir.join("pyproject.toml").exists() || dir.join("requirements.txt").exists() {
        return ("python".to_string(), Some("pytest".to_string()));
    }
    if dir.join("index.html").exists() || dir.join("public/index.html").exists() {
        return ("static".to_string(), None);
    }
    ("unknown".to_string(), None)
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

        let (detected_stack, suggested_test_cmd) = detect_stack(&path);
        candidates.push(LocalRepoCandidate {
            dir_name: name.to_string(),
            path: path.clone(),
            git_remote_repo: parse_git_remote_repo(&path),
            default_branch: detect_default_branch(&path),
            detected_stack,
            suggested_test_cmd,
            hint_text_lower: hints,
            cname_host,
        });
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
            matched_rows.push(MatchRow {
                mapped: MappedSite {
                    site_id: site.site_id,
                    canonical_host: site.canonical_host.clone(),
                    gsc_site_url: site.gsc_site_url.clone(),
                    local_path: cand.path.display().to_string(),
                    default_branch: cand.default_branch.clone(),
                    detected_stack: cand.detected_stack.clone(),
                    suggested_test_cmd: cand.suggested_test_cmd.clone(),
                    match_reason: reason.to_string(),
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

    let existing_pools = fs::read_to_string(&output_path)
        .ok()
        .and_then(|raw| toml::from_str::<PortfolioManifest>(&raw).ok())
        .map(|m| m.pools)
        .unwrap_or_default();

    let manifest = PortfolioManifest {
        version: 1,
        generated_at: Utc::now().to_rfc3339(),
        api_url: api_url.clone(),
        workspace_root: workspace_root.display().to_string(),
        detected_agents: detected_agents.clone(),
        pools: existing_pools,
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
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let rendered = toml::to_string_pretty(&manifest)?;
        let tmp = output_path.with_extension("toml.tmp");
        fs::write(&tmp, rendered)?;
        fs::rename(&tmp, &output_path)?;
        println!(
            "Wrote {} mapped site(s) to {} (0 git repos modified).",
            manifest.sites.len(),
            output_path.display()
        );
    }

    println!();
    println!("Next steps:");
    println!("  1. Review & approve site contracts + AI pools: {api_url}/app/today");
    println!("  2. Connect MCP once in Codex / Claude Code / ChatGPT: {api_url}/mcp");
    println!("  3. Check status anytime: refreshagent portfolio status");

    Ok(())
}

pub fn run_status(path_override: Option<PathBuf>) -> Result<()> {
    let path = match path_override {
        Some(p) => p,
        None => default_portfolio_path()?,
    };
    let raw = fs::read_to_string(&path).with_context(|| {
        format!(
            "No portfolio manifest at {}. Run `refreshagent portfolio init --root <dir>` first.",
            path.display()
        )
    })?;
    let manifest: PortfolioManifest = toml::from_str(&raw)?;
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
    Ok(())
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
            pools: BTreeMap::new(),
            sites: vec![MappedSite {
                site_id: 732,
                canonical_host: "winchesteruk.com".into(),
                gsc_site_url: Some("sc-domain:winchesteruk.com".into()),
                local_path: "/home/dunc/Active_Code/winchesteruk".into(),
                default_branch: Some("main".into()),
                detected_stack: "rust".into(),
                suggested_test_cmd: Some("cargo test".into()),
                match_reason: "exact site name match".into(),
            }],
        };
        let raw = toml::to_string_pretty(&m).unwrap();
        let parsed: PortfolioManifest = toml::from_str(&raw).unwrap();
        assert_eq!(m, parsed);
    }
}
