use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use refreshagent::{
    config::{self, Config},
    runner, scan, service, ui,
};
use std::path::PathBuf;
#[derive(Parser)]
#[command(version, about = "Autonomous SEO using your local coding agent")]
struct Cli {
    #[arg(long, global = true, default_value = ".")]
    project: PathBuf,
    #[command(subcommand)]
    command: Option<Commands>,
}
#[derive(Subcommand)]
enum Commands {
    /// Check/install GitHub release updates (works outside a site repository).
    Update {
        #[command(subcommand)]
        action: Option<Update>,
    },
    /// Set up recurring improvements for all your sites in one go: match repositories, use
    /// the AI subscriptions on this machine, approve a schedule and start the background timer.
    Setup {
        /// Parent folder containing your site repositories.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Say which repository belongs to a site, e.g. --map example.com=~/sites/example.
        #[arg(long)]
        map: Vec<String>,
        /// Set the command that checks a site's changes, e.g. --validate example.com='npm test'.
        #[arg(long)]
        validate: Vec<String>,
        /// Comma-separated domains to leave out.
        #[arg(long)]
        exclude: Vec<String>,
        /// Comma-separated AIs to use: codex, claude, antigravity (default: all installed).
        #[arg(long)]
        agents: Vec<String>,
        /// Most sites to suggest, starting with the most search clicks.
        #[arg(long, default_value_t = 3)]
        max_sites: usize,
        /// Weekly run limit for each newly created AI pool.
        #[arg(long, default_value_t = 3)]
        weekly_budget: i32,
        /// autopilot (default): open a pull request and merge it once its checks pass.
        /// Or review, commit, or pull_request.
        #[arg(long, default_value = "autopilot")]
        delivery: String,
        #[arg(long, default_value_t = 30)]
        timeout_minutes: u64,
        /// Do not ask questions. Recurring runs still need --approve-schedule.
        #[arg(long)]
        yes: bool,
        /// With --yes, approve the printed recurring runs.
        #[arg(long, requires = "yes")]
        approve_schedule: bool,
        /// Show the plan without creating, saving or scheduling anything.
        #[arg(long)]
        dry_run: bool,
        /// Override RefreshAgent API base URL.
        #[arg(long)]
        api_url: Option<String>,
        /// Custom manifest path (defaults to ~/.config/refreshagent/portfolio.toml).
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Multi-site portfolio onboarding wizard & status (works outside a site repository).
    Portfolio {
        #[command(subcommand)]
        action: Portfolio,
    },
    /// Create, diagnose, or launch a thin local Portfolio HQ workspace for interactive BYO-AI sessions.
    Hq {
        #[command(subcommand)]
        action: Option<HqAction>,
        /// Portfolio HQ workspace directory (defaults to ~/portfolio-hq).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Custom portfolio manifest path (defaults to ~/.config/refreshagent/portfolio.toml).
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Local interactive coding agent to launch: codex (default) or claude.
        #[arg(long, default_value = "codex")]
        agent: String,
        /// Print the resolved launch command and allowed repos without starting the agent.
        #[arg(long)]
        dry_run: bool,
        /// Additional arguments forwarded to the local coding agent.
        #[arg(last = true)]
        extra_args: Vec<String>,
    },
    /// See whether scheduled jobs on this computer are working, and report them to RefreshAgent.
    Automations {
        #[command(subcommand)]
        action: Option<Automations>,
    },
    /// Optional managed Search Console data, using your account API key.
    Cloud {
        #[command(subcommand)]
        action: Cloud,
    },
    /// First-run TUI, or supply --yes and explicit configuration for headless setup.
    Init {
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        site: Option<String>,
        #[arg(long)]
        roots: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        validation: Option<String>,
        #[arg(long)]
        delivery: Option<String>,
    },
    Doctor,
    Scan,
    Opportunities,
    Run {
        #[arg(long)]
        opportunity: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Run at most one eligible task if the persisted schedule is due.
    Tick,
    History,
    Config,
    Pause,
    Resume,
    /// Resolve reviewed/interrupted work. Does not merge, delete or reset changes.
    Recover {
        id: String,
        #[arg(long, default_value = "dismissed")]
        status: String,
    },
    Service {
        #[command(subcommand)]
        action: Service,
    },
}
#[derive(Subcommand)]
enum HqAction {
    /// Generate a thin, secret-free Portfolio HQ workspace from your portfolio manifest.
    Init {
        /// Target workspace directory (defaults to ~/portfolio-hq).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Custom portfolio manifest path (defaults to ~/.config/refreshagent/portfolio.toml).
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Overwrite existing AGENTS.md and .gitignore templates.
        #[arg(long)]
        force: bool,
    },
    /// Check HQ workspace files, manifest, and local repository cleanliness.
    Doctor {
        /// Target workspace directory (defaults to ~/portfolio-hq).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Custom portfolio manifest path (defaults to ~/.config/refreshagent/portfolio.toml).
        #[arg(long)]
        manifest: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum Service {
    Install {
        #[arg(long)]
        preview: bool,
    },
    Status,
    Uninstall,
}
#[derive(Subcommand)]
enum Automations {
    /// Show the scheduled jobs on this computer. Sends nothing.
    List,
    /// Start reporting jobs, and install the timer that sends their results.
    Track {
        /// Job names shown by `refreshagent automations`.
        names: Vec<String>,
        /// Every systemd job.
        #[arg(long)]
        all: bool,
        /// Comma-separated names to leave out of --all.
        #[arg(long, requires = "all")]
        exclude: Vec<String>,
        /// For cron, launchd or a script: the longest normal wait between runs, in hours.
        #[arg(long)]
        every_hours: Option<f64>,
        /// Name to show for a job added with --every-hours.
        #[arg(long, requires = "every_hours")]
        title: Option<String>,
        /// Save REFRESHAGENT_API_KEY from this shell so background jobs can report.
        #[arg(long)]
        save_key: bool,
    },
    /// Follow a bot that delivers work through a GitHub workflow. Only reads results, using your gh login.
    Watch {
        /// Short name, e.g. example-bot.
        name: String,
        /// OWNER/REPO
        #[arg(long)]
        repo: String,
        /// Workflow file name, e.g. deploy.yml
        #[arg(long)]
        workflow: String,
        /// Defaults to the repository's main branch.
        #[arg(long)]
        branch: Option<String>,
        /// Count only commits that change this file or directory.
        #[arg(long, conflicts_with = "job")]
        path: Option<String>,
        /// Count only jobs whose name starts with this.
        #[arg(long)]
        job: Option<String>,
        /// Best guess at the longest normal wait between pieces of work, in hours.
        #[arg(long, default_value_t = 24.0)]
        every_hours: f64,
        /// Name to show.
        #[arg(long)]
        title: Option<String>,
        /// Website it works on, as connected in RefreshAgent.
        #[arg(long)]
        site: Option<String>,
        /// Save REFRESHAGENT_API_KEY from this shell so background jobs can report.
        #[arg(long)]
        save_key: bool,
    },
    /// Send the latest results now. The timer does this every 15 minutes.
    Report,
    /// Run a command and report whether it worked, e.g. run nightly-data -- ./refresh.sh
    Run {
        name: String,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Remove the reporting timer.
    Stop,
}
#[derive(Subcommand)]
enum Cloud {
    Connect {
        #[arg(long)]
        property: String,
        #[arg(long)]
        mapping: PathBuf,
    },
    Sync,
}
#[derive(Subcommand)]
enum Update {
    Check,
    Enable,
    Disable,
    Rollback,
}
#[derive(Subcommand)]
enum Portfolio {
    /// Auto-match all connected Search Console sites to local repos in one go.
    Init {
        /// Parent workspace folder containing your site repositories.
        #[arg(long, default_value = ".")]
        root: PathBuf,
        /// Custom output path (defaults to ~/.config/refreshagent/portfolio.toml).
        #[arg(long)]
        output: Option<PathBuf>,
        /// Override RefreshAgent API base URL.
        #[arg(long)]
        api_url: Option<String>,
        /// Comma-separated canonical domains to exclude (e.g. site1.com,site2.com).
        #[arg(long)]
        exclude: Vec<String>,
        /// Non-interactive mode: accept all matched sites automatically.
        #[arg(long)]
        yes: bool,
        /// Preview matched sites without writing any files.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the saved portfolio manifest and verify local paths exist.
    Status {
        /// Custom manifest path (defaults to ~/.config/refreshagent/portfolio.toml).
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Sync Cloud AI subscription pools and show due workstreams across your portfolio.
    Sync {
        /// Custom manifest path (defaults to ~/.config/refreshagent/portfolio.toml).
        #[arg(long)]
        path: Option<PathBuf>,
        /// Override RefreshAgent API base URL.
        #[arg(long)]
        api_url: Option<String>,
        /// Preview pool mappings without modifying portfolio.toml.
        #[arg(long)]
        dry_run: bool,
    },
    /// Lease due workstream(s) for mapped AI subscription pool(s), run local coding agent in an isolated worktree, and submit receipts.
    Run {
        /// Target a single Cloud agent pool slug (e.g. codex-plus); defaults to all locally mapped pools.
        #[arg(long)]
        pool: Option<String>,
        /// Optional site canonical host or numeric site_id filter.
        #[arg(long)]
        site: Option<String>,
        /// Optional specific workstream slug (e.g. data-uk-regions).
        #[arg(long)]
        workstream: Option<String>,
        /// Delivery policy: autopilot (default), review, commit, or pull_request.
        #[arg(long, default_value = "autopilot")]
        delivery: String,
        /// Per-run timeout in minutes (default 30).
        #[arg(long, default_value_t = 30)]
        timeout_minutes: u64,
        /// Custom manifest path (defaults to ~/.config/refreshagent/portfolio.toml).
        #[arg(long)]
        path: Option<PathBuf>,
        /// Override RefreshAgent API base URL.
        #[arg(long)]
        api_url: Option<String>,
        /// Preview due workstreams and local surface checks without leasing or editing files.
        #[arg(long)]
        dry_run: bool,
    },
    /// One scheduled check, normally started by the background timer.
    Tick {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Stop starting recurring runs. A run already in progress finishes.
    Pause {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Continue recurring runs.
    Resume {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Mark a reviewed, failed or interrupted run as handled so its site can run again.
    Resolve {
        id: String,
        #[arg(long, default_value = "accepted")]
        status: String,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Manage the background timer.
    Service {
        #[command(subcommand)]
        action: Service,
    },
}
fn update_then_restart() -> Result<()> {
    if std::env::var_os("REFRESHAGENT_UPDATED").is_some() {
        return Ok(());
    }
    // Resolve the path first: after an update the running file has been replaced.
    let executable = std::env::current_exe()?;
    match refreshagent::update::check(true, false) {
        Ok(refreshagent::update::Outcome::Updated(v)) => {
            eprintln!("Updated RefreshAgent to {v}");
            use std::os::unix::process::CommandExt;
            let error = std::process::Command::new(&executable)
                .args(std::env::args_os().skip(1))
                .env("REFRESHAGENT_UPDATED", "1")
                .exec();
            return Err(error.into());
        }
        Err(e) => eprintln!("Update deferred: {e}. Continuing with installed version."),
        _ => {}
    }
    Ok(())
}
fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(Commands::Update { action }) = &cli.command {
        match action {
            Some(Update::Enable) => {
                refreshagent::update::enable(true)?;
                println!("Automatic updates enabled");
            }
            Some(Update::Disable) => {
                refreshagent::update::enable(false)?;
                println!("Automatic updates disabled");
            }
            Some(Update::Rollback) => refreshagent::update::rollback()?,
            _ => println!(
                "{:?}",
                refreshagent::update::check(false, matches!(action, Some(Update::Check)))?
            ),
        }
        return Ok(());
    }
    if let Some(Commands::Setup {
        root,
        map,
        validate,
        exclude,
        agents,
        max_sites,
        weekly_budget,
        delivery,
        timeout_minutes,
        yes,
        approve_schedule,
        dry_run,
        api_url,
        path,
    }) = &cli.command
    {
        refreshagent::setup::run(refreshagent::setup::SetupOptions {
            root: root.clone(),
            path: path.clone(),
            api_url: api_url.clone(),
            map: map.clone(),
            validate: validate.clone(),
            exclude: exclude.clone(),
            agents: agents.clone(),
            max_sites: *max_sites,
            weekly_budget: *weekly_budget,
            delivery: delivery.clone(),
            timeout_minutes: *timeout_minutes,
            yes: *yes,
            approve_schedule: *approve_schedule,
            dry_run: *dry_run,
        })?;
        if !*dry_run {
            refreshagent::automations::offer(!*yes)?;
        }
        return Ok(());
    }
    if let Some(Commands::Hq {
        action,
        dir,
        manifest,
        agent,
        dry_run,
        extra_args,
    }) = &cli.command
    {
        use refreshagent::hq;
        match action {
            Some(HqAction::Init {
                dir: sub_dir,
                manifest: sub_manifest,
                force,
            }) => {
                hq::init(hq::InitOptions {
                    dir: sub_dir.clone().or_else(|| dir.clone()),
                    manifest: sub_manifest.clone().or_else(|| manifest.clone()),
                    force: *force,
                })?;
            }
            Some(HqAction::Doctor {
                dir: sub_dir,
                manifest: sub_manifest,
            }) => {
                hq::doctor(hq::DoctorOptions {
                    dir: sub_dir.clone().or_else(|| dir.clone()),
                    manifest: sub_manifest.clone().or_else(|| manifest.clone()),
                })?;
            }
            None => {
                hq::launch(hq::LaunchOptions {
                    dir: dir.clone(),
                    manifest: manifest.clone(),
                    agent: agent.clone(),
                    dry_run: *dry_run,
                    extra_args: extra_args.clone(),
                })?;
            }
        }
        return Ok(());
    }
    if let Some(Commands::Automations { action }) = &cli.command {
        use refreshagent::automations;
        match action {
            None | Some(Automations::List) => automations::list()?,
            Some(Automations::Track {
                names,
                all,
                exclude,
                every_hours,
                title,
                save_key,
            }) => automations::track(automations::TrackOptions {
                names: names.clone(),
                all: *all,
                exclude: exclude.clone(),
                every_hours: *every_hours,
                title: title.clone(),
                save_key: *save_key,
            })?,
            Some(Automations::Watch {
                name,
                repo,
                workflow,
                branch,
                path,
                job,
                every_hours,
                title,
                site,
                save_key,
            }) => automations::watch(automations::WatchOptions {
                name: name.clone(),
                title: title.clone(),
                site: site.clone(),
                every_hours: *every_hours,
                branch: branch.clone(),
                watch: refreshagent::github::Watch {
                    repo: repo.clone(),
                    workflow: workflow.clone(),
                    branch: String::new(),
                    path: path.clone(),
                    job: job.clone(),
                    settled: None,
                },
                save_key: *save_key,
            })?,
            Some(Automations::Report) => automations::report()?,
            Some(Automations::Run { name, command }) => {
                std::process::exit(automations::run(name, command)?)
            }
            Some(Automations::Stop) => service::remove_reporter()?,
        }
        return Ok(());
    }
    if let Some(Commands::Portfolio { action }) = &cli.command {
        match action {
            Portfolio::Tick { path } => {
                update_then_restart()?;
                refreshagent::fleet::run_tick(path.clone())?
            }
            Portfolio::Pause { path } => refreshagent::portfolio::set_paused(path.clone(), true)?,
            Portfolio::Resume { path } => refreshagent::portfolio::set_paused(path.clone(), false)?,
            Portfolio::Resolve { id, status, path } => {
                refreshagent::fleet::resolve_run(path.clone(), id, status)?
            }
            Portfolio::Service { action } => match action {
                Service::Install { preview } => service::install_portfolio(
                    &refreshagent::portfolio::default_portfolio_path()?,
                    *preview,
                )?,
                Service::Status => service::manage_portfolio("status")?,
                Service::Uninstall => service::manage_portfolio("uninstall")?,
            },
            Portfolio::Init {
                root,
                output,
                api_url,
                exclude,
                yes,
                dry_run,
            } => refreshagent::portfolio::run_init(refreshagent::portfolio::InitOptions {
                root: root.clone(),
                output: output.clone(),
                api_url: api_url.clone(),
                exclude: exclude.clone(),
                yes: *yes,
                dry_run: *dry_run,
            })?,
            Portfolio::Status { path } => refreshagent::portfolio::run_status(path.clone())?,
            Portfolio::Sync {
                path,
                api_url,
                dry_run,
            } => refreshagent::fleet::run_sync(refreshagent::fleet::SyncOptions {
                path: path.clone(),
                api_url: api_url.clone(),
                dry_run: *dry_run,
            })?,
            Portfolio::Run {
                pool,
                site,
                workstream,
                delivery,
                timeout_minutes,
                path,
                api_url,
                dry_run,
            } => refreshagent::fleet::run_fleet(refreshagent::fleet::FleetRunOptions {
                path: path.clone(),
                api_url: api_url.clone(),
                pool: pool.clone(),
                site: site.clone(),
                workstream: workstream.clone(),
                delivery: delivery.clone(),
                timeout_minutes: *timeout_minutes,
                dry_run: *dry_run,
            })?,
        }
        return Ok(());
    }
    if matches!(
        cli.command,
        None | Some(Commands::Tick) | Some(Commands::Run { dry_run: false, .. })
    ) {
        update_then_restart()?;
    }
    let root = config::repo_root(&cli.project)?;
    match cli.command {
        Some(
            Commands::Update { .. }
            | Commands::Portfolio { .. }
            | Commands::Setup { .. }
            | Commands::Automations { .. },
        ) => {
            unreachable!()
        }
        None => ui::dashboard(&root)?,
        Some(Commands::Cloud { action }) => match action {
            Cloud::Connect { property, mapping } => {
                refreshagent::cloud::connect(&root, &property, &mapping)?
            }
            Cloud::Sync => refreshagent::cloud::sync(&root)?,
        },
        Some(Commands::Init {
            yes,
            site,
            roots,
            agent,
            validation,
            delivery,
        }) => {
            if Config::path(&root).exists() {
                bail!("Configuration already exists; edit it with your preferred editor");
            }
            if !yes {
                ui::onboarding(&root)?;
            } else {
                let (mut c, _) = config::discover(&root);
                if let Some(v) = site {
                    c.site_url = v;
                }
                if let Some(v) = roots {
                    c.content_roots = v.split(',').map(|s| s.trim().into()).collect();
                }
                if let Some(v) = agent {
                    c.agent_executable = config::executable(&v).unwrap_or_else(|| v.clone().into());
                    c.agent = v;
                }
                if let Some(v) = validation {
                    c.validation = vec![v];
                }
                if let Some(v) = delivery {
                    c.delivery = v;
                }
                c.save(&root)?;
                println!("Saved {}", Config::path(&root).display());
            }
        }
        Some(Commands::Doctor) => {
            let (detected, framework) = config::discover(&root);
            let c = if Config::path(&root).exists() {
                Config::load(&root)?
            } else {
                detected
            };
            println!("Repository: {}\nFramework: {framework}\nAgent: {}\nContent: {} {:?}\nValidation: {:?}", root.display(), c.agent_executable.display(), c.content_mode, c.content_roots, c.validation);
            let status = std::process::Command::new(&c.agent_executable)
                .arg("--version")
                .status()?;
            if !status.success() {
                bail!("Agent version check failed");
            }
            println!("Agent installed. Authentication is checked by the agent when a run starts; no credentials are read by RefreshAgent.");
        }
        Some(Commands::Scan | Commands::Opportunities) => println!(
            "{}",
            serde_json::to_string_pretty(&scan::scan(&root, &Config::load(&root)?)?)?
        ),
        Some(Commands::Run {
            opportunity,
            dry_run,
        }) => {
            let c = Config::load(&root)?;
            if dry_run {
                let ops = scan::scan(&root, &c)?;
                let o = ops
                    .iter()
                    .find(|o| opportunity.as_ref().map(|id| *id == o.id).unwrap_or(true));
                if let Some(o) = o {
                    println!("{}", refreshagent::agent::prompt(&c, o));
                } else {
                    println!("No matching opportunity");
                }
            } else {
                println!(
                    "{}",
                    runner::run(&root, &c, opportunity.as_deref(), false, None)?
                );
            }
        }
        Some(Commands::Tick) => println!(
            "{}",
            runner::run(&root, &Config::load(&root)?, None, true, None)?
        ),
        Some(Commands::History) => println!(
            "{}",
            serde_json::to_string_pretty(&runner::history(&root)?)?
        ),
        Some(Commands::Config) => println!("{}", toml::to_string_pretty(&Config::load(&root)?)?),
        Some(Commands::Pause | Commands::Resume) => {
            let mut c = Config::load(&root)?;
            c.paused = matches!(cli.command, Some(Commands::Pause));
            c.save(&root)?;
        }
        Some(Commands::Recover { id, status }) => runner::resolve(&root, &id, &status)?,
        Some(Commands::Service { action }) => match action {
            Service::Install { preview } => service::install(&root, preview)?,
            Service::Status => service::manage(&root, "status")?,
            Service::Uninstall => service::manage(&root, "uninstall")?,
        },
        Some(Commands::Hq { .. }) => unreachable!("handled above"),
    }
    Ok(())
}
