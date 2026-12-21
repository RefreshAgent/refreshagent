//! Thin, reproducible local Portfolio HQ workspace (`refreshagent hq`).
//!
//! Generates a secret-free local HQ workspace from `~/.config/refreshagent/portfolio.toml`,
//! runs diagnostics across CLIs and mapped repositories, and launches an interactive
//! BYO-AI coding agent (`codex` or `claude`) with explicit least-privilege `--add-dir`
//! access to only the mapped portfolio repositories.

use crate::portfolio::{default_portfolio_path, PortfolioManifest};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    env, fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Command,
};

const HQ_GITIGNORE: &str = "\
# Operational logs and temporary local state
logs/
state/
tmp/
.cache/

# Local overrides and secrets (never commit credentials)
.env
.env.*
*.local.toml
*.local.json
*.bak
*.bak-*
";

const HQ_AGENTS_MD: &str = "\
# Portfolio HQ — Chief of Staff Instructions

You are the strategic and operational Chief of Staff for this portfolio of websites and data products.
You operate from this thin local HQ workspace, coordinating across independent repositories while using
**RefreshAgent** as the authoritative business growth control plane.

## Authority & System Boundaries

- **RefreshAgent (MCP & CLI)** is the authoritative control plane for site contracts, topical graphs,
  strategic initiatives, tasks, recurring workstreams, subscription pools, leases, receipts, automation
  health, revenue records, and independent live verification.
  - Never create a duplicate local strategy database or parallel task queue in this workspace.
- **Individual site repositories** (listed in `portfolio.repos.toml`) remain independent and authoritative
  for their own code, tests, deploy workflows, `AGENTS.md`, and `refreshagent.toml` write limits.
  Always read a target repository's `AGENTS.md` before modifying it.
- **Secrets**: Never store API keys, OAuth tokens, or credentials in this workspace or commit them.

## Operating Principles

1. Maximise sustainable portfolio contribution profit and customer value while minimising owner toil.
2. Prioritise computed knowledge, proprietary datasets, useful tools, and defensible information gain over generic AI content.
3. Apply the Diamond Test: crystallise repeated expensive intelligence into deterministic code, datasets, and validation gates.
4. Prefer deterministic automation over recurring LLM inference wherever possible.
5. Allocate local AI subscription capacity by commercial opportunity rather than spreading evenly across all sites.
6. Repair broken systems, failing automations, and failed verifications before queuing new speculative work.
7. Never confuse a commit, pull request, or agent run with a verified production improvement.
8. Persist approved strategies and initiatives in RefreshAgent (`upsert_initiative`, `create_tasks`, `upsert_site_workstream`, `update_site_rules`) so future interactive sessions and unattended workers continue without rediscovering context.
9. When the owner approves a direction, implement the bounded change or configure the workstream directly rather than returning another prompt to copy-paste.
";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HqRepoEntry {
    pub site_id: i32,
    pub canonical_host: String,
    pub path: String,
    pub default_branch: String,
    pub detected_stack: String,
    pub worker_managed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HqReposManifest {
    pub version: u32,
    pub api_url: String,
    pub workspace_root: String,
    #[serde(default)]
    pub repos: Vec<HqRepoEntry>,
}

pub struct InitOptions {
    pub dir: Option<PathBuf>,
    pub manifest: Option<PathBuf>,
    pub force: bool,
}

pub struct DoctorOptions {
    pub dir: Option<PathBuf>,
    pub manifest: Option<PathBuf>,
}

pub struct LaunchOptions {
    pub dir: Option<PathBuf>,
    pub manifest: Option<PathBuf>,
    pub agent: String,
    pub dry_run: bool,
    pub extra_args: Vec<String>,
}

pub fn default_hq_dir() -> Result<PathBuf> {
    let home = env::var_os("HOME").context("HOME environment variable is not set")?;
    Ok(PathBuf::from(home).join("portfolio-hq"))
}

pub fn resolve_hq_dir(dir: Option<PathBuf>) -> Result<PathBuf> {
    match dir {
        Some(p) => Ok(p),
        None => default_hq_dir(),
    }
}

pub fn init(opts: InitOptions) -> Result<PathBuf> {
    let hq_dir = resolve_hq_dir(opts.dir)?;
    let (manifest_path, manifest) = PortfolioManifest::load(opts.manifest)?;

    fs::create_dir_all(hq_dir.join("logs"))?;
    fs::create_dir_all(hq_dir.join("state"))?;

    let gitignore_path = hq_dir.join(".gitignore");
    if opts.force || !gitignore_path.exists() {
        fs::write(&gitignore_path, HQ_GITIGNORE)?;
    }

    let agents_path = hq_dir.join("AGENTS.md");
    if opts.force || !agents_path.exists() {
        fs::write(&agents_path, HQ_AGENTS_MD)?;
    }

    let claude_path = hq_dir.join("CLAUDE.md");
    if !claude_path.exists() && fs::symlink_metadata(&claude_path).is_err() {
        let _ = symlink("AGENTS.md", &claude_path);
    }

    let scheduled_sites: BTreeSet<i32> = manifest
        .schedule
        .as_ref()
        .map(|s| s.sites.iter().copied().collect())
        .unwrap_or_default();

    let repos_manifest = HqReposManifest {
        version: 1,
        api_url: manifest.api_url.clone(),
        workspace_root: manifest.workspace_root.clone(),
        repos: manifest
            .sites
            .iter()
            .map(|s| HqRepoEntry {
                site_id: s.site_id,
                canonical_host: s.canonical_host.clone(),
                path: s.local_path.clone(),
                default_branch: s
                    .default_branch
                    .clone()
                    .unwrap_or_else(|| "main".to_string()),
                detected_stack: s.detected_stack.clone(),
                worker_managed: scheduled_sites.contains(&s.site_id),
            })
            .collect(),
    };

    let repos_toml = format!(
        "# Generated by `refreshagent hq init` from {}\n# Non-secret local repository mapping; RefreshAgent Cloud remains authoritative.\n\n{}",
        manifest_path.display(),
        toml::to_string_pretty(&repos_manifest)?
    );
    fs::write(hq_dir.join("portfolio.repos.toml"), repos_toml)?;

    println!("Portfolio HQ initialised at {}", hq_dir.display());
    println!(
        "  Mapped {} site(s) from {}",
        repos_manifest.repos.len(),
        manifest_path.display()
    );
    println!(
        "  Launch interactive session: refreshagent hq --dir {}",
        hq_dir.display()
    );
    Ok(hq_dir)
}

fn load_allowed_repo_dirs(hq_dir: &Path, manifest_path: Option<PathBuf>) -> Result<Vec<PathBuf>> {
    let repos_file = hq_dir.join("portfolio.repos.toml");
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();

    if repos_file.exists() {
        let raw = fs::read_to_string(&repos_file)
            .with_context(|| format!("Failed to read {}", repos_file.display()))?;
        let parsed: HqReposManifest =
            toml::from_str(&raw).with_context(|| format!("Invalid {}", repos_file.display()))?;
        for repo in parsed.repos {
            let p = PathBuf::from(&repo.path);
            if p.is_dir() && seen.insert(p.clone()) {
                dirs.push(p);
            }
        }
        return Ok(dirs);
    }

    if let Ok((_, manifest)) = PortfolioManifest::load(manifest_path) {
        for site in manifest.sites {
            let p = PathBuf::from(&site.local_path);
            if p.is_dir() && seen.insert(p.clone()) {
                dirs.push(p);
            }
        }
    }
    Ok(dirs)
}

pub fn build_launch_command(
    hq_dir: &Path,
    agent: &str,
    repo_dirs: &[PathBuf],
    extra_args: &[String],
) -> Result<(String, Vec<String>)> {
    let mut args = Vec::new();
    let bin = match agent.trim().to_ascii_lowercase().as_str() {
        "codex" => {
            args.push("-C".to_string());
            args.push(hq_dir.display().to_string());
            for dir in repo_dirs {
                args.push("--add-dir".to_string());
                args.push(dir.display().to_string());
            }
            args.extend(extra_args.iter().cloned());
            "codex".to_string()
        }
        "claude" | "claude-code" => {
            for dir in repo_dirs {
                args.push("--add-dir".to_string());
                args.push(dir.display().to_string());
            }
            args.extend(extra_args.iter().cloned());
            "claude".to_string()
        }
        other => bail!("Unsupported --agent '{other}'. Use 'codex' or 'claude'."),
    };
    Ok((bin, args))
}

pub fn launch(opts: LaunchOptions) -> Result<()> {
    let hq_dir = resolve_hq_dir(opts.dir)?;
    if !hq_dir.join("AGENTS.md").exists() {
        bail!(
            "No Portfolio HQ workspace found at {}. Run `refreshagent hq init --dir {}` first.",
            hq_dir.display(),
            hq_dir.display()
        );
    }

    let repo_dirs = load_allowed_repo_dirs(&hq_dir, opts.manifest)?;
    let (bin, args) = build_launch_command(&hq_dir, &opts.agent, &repo_dirs, &opts.extra_args)?;

    if opts.dry_run {
        println!("HQ workspace: {}", hq_dir.display());
        println!("Command: {} {}", bin, args.join(" "));
        println!("Allowed repositories ({}):", repo_dirs.len());
        for d in &repo_dirs {
            println!("  - {}", d.display());
        }
        return Ok(());
    }

    let status = Command::new(&bin)
        .args(&args)
        .current_dir(&hq_dir)
        .status()
        .with_context(|| format!("Failed to start '{bin}'. Is it installed and on PATH?"))?;
    if !status.success() {
        bail!("'{bin}' exited with status {status}");
    }
    Ok(())
}

pub fn doctor(opts: DoctorOptions) -> Result<()> {
    let hq_dir = resolve_hq_dir(opts.dir)?;
    println!("Portfolio HQ Doctor");
    println!("  HQ workspace: {}", hq_dir.display());
    println!(
        "  AGENTS.md:    {}",
        if hq_dir.join("AGENTS.md").exists() {
            "present"
        } else {
            "missing (run `refreshagent hq init`)"
        }
    );
    println!(
        "  Repos map:    {}",
        if hq_dir.join("portfolio.repos.toml").exists() {
            "present"
        } else {
            "missing"
        }
    );

    let key_set = env::var("REFRESHAGENT_API_KEY")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    println!(
        "  API key env:  {}",
        if key_set {
            "set (REFRESHAGENT_API_KEY)"
        } else {
            "not set in current shell"
        }
    );

    let manifest_path = match opts.manifest.clone() {
        Some(p) => p,
        None => default_portfolio_path()?,
    };
    match PortfolioManifest::load(Some(manifest_path.clone())) {
        Ok((path, manifest)) => {
            println!(
                "  Manifest:     {} ({} site(s))",
                path.display(),
                manifest.sites.len()
            );
            for site in &manifest.sites {
                let p = Path::new(&site.local_path);
                let state = if !p.is_dir() {
                    "MISSING".to_string()
                } else {
                    match Command::new("git")
                        .args(["-C", &site.local_path, "status", "--porcelain"])
                        .output()
                    {
                        Ok(out) if out.status.success() => {
                            let dirty = String::from_utf8_lossy(&out.stdout)
                                .lines()
                                .filter(|l| !l.trim().is_empty())
                                .count();
                            if dirty == 0 {
                                "clean".to_string()
                            } else {
                                format!("{dirty} dirty")
                            }
                        }
                        _ => "not a git repo".to_string(),
                    }
                };
                println!(
                    "    - [site_id={:>4}] {:30} -> {} ({})",
                    site.site_id, site.canonical_host, site.local_path, state
                );
            }
        }
        Err(err) => {
            println!("  Manifest:     unavailable ({err})");
        }
    }

    Ok(())
}
