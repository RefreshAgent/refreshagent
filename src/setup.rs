//! One-command onboarding (`refreshagent setup`).
//!
//! Joins the existing pieces into one flow: sign in, match sites to repositories, detect
//! local AI subscriptions, suggest a small schedule, ask once for approval, then create the
//! pools and workstreams in RefreshAgent and install the background timer.
//!
//! Nothing recurring exists, locally or in Cloud, until the user approves the printed plan.

use crate::{
    config,
    fleet::{self, PortfolioAllocationResponse},
    portfolio::{self, CloudSite, LocalPoolConfig, MappedSite, PortfolioManifest, ScheduleConfig},
    service,
};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const STARTER_SLUG: &str = "weekly-improvement";
const STARTER_TITLE: &str = "Weekly evidence-backed improvement";
const STARTER_FOCUS: &str = "Choose the one improvement best supported by the supplied search evidence. Improve an existing page or template before adding a new one. If the evidence does not support a change, leave the files untouched and explain why.";
/// Folder-name and CNAME matches. A domain merely mentioned in a README is not enough to
/// let an unattended agent edit that repository.
const STRONG_MATCHES: &[&str] = &[
    "exact CNAME match",
    "exact domain folder/repo match",
    "exact site name match",
    "chosen by you",
];

#[derive(Debug, Clone)]
pub struct SetupOptions {
    pub root: PathBuf,
    pub path: Option<PathBuf>,
    pub api_url: Option<String>,
    pub map: Vec<String>,
    pub validate: Vec<String>,
    pub exclude: Vec<String>,
    pub agents: Vec<String>,
    pub max_sites: usize,
    pub weekly_budget: i32,
    pub delivery: String,
    pub timeout_minutes: u64,
    pub yes: bool,
    pub approve_schedule: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlannedPool {
    pub slug: String,
    pub display_name: String,
    pub agent_kind: String,
    pub weekly_run_budget: i32,
    pub daily_run_cap: i32,
    #[serde(skip)]
    pub adapter: String,
    /// False when the account already has a pool for this AI. It is reused unchanged.
    #[serde(skip)]
    pub create: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlannedWorkstream {
    pub site_id: i32,
    #[serde(skip)]
    pub canonical_host: String,
    pub slug: String,
    pub title: String,
    pub workstream_kind: String,
    pub agent_pool_slug: String,
    pub cadence_runs_per_week: i32,
    pub brief_focus: String,
    /// False when the site already has work assigned to one of these pools.
    #[serde(skip)]
    pub create: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SetupPlan {
    pub pools: Vec<PlannedPool>,
    pub workstreams: Vec<PlannedWorkstream>,
}

/// Parse `--map example.com=/path/to/repo`.
pub fn parse_mapping(raw: &str) -> Result<(String, PathBuf)> {
    let (host, path) = raw
        .split_once('=')
        .with_context(|| format!("--map expects domain=path, got '{raw}'"))?;
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() || path.trim().is_empty() {
        bail!("--map expects domain=path, got '{raw}'");
    }
    let path = match path.trim().strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?).join(rest),
        None => PathBuf::from(path.trim()),
    };
    Ok((host, path))
}

/// Suggest pools and starter work. Pure, so the same inputs always give the same plan.
pub fn build_plan(
    ready_sites: &[MappedSite],
    alloc: &PortfolioAllocationResponse,
    adapters: &[String],
    weekly_budget: i32,
) -> SetupPlan {
    let mut pools = vec![];
    for adapter in adapters {
        let (kind, name) = match adapter.as_str() {
            "codex" => ("codex", "Codex"),
            "claude" => ("claude_code", "Claude Code"),
            "antigravity" => ("antigravity", "Antigravity"),
            _ => continue,
        };
        let existing: Vec<_> = alloc
            .pools
            .iter()
            .filter(|p| p.agent_kind == kind && p.status == "active")
            .collect();
        if existing.is_empty() {
            let taken = |slug: &str| alloc.pools.iter().any(|p| p.slug == slug);
            let base = kind.replace('_', "-");
            // Never overwrite a paused or repurposed pool that already uses this name.
            let slug = std::iter::once(base.clone())
                .chain((2..).map(|n| format!("{base}-{n}")))
                .find(|s| !taken(s))
                .expect("unbounded names");
            pools.push(PlannedPool {
                slug,
                display_name: name.into(),
                agent_kind: kind.into(),
                weekly_run_budget: weekly_budget,
                daily_run_cap: 1,
                adapter: adapter.clone(),
                create: true,
            });
        }
        for p in existing {
            pools.push(PlannedPool {
                slug: p.slug.clone(),
                display_name: p.display_name.clone(),
                agent_kind: kind.into(),
                weekly_run_budget: p.weekly_run_budget,
                daily_run_cap: p.daily_run_cap.unwrap_or(0),
                adapter: adapter.clone(),
                create: false,
            });
        }
    }

    let mut free: Vec<i32> = pools
        .iter()
        .map(|p| {
            let used = alloc
                .pools
                .iter()
                .find(|c| c.slug == p.slug)
                .map_or(0, |c| c.allocated_runs_per_week);
            (p.weekly_run_budget - used).max(0)
        })
        .collect();

    let mut workstreams = vec![];
    for site in ready_sites {
        let current = alloc
            .sites
            .iter()
            .find(|s| s.site_id == site.site_id)
            .map(|s| s.workstreams.as_slice())
            .unwrap_or_default();
        if !current.is_empty() {
            // The user already decided what this site needs. Keep it exactly as it is.
            workstreams.extend(
                current
                    .iter()
                    .filter(|w| {
                        w.status == "active"
                            && pools
                                .iter()
                                .any(|p| Some(p.slug.as_str()) == w.agent_pool_slug.as_deref())
                    })
                    .map(|w| PlannedWorkstream {
                        site_id: site.site_id,
                        canonical_host: site.canonical_host.clone(),
                        slug: w.slug.clone(),
                        title: w.title.clone(),
                        workstream_kind: w.workstream_kind.clone(),
                        agent_pool_slug: w.agent_pool_slug.clone().unwrap_or_default(),
                        cadence_runs_per_week: w.cadence_runs_per_week,
                        brief_focus: String::new(),
                        create: false,
                    }),
            );
            continue;
        }
        // Spread work over the subscriptions: the pool with most room goes first.
        let Some(index) = (0..pools.len())
            .rev()
            .filter(|i| free[*i] > 0)
            .max_by_key(|i| free[*i])
        else {
            continue;
        };
        free[index] -= 1;
        workstreams.push(PlannedWorkstream {
            site_id: site.site_id,
            canonical_host: site.canonical_host.clone(),
            slug: STARTER_SLUG.into(),
            title: STARTER_TITLE.into(),
            workstream_kind: "content_refresh".into(),
            agent_pool_slug: pools[index].slug.clone(),
            cadence_runs_per_week: 1,
            brief_focus: STARTER_FOCUS.into(),
            create: true,
        });
    }
    pools.retain(|p| workstreams.iter().any(|w| w.agent_pool_slug == p.slug));
    SetupPlan { pools, workstreams }
}

fn ask(question: &str) -> Result<String> {
    print!("{question}");
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        bail!("Setup stopped before approval. No recurring runs were set up.");
    }
    Ok(line.trim().to_string())
}

/// Installed AIs that RefreshAgent can run unattended and that start correctly.
fn runnable_adapters(requested: &[String]) -> Result<Vec<String>> {
    let wanted: Vec<String> = requested
        .iter()
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    for name in &wanted {
        if !["codex", "claude", "antigravity"].contains(&name.as_str()) {
            bail!("--agents supports codex, claude and antigravity, not '{name}'");
        }
    }
    let mut found = vec![];
    for (adapter, binaries) in [
        ("codex", &["codex"][..]),
        ("claude", &["claude"][..]),
        ("antigravity", &["agy", "antigravity"][..]),
    ] {
        if !wanted.is_empty() && !wanted.iter().any(|w| w == adapter) {
            continue;
        }
        let Some(exe) = binaries.iter().find_map(|b| config::executable(b)) else {
            if !wanted.is_empty() {
                bail!("'{adapter}' was requested but is not installed on PATH");
            }
            continue;
        };
        let works = Command::new(&exe)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success());
        println!(
            "  {adapter}: {} ({})",
            exe.display(),
            if works {
                "starts correctly"
            } else {
                "SKIPPED: does not start"
            }
        );
        if works {
            found.push(adapter.to_string());
        }
    }
    Ok(found)
}

fn match_sites(
    sites: &[CloudSite],
    opts: &SetupOptions,
    root: &Path,
    saved: Option<&PortfolioManifest>,
) -> Result<(Vec<MappedSite>, Vec<String>)> {
    let candidates = portfolio::scan_workspace(root)?;
    let excluded: HashSet<String> = opts
        .exclude
        .iter()
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let mut chosen: BTreeMap<String, PathBuf> = BTreeMap::new();
    for raw in &opts.map {
        let (host, path) = parse_mapping(raw)?;
        if !sites
            .iter()
            .any(|s| s.canonical_host.eq_ignore_ascii_case(&host))
        {
            bail!("--map names '{host}', which is not a connected site on this account");
        }
        let path = fs::canonicalize(&path)
            .with_context(|| format!("--map path does not exist: {}", path.display()))?;
        chosen.insert(host, path);
    }

    let (mut mapped, mut unmatched) = (vec![], vec![]);
    for site in sites {
        let host = site.canonical_host.to_ascii_lowercase();
        if excluded.contains(&host) {
            continue;
        }
        if let Some(path) = chosen.get(&host) {
            mapped.push(portfolio::map_site(
                site,
                &portfolio::inspect_repo(path)?,
                "chosen by you",
            ));
            continue;
        }
        let detected = portfolio::match_site_to_repo(site, &candidates)
            .map(|(repo, reason)| portfolio::map_site(site, repo, reason));
        let previous = saved.and_then(|m| m.sites.iter().find(|s| s.site_id == site.site_id));
        match (previous, detected) {
            (Some(p), d) => mapped.push(portfolio::keep_saved_mapping(p, d.as_ref())),
            (None, Some(d)) => mapped.push(d),
            (None, None) => unmatched.push(site.canonical_host.clone()),
        }
    }
    Ok((mapped, unmatched))
}

/// Apply `--validate example.com=command`. The command may itself contain `=` or commas.
fn set_validation(sites: &mut [MappedSite], commands: &[String]) -> Result<()> {
    for raw in commands {
        let (host, command) = raw
            .split_once('=')
            .filter(|(_, c)| !c.trim().is_empty())
            .with_context(|| format!("--validate expects domain=command, got '{raw}'"))?;
        let site = sites
            .iter_mut()
            .find(|s| s.canonical_host.eq_ignore_ascii_case(host.trim()))
            .with_context(|| format!("--validate names '{host}', which has no repository match"))?;
        site.suggested_test_cmd = Some(command.trim().to_string());
    }
    Ok(())
}

/// Why setup should not suggest unattended runs for a mapped site.
fn unsuitable(site: &MappedSite, all: &[MappedSite]) -> Option<String> {
    if !STRONG_MATCHES.contains(&site.match_reason.as_str()) {
        return Some(format!(
            "uncertain match ({}); confirm with --map {}={}",
            site.match_reason, site.canonical_host, site.local_path
        ));
    }
    if all
        .iter()
        .any(|o| o.site_id != site.site_id && o.local_path == site.local_path)
    {
        return Some("another site uses the same repository".into());
    }
    match fleet::local_blocker(site, None, true) {
        Ok(reason) => reason,
        Err(e) => Some(format!("{e:#}")),
    }
}

pub fn run(opts: SetupOptions) -> Result<()> {
    portfolio::validate_delivery(&opts.delivery)?;
    if !(1..=50).contains(&opts.max_sites) || !(1..=50).contains(&opts.weekly_budget) {
        bail!("--max-sites and --weekly-budget must be between 1 and 50");
    }
    if !(5..=90).contains(&opts.timeout_minutes) {
        bail!("--timeout-minutes must be between 5 and 90");
    }
    let interactive = !opts.yes && io::stdin().is_terminal();
    if !interactive && !opts.yes && !opts.dry_run {
        bail!("No terminal to ask questions in. Use --dry-run to preview, or --yes with --approve-schedule.");
    }
    let root = fs::canonicalize(&opts.root)
        .with_context(|| format!("Cannot resolve workspace root: {}", opts.root.display()))?;
    let path = match opts.path.clone() {
        Some(p) => p,
        None => portfolio::default_portfolio_path()?,
    };
    // An unreadable manifest is an error: replacing it would lose the user's choices.
    let saved = if path.exists() {
        Some(PortfolioManifest::load(Some(path.clone()))?.1)
    } else {
        None
    };

    println!("1. Account");
    let api = opts
        .api_url
        .as_deref()
        .or(saved.as_ref().map(|m| m.api_url.as_str()));
    let (api_url, api_key) = portfolio::load_credentials(api, !interactive, opts.dry_run)?;
    let overview = portfolio::fetch_portfolio_overview(&api_url, &api_key)?;
    let alloc = fleet::fetch_portfolio_allocation(&api_url, &api_key)?;
    println!("  Connected to {api_url}: {} site(s)", overview.sites.len());

    println!("\n2. Repositories in {}", root.display());
    let (mut mapped, unmatched) = match_sites(&overview.sites, &opts, &root, saved.as_ref())?;
    set_validation(&mut mapped, &opts.validate)?;
    let clicks: HashMap<i32, f64> = overview
        .sites
        .iter()
        .map(|s| (s.site_id, s.clicks_28d.unwrap_or(0.0)))
        .collect();
    let mut by_clicks = mapped.clone();
    by_clicks.sort_by(|a, b| {
        clicks[&b.site_id]
            .total_cmp(&clicks[&a.site_id])
            .then(a.site_id.cmp(&b.site_id))
    });
    let mut ready = vec![];
    for site in &by_clicks {
        let state = match unsuitable(site, &mapped) {
            Some(reason) => format!("not scheduled: {reason}"),
            None => {
                ready.push(site.clone());
                "ready".into()
            }
        };
        println!(
            "  {:<32} {:>6.0} clicks  {}\n      {state}",
            site.canonical_host, clicks[&site.site_id], site.local_path
        );
    }
    if !unmatched.is_empty() {
        println!("  No repository found for: {}", unmatched.join(", "));
    }

    println!("\n3. AI subscriptions on this machine");
    let adapters = runnable_adapters(&opts.agents)?;
    if adapters.is_empty() {
        println!("  None found. Install and sign in to Codex, Claude Code or Antigravity.");
    }

    let mut selected: Vec<MappedSite> = ready.iter().take(opts.max_sites).cloned().collect();
    if interactive && !ready.is_empty() && !adapters.is_empty() {
        println!("\nSites that can run unattended:");
        for (i, site) in ready.iter().enumerate() {
            let mark = if i < selected.len() { "x" } else { " " };
            println!("  {:>2}. [{mark}] {}", i + 1, site.canonical_host);
        }
        let answer = ask("Press Enter to accept, or list the numbers you want (e.g. 1,3): ")?;
        if !answer.is_empty() {
            let mut picked: Vec<usize> = vec![];
            for token in answer.split(',') {
                match token.trim().parse::<usize>() {
                    Ok(n) if (1..=ready.len()).contains(&n) => {
                        if !picked.contains(&n) {
                            picked.push(n)
                        }
                    }
                    _ => bail!("'{}' is not one of the listed numbers", token.trim()),
                }
            }
            selected = picked.iter().map(|n| ready[n - 1].clone()).collect();
        }
    }

    let plan = build_plan(&selected, &alloc, &adapters, opts.weekly_budget);
    let mut manifest = PortfolioManifest {
        version: 1,
        generated_at: Utc::now().to_rfc3339(),
        api_url: api_url.clone(),
        workspace_root: root.display().to_string(),
        detected_agents: portfolio::detect_local_agents(),
        schedule: saved.as_ref().and_then(|m| m.schedule.clone()),
        pools: saved.map(|m| m.pools).unwrap_or_default(),
        sites: mapped,
    };

    if plan.workstreams.is_empty() {
        println!("\nNo site is ready for recurring runs yet. Fix a reason listed above, then rerun setup.");
        return save_mapping(&manifest, &path, opts.dry_run);
    }

    println!("\n4. Plan");
    for p in &plan.pools {
        let cap = if p.daily_run_cap > 0 {
            format!(", {} per day", p.daily_run_cap)
        } else {
            String::new()
        };
        println!(
            "  {} {}: at most {} runs per week{cap}",
            if p.create {
                "New pool"
            } else {
                "Existing pool"
            },
            p.slug,
            p.weekly_run_budget
        );
    }
    for w in &plan.workstreams {
        println!(
            "  {} :: {} ({}/week) with {}{}",
            w.canonical_host,
            w.slug,
            w.cadence_runs_per_week,
            w.agent_pool_slug,
            if w.create { "" } else { " (already set up)" }
        );
    }
    for site in selected
        .iter()
        .filter(|s| !plan.workstreams.iter().any(|w| w.site_id == s.site_id))
    {
        println!(
            "  {} is left out: no spare pool runs, or its existing work is not assigned to these pools",
            site.canonical_host
        );
    }
    println!(
        "  Delivery: {}",
        match opts.delivery.as_str() {
            "autopilot" => "open a pull request and merge it once its checks pass, so the change goes live without you. Changes to dependencies, database migrations or files listed under [autopilot] hold in refreshagent.toml wait for you.",
            "pull_request" => "push a branch and open a pull request. Nothing is merged.",
            "commit" => "commit to a separate local branch. Nothing is pushed.",
            _ => "keep each change in a separate local worktree for you to review.",
        }
    );
    println!(
        "  Each run uses your own AI subscription, for up to {} minutes.",
        opts.timeout_minutes
    );
    println!(
        "  A background timer checks every 30 minutes. The first run can start within minutes."
    );
    if !portfolio::credentials_stored(&api_key) {
        println!(
            "  Your API key will be saved to {} (readable only by you) so the timer can use it.",
            portfolio::default_env_path()?.display()
        );
    }

    if opts.dry_run {
        println!("\nDry run — nothing was created, saved or scheduled.");
        return Ok(());
    }
    let approved = if interactive {
        ask("\nAllow these recurring runs on this machine? Type yes to approve: ")?
            .eq_ignore_ascii_case("yes")
    } else {
        opts.approve_schedule
    };
    if !approved {
        println!("\nRecurring runs were not approved, so none were set up.");
        return save_mapping(&manifest, &path, false);
    }

    // Check the scheduler first, so a failure here leaves nothing half created in Cloud.
    service::portfolio_preflight()?;
    if !portfolio::credentials_stored(&api_key) {
        portfolio::store_credentials(&api_url, &api_key)?;
    }
    for p in &plan.pools {
        if p.create {
            post(&api_url, &api_key, "agent-pools", p)?;
        }
        manifest
            .pools
            .entry(p.slug.clone())
            .or_insert(LocalPoolConfig {
                adapter: p.adapter.clone(),
                executable: None,
                max_concurrent: 1,
            });
    }
    for w in plan.workstreams.iter().filter(|w| w.create) {
        post(&api_url, &api_key, "workstreams", w)?;
    }
    let mut sites: Vec<i32> = plan.workstreams.iter().map(|w| w.site_id).collect();
    sites.dedup();
    let min_free_gb = manifest
        .schedule
        .as_ref()
        .map_or_else(portfolio::default_min_free_gb, |s| s.min_free_gb);
    manifest.schedule = Some(ScheduleConfig {
        approved_at: Utc::now().to_rfc3339(),
        delivery: opts.delivery.clone(),
        timeout_minutes: opts.timeout_minutes,
        paused: false,
        sites,
        pools: plan.pools.iter().map(|p| p.slug.clone()).collect(),
        min_free_gb,
    });
    manifest.save(&path)?;
    service::install_portfolio(&path, false)
        .context("Your plan is saved, but the background timer was not installed. Retry with `refreshagent portfolio service install`")?;

    println!("\n5. Ready");
    portfolio::print_readiness(&path, &manifest);
    println!("\nChange budgets, cadence and priorities at {api_url}/app/today");
    println!("Check this machine with `refreshagent portfolio status`; stop with `refreshagent portfolio pause`.");
    Ok(())
}

fn save_mapping(manifest: &PortfolioManifest, path: &Path, dry_run: bool) -> Result<()> {
    if dry_run {
        println!("Dry run — nothing was saved.");
        return Ok(());
    }
    manifest.save(path)?;
    println!(
        "Saved {} repository mapping(s) to {}.",
        manifest.sites.len(),
        path.display()
    );
    Ok(())
}

fn post<T: Serialize>(api_url: &str, api_key: &str, resource: &str, body: &T) -> Result<()> {
    let endpoint = format!("{api_url}/api/external-agent/{resource}");
    let response = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?
        .post(&endpoint)
        .header("X-API-Key", api_key)
        .header("X-RefreshAgent-Client", "refreshagent-oss")
        .header("X-RefreshAgent-Client-Version", env!("CARGO_PKG_VERSION"))
        .json(body)
        .send()
        .with_context(|| format!("Failed connecting to {endpoint}"))?;
    let _: serde_json::Value = fleet::read_bounded_json(response, &endpoint)?;
    Ok(())
}
