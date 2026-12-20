//! Tell RefreshAgent how scheduled jobs on this computer are doing.
//!
//! Reads job names, schedules and results. It never starts, stops or edits a job that was
//! already here, and never sends logs or command lines.
//!
//! Linux systemd user timers record their own results. Cron and launchd do not, so those
//! jobs are wrapped with `refreshagent automations run NAME -- command`.

use crate::{
    fleet, github,
    portfolio::{self, PortfolioManifest},
    service,
};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::{self, IsTerminal, Write},
    os::unix::process::ExitStatusExt,
    path::PathBuf,
    process::Command,
    time::Duration,
};

/// The reporter runs every 15 minutes, so nothing is watched more closely than this.
const SHORTEST_HOURS: f64 = 0.5;
const WEEKEND_SECONDS: i64 = 72 * 3600;
const MAX_REPORTS: usize = 50;

#[derive(Debug, Clone)]
pub struct Job {
    pub slug: String,
    pub name: String,
    /// Longest normal wait between runs. None when the timer does not repeat.
    pub every_hours: Option<f64>,
    pub finished_at: Option<DateTime<Utc>>,
    pub ok: bool,
    pub message: Option<String>,
}

/// Jobs the user chose to report from this computer.
#[derive(Default, Serialize, Deserialize)]
struct Tracked {
    slugs: BTreeSet<String>,
    /// GitHub workflows watched from here, by job name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    github: BTreeMap<String, github::Watch>,
}

#[derive(Serialize)]
struct Run<'a> {
    slug: &'a str,
    outcome: &'a str,
    message: Option<&'a str>,
    finished_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<&'a str>,
}

fn tracked_path() -> Result<PathBuf> {
    Ok(portfolio::default_portfolio_path()?.with_file_name("automations.json"))
}

fn load_tracked() -> Result<Tracked> {
    let path = tracked_path()?;
    if !path.exists() {
        return Ok(Tracked::default());
    }
    serde_json::from_str(&fs::read_to_string(&path)?)
        .with_context(|| format!("Cannot read {}", path.display()))
}

fn save_tracked(tracked: &Tracked) -> Result<()> {
    let path = tracked_path()?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(tracked)?)?;
    fs::rename(tmp, path)?;
    Ok(())
}

pub fn slug(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_matches(['-', '_']).chars().take(64).collect();
    out.trim_end_matches('-').to_string()
}

/// Run times printed by `systemd-analyze calendar` in UTC.
pub fn parse_times(output: &str) -> Vec<i64> {
    output
        .lines()
        .filter(|l| {
            l.contains("Next elapse:") || l.contains("Iteration #") || l.contains("(in UTC):")
        })
        .filter_map(|l| l.trim().strip_suffix(" UTC"))
        .filter_map(|l| {
            let words: Vec<&str> = l.split_whitespace().rev().take(2).collect();
            let [time, date] = words[..] else { return None };
            // Schedules finer than a second print fractions, which do not matter here.
            let time = time.split('.').next()?;
            NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y-%m-%d %H:%M:%S").ok()
        })
        .map(|t| t.and_utc().timestamp())
        .collect()
}

/// Longest wait in the period that every schedule covers.
pub fn longest_gap(schedules: &[Vec<i64>]) -> Option<i64> {
    let end = schedules.iter().filter_map(|t| t.last()).min()?;
    let times: BTreeSet<i64> = schedules
        .iter()
        .flatten()
        .copied()
        .filter(|t| t <= end)
        .collect();
    times
        .iter()
        .zip(times.iter().skip(1))
        .map(|(a, b)| b - a)
        .max()
}

/// "1h 30min" in seconds.
pub fn parse_span(text: &str) -> i64 {
    text.split_whitespace()
        .filter_map(|part| {
            let split = part.find(|c: char| c.is_ascii_alphabetic())?;
            let number: f64 = part[..split].parse().ok()?;
            let unit = match &part[split..] {
                "y" => 31_557_600.0,
                "month" => 2_629_800.0,
                "w" => 604_800.0,
                "d" => 86_400.0,
                "h" => 3_600.0,
                "min" => 60.0,
                "s" => 1.0,
                _ => 0.0,
            };
            Some((number * unit) as i64)
        })
        .sum()
}

/// A name for a systemd unit. Characters that had to be replaced, such as in `data.refresh`
/// and `data-refresh`, get a short code so two units never share a name.
pub fn unit_slug(unit: &str) -> String {
    let plain = slug(unit);
    if plain == unit {
        return plain;
    }
    let code = format!("{:x}", Sha256::digest(unit.as_bytes()));
    let short: String = plain.chars().take(57).collect();
    format!("{}-{}", short.trim_end_matches('-'), &code[..6])
}

fn output(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .output()
        .with_context(|| format!("Cannot run {program}"))?;
    if !out.status.success() {
        bail!("{program} failed with {}", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Properties can repeat, for example one line per OnCalendar.
fn show(unit: &str, names: &str) -> Result<HashMap<String, Vec<String>>> {
    let mut found: HashMap<String, Vec<String>> = HashMap::new();
    for line in output(
        "systemctl",
        &["--user", "show", unit, "--timestamp=unix", "-p", names],
    )?
    .lines()
    {
        if let Some((key, value)) = line.split_once('=') {
            found.entry(key.into()).or_default().push(value.into());
        }
    }
    Ok(found)
}

/// The text after `name=` in a line such as `{ OnCalendar=*-*-* 07:00:00 ; next_elapse=... }`.
fn setting<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let rest = &line[line.find(&format!("{name}="))? + name.len() + 1..];
    Some(rest.split(" ;").next()?.trim())
}

fn calendar_times(spec: &str) -> Vec<i64> {
    let times = |count: &str| {
        output(
            "systemd-analyze",
            &["calendar", &format!("--iterations={count}"), spec],
        )
        .map(|o| parse_times(&o))
        .unwrap_or_default()
    };
    let covers_a_week = |t: &[i64]| matches!(t, [a, .., b] if b - a >= 8 * 86_400);
    let first = times("50");
    // Fewer than asked for means the schedule ends.
    if first.len() < 50 || covers_a_week(&first) {
        return first;
    }
    // A job that runs every few minutes on weekdays needs far more runs to show its weekend.
    times("12000")
}

fn repeat_seconds(timer: &str) -> Result<Option<i64>> {
    let info = show(timer, "TimersCalendar,TimersMonotonic")?;
    let lines = |key: &str| info.get(key).cloned().unwrap_or_default();
    let mut weekend = false;
    let schedules: Vec<Vec<i64>> = lines("TimersCalendar")
        .iter()
        .filter_map(|l| setting(l, "OnCalendar"))
        .map(|spec| {
            let times = calendar_times(spec);
            let short = matches!(times[..], [a, .., b] if b - a < 8 * 86_400);
            weekend |= short && spec.starts_with(|c: char| c.is_ascii_alphabetic());
            times
        })
        .filter(|t| t.len() > 1)
        .collect();
    if let Some(gap) = longest_gap(&schedules) {
        return Ok(Some(if weekend {
            gap.max(WEEKEND_SECONDS)
        } else {
            gap
        }));
    }
    Ok(lines("TimersMonotonic")
        .iter()
        .filter_map(|l| setting(l, "OnUnitActiveUSec").or_else(|| setting(l, "OnUnitInactiveUSec")))
        .map(parse_span)
        .filter(|s| *s > 0)
        .min())
}

/// The user's own systemd timers. Timers installed by the operating system are left out.
pub fn local_jobs() -> Result<Vec<Job>> {
    if std::env::consts::OS != "linux" {
        return Ok(vec![]);
    }
    let home = std::env::var("HOME").context("HOME is unset")?;
    let timers: Vec<Value> = serde_json::from_str(&output(
        "systemctl",
        &[
            "--user",
            "list-timers",
            "--all",
            "--no-pager",
            "--output=json",
        ],
    )?)
    .context("Cannot read the list of timers. systemd 249 or newer is needed.")?;
    let mut jobs = vec![];
    for timer in timers {
        let (Some(unit), Some(service)) = (timer["unit"].as_str(), timer["activates"].as_str())
        else {
            continue;
        };
        if unit == format!("{}.timer", service::REPORTER) {
            continue;
        }
        let info = show(
            service,
            "Description,FragmentPath,Result,ExecMainStatus,ExecMainExitTimestamp,ActiveState",
        )?;
        let one = |key: &str| {
            info.get(key)
                .and_then(|v| v.first())
                .map(String::as_str)
                .unwrap_or_default()
        };
        if !one("FragmentPath").starts_with(&format!("{home}/")) {
            continue;
        }
        let running = matches!(one("ActiveState"), "active" | "activating" | "reloading");
        let (result, status) = (one("Result"), one("ExecMainStatus"));
        let ok = result == "success";
        jobs.push(Job {
            slug: unit_slug(service.trim_end_matches(".service")),
            name: match one("Description") {
                "" => service.into(),
                text => text.into(),
            },
            every_hours: repeat_seconds(unit)?
                .map(|s| ((s as f64 / 36.0).round() / 100.0).max(SHORTEST_HOURS)),
            finished_at: one("ExecMainExitTimestamp")
                .strip_prefix('@')
                .filter(|_| !running)
                .and_then(|t| t.parse().ok())
                .and_then(|t| DateTime::from_timestamp(t, 0)),
            ok,
            message: (!ok).then(|| match status {
                "203" => "The program could not be started.".into(),
                _ => format!("Stopped with {result} ({status})."),
            }),
        });
    }
    jobs.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(jobs)
}

/// Line number, schedule and trailing comment only: commands can contain secrets.
pub fn cron_lines(crontab: &str) -> Vec<String> {
    crontab
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let line = line.trim();
            let first = line.split_whitespace().next()?;
            let fields = if first.starts_with('@') { 1 } else { 5 };
            let is_job = fields == 1 || first.starts_with(|c: char| c.is_ascii_digit() || c == '*');
            if !is_job {
                return None;
            }
            let when: Vec<&str> = line.split_whitespace().take(fields).collect();
            let label = line.rsplit_once(" # ").map_or("", |(_, l)| l.trim());
            let reports = line.contains("automations run ");
            Some(format!(
                "  line {:<3} {:<14} {label}{}",
                i + 1,
                when.join(" "),
                if reports { " (reports)" } else { "" }
            ))
        })
        .collect()
}

fn credentials() -> Result<(String, String)> {
    // Use the same RefreshAgent address as recurring runs, when they are set up.
    let saved = portfolio::default_portfolio_path()
        .ok()
        .filter(|p| p.exists())
        .and_then(|p| PortfolioManifest::load(Some(p)).ok())
        .map(|(_, m)| m.api_url);
    portfolio::load_credentials(saved.as_deref(), true, false)
}

fn call<T: DeserializeOwned>(path: &str, body: Option<&Value>) -> Result<T> {
    let (api_url, key) = credentials()?;
    let endpoint = format!("{api_url}/api/external-agent/automations{path}");
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?;
    let request = match body {
        Some(body) => client.post(&endpoint).json(body),
        None => client.get(&endpoint),
    };
    let response = request
        .header("X-API-Key", key)
        .header("X-RefreshAgent-Client", "refreshagent-oss")
        .header("X-RefreshAgent-Client-Version", env!("CARGO_PKG_VERSION"))
        .send()
        .with_context(|| format!("Failed connecting to {endpoint}"))?;
    fleet::read_bounded_json(response, &endpoint)
}

fn schedule_words(hours: Option<f64>) -> String {
    match hours {
        None => "does not repeat".into(),
        Some(h) if h % 24.0 == 0.0 && h > 24.0 => format!("every {} days", h / 24.0),
        Some(24.0) => "daily".into(),
        Some(h) => format!("every {h} hours"),
    }
}

pub fn list() -> Result<()> {
    let Tracked {
        slugs: tracked,
        github,
    } = load_tracked()?;
    let jobs = local_jobs()?;
    println!("systemd jobs ({}):", jobs.len());
    for job in &jobs {
        println!(
            "  {} {:<44} {:<18} last run {}{}{}",
            if tracked.contains(&job.slug) {
                "[x]"
            } else {
                "[ ]"
            },
            job.slug,
            schedule_words(job.every_hours),
            job.finished_at.map_or("unknown or running".into(), |t| t
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()),
            if job.ok { "" } else { "  FAILED: " },
            job.message.as_deref().unwrap_or_default(),
        );
    }
    let cron = Command::new("crontab")
        .arg("-l")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| cron_lines(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();
    if !cron.is_empty() {
        println!("\ncron jobs ({}), which do not record results:", cron.len());
        println!("{}", cron.join("\n"));
    }
    if !github.is_empty() {
        println!("\nGitHub workflows ({}):", github.len());
        for (name, watch) in &github {
            println!("  [x] {name:<44} {} {}", watch.repo, watch.workflow);
        }
    }
    println!("\n[x] means it reports to RefreshAgent. Nothing was sent.");
    println!(
        "Start reporting: refreshagent automations track NAME NAME   (or --all --exclude NAME)"
    );
    println!("Cron or launchd: refreshagent automations track NAME --every-hours 24");
    println!(
        "                 then change the job to: refreshagent automations run NAME -- COMMAND"
    );
    Ok(())
}

/// Background jobs do not see this shell's variables, so the key has to be saved.
fn keep_key(save: bool) -> Result<()> {
    let (api_url, key) = credentials()?;
    if portfolio::credentials_stored(&key) {
        return Ok(());
    }
    let file = portfolio::default_env_path()?;
    if !save {
        bail!(
            "Your API key is only set in this shell, so background jobs could not report. Add --save-key to save it to {} (readable only by you). Nothing was changed.",
            file.display()
        );
    }
    portfolio::store_credentials(&api_url, &key)?;
    println!("Saved your API key to {}.", file.display());
    Ok(())
}

pub struct WatchOptions {
    pub name: String,
    pub title: Option<String>,
    pub site: Option<String>,
    pub every_hours: f64,
    pub branch: Option<String>,
    pub watch: github::Watch,
    pub save_key: bool,
}

/// Follow work that a bot delivers through a GitHub workflow. Only reads from GitHub.
pub fn watch(mut opts: WatchOptions) -> Result<()> {
    if std::env::consts::OS != "linux" {
        bail!("Watching GitHub workflows needs a Linux computer with systemd for now. Nothing was changed.");
    }
    if opts.name.is_empty() || slug(&opts.name) != opts.name {
        bail!(
            "Use lowercase letters, numbers and hyphens for the name, e.g. '{}'.",
            slug(&opts.name)
        );
    }
    let mut tracked = load_tracked()?;
    if tracked.slugs.contains(&opts.name) && !tracked.github.contains_key(&opts.name) {
        bail!(
            "'{}' is already a job on this computer. Choose another name.",
            opts.name
        );
    }
    opts.watch.check()?;
    opts.watch.branch = match opts.branch {
        Some(branch) => branch,
        None => opts.watch.default_branch()?,
    };
    // Read it once first, so a wrong name leaves nothing half set up.
    let latest = opts.watch.latest()?;
    service::portfolio_preflight()?;
    keep_key(opts.save_key)?;
    let mut body = json!({
        "slug": opts.name,
        "name": opts.title.as_deref().unwrap_or(&opts.name),
        "every_hours": opts.every_hours,
        "schedule_confirmed": false,
        "location": "GitHub Actions",
    });
    if let Some(site) = &opts.site {
        body["site_url"] = json!(site);
    }
    let _: Value = call("/track", Some(&body))?;
    tracked.slugs.insert(opts.name.clone());
    tracked.github.insert(opts.name.clone(), opts.watch);
    save_tracked(&tracked)?;
    match latest {
        Some(found) => println!("Watching {}. Latest: {}", opts.name, found.message),
        None => println!("Watching {}. No finished work found yet.", opts.name),
    }
    println!("The bot's own schedule can't be seen from here, so silence shows as unknown, not as a missed run.");
    report()?;
    service::install_reporter()
}

pub struct TrackOptions {
    pub names: Vec<String>,
    pub all: bool,
    pub exclude: Vec<String>,
    pub every_hours: Option<f64>,
    pub title: Option<String>,
    /// Save the API key from this shell, so the timer can use it.
    pub save_key: bool,
}

pub fn track(opts: TrackOptions) -> Result<()> {
    if opts.names.is_empty() != opts.all {
        bail!("Name the jobs to track, or use --all.");
    }
    let excluded: Vec<&str> = opts
        .exclude
        .iter()
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .collect();
    let mut chosen: Vec<(Job, &str)> = vec![];
    if let Some(hours) = opts.every_hours {
        let [name] = &opts.names[..] else {
            bail!("--every-hours works with one job name at a time.");
        };
        if slug(name) != *name {
            bail!(
                "Use lowercase letters, numbers and hyphens for the name, e.g. '{}'.",
                slug(name)
            );
        }
        chosen.push((
            Job {
                slug: name.clone(),
                name: opts.title.clone().unwrap_or_else(|| name.clone()),
                every_hours: Some(hours),
                finished_at: None,
                ok: true,
                message: None,
            },
            "cron or script",
        ));
    } else {
        let jobs = local_jobs()?;
        for name in opts
            .names
            .iter()
            .map(String::as_str)
            .chain(excluded.iter().copied())
        {
            if !jobs.iter().any(|j| j.slug == name) {
                bail!("No systemd job called '{name}'. Run `refreshagent automations` for names. For cron, add --every-hours. Nothing was changed.");
            }
        }
        for job in jobs {
            let wanted = opts.all || opts.names.contains(&job.slug);
            if !wanted || excluded.contains(&job.slug.as_str()) {
                continue;
            }
            if job.every_hours.is_none() {
                println!("Left out {}: its timer does not repeat.", job.slug);
                continue;
            }
            chosen.push((job, "systemd"));
        }
    }
    let needs_timer = chosen.iter().any(|(_, place)| *place == "systemd");
    if needs_timer {
        // Check first, so a failure here leaves nothing half set up.
        service::portfolio_preflight()?;
    }
    keep_key(opts.save_key)?;
    let mut tracked = load_tracked()?;
    for (job, place) in &chosen {
        let _: Value = call(
            "/track",
            Some(&json!({
                "slug": job.slug, "name": job.name, "every_hours": job.every_hours, "location": place,
            })),
        )?;
        tracked.slugs.insert(job.slug.clone());
        save_tracked(&tracked)?;
        println!(
            "Tracking {} ({})",
            job.slug,
            schedule_words(job.every_hours)
        );
    }
    if needs_timer {
        report()?;
        service::install_reporter()?;
    }
    Ok(())
}

/// Send the latest result of each tracked systemd job. Sending one twice counts once.
pub fn report() -> Result<()> {
    #[derive(Deserialize)]
    struct Row {
        slug: String,
        source: String,
    }
    #[derive(Deserialize)]
    struct Health {
        automations: Vec<Row>,
    }
    let Tracked {
        slugs: here,
        github,
    } = load_tracked()?;
    if here.is_empty() {
        println!("No jobs on this computer are tracked. Run `refreshagent automations`.");
        return Ok(());
    }
    // A job removed in RefreshAgent must not stop the others from reporting.
    let known: BTreeSet<String> = call::<Health>("", None)?
        .automations
        .into_iter()
        .filter(|r| r.source == "reported")
        .map(|r| r.slug)
        .collect();
    let mut found = vec![];
    for (name, watch) in github.iter().filter(|(name, _)| known.contains(*name)) {
        // One repository that cannot be read must not stop the others.
        match watch.latest() {
            Ok(Some(outcome)) => found.push((name, outcome)),
            Ok(None) => {}
            Err(error) => eprintln!("{name} was not checked: {error:#}"),
        }
    }
    let jobs = local_jobs()?;
    let mut runs: Vec<Run> = jobs
        .iter()
        .filter(|j| !github.contains_key(&j.slug))
        .filter(|j| here.contains(&j.slug) && known.contains(&j.slug))
        .filter_map(|j| {
            Some(Run {
                slug: &j.slug,
                outcome: if j.ok { "success" } else { "failed" },
                message: j.message.as_deref(),
                finished_at: stamp(j.finished_at?),
                run_id: None,
            })
        })
        .collect();
    runs.extend(found.iter().map(|(name, outcome)| Run {
        slug: name,
        outcome: outcome.result,
        message: Some(&outcome.message),
        finished_at: stamp(outcome.finished_at),
        run_id: Some(&outcome.id),
    }));
    for batch in runs.chunks(MAX_REPORTS) {
        let _: Value = call("/report", Some(&json!({ "runs": batch })))?;
    }
    let settled: Vec<_> = found
        .iter()
        .filter_map(|(name, outcome)| Some((*name, outcome.settles.as_ref()?)))
        .collect();
    if !settled.is_empty() {
        let mut tracked = load_tracked()?;
        for (name, sha) in settled {
            if let Some(watch) = tracked.github.get_mut(name) {
                watch.settled = Some(sha.clone());
            }
        }
        save_tracked(&tracked)?;
    }
    println!("Reported {} job(s).", runs.len());
    Ok(())
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Run a command, report how it ended and return its exit code. Reporting problems never
/// change the result of the job itself.
pub fn run(name: &str, command: &[String]) -> Result<i32> {
    let (program, args) = command.split_first().context("Add the command after --")?;
    let (code, message) = match Command::new(program).args(args).status() {
        Ok(status) if status.success() => (0, None),
        Ok(status) => match (status.code(), status.signal()) {
            (Some(code), _) => (code, Some(format!("Stopped with exit code {code}."))),
            (None, signal) => {
                let signal = signal.unwrap_or_default();
                (128 + signal, Some(format!("Stopped by signal {signal}.")))
            }
        },
        Err(error) => {
            eprintln!("{program}: {error}");
            (127, Some("The program could not be started.".to_string()))
        }
    };
    let body = json!({ "runs": [Run {
        slug: name,
        outcome: if code == 0 { "success" } else { "failed" },
        message: message.as_deref(),
        finished_at: stamp(Utc::now()),
        run_id: None,
    }]});
    for wait in [2, 10, 0] {
        match call::<Value>("/report", Some(&body)) {
            Ok(_) => break,
            Err(error) if wait == 0 => {
                eprintln!("RefreshAgent was not told about this run: {error:#}")
            }
            Err(_) => std::thread::sleep(Duration::from_secs(wait)),
        }
    }
    Ok(code)
}

/// Last step of setup: offer to watch the jobs already on this computer.
pub fn offer(ask: bool) -> Result<()> {
    let tracked = load_tracked()?.slugs;
    let new: Vec<Job> = local_jobs()
        .unwrap_or_default()
        .into_iter()
        .filter(|j| j.every_hours.is_some() && !tracked.contains(&j.slug))
        .collect();
    if new.is_empty() {
        println!("\nWant to know when a scheduled job breaks? See `refreshagent automations`.");
        return Ok(());
    }
    println!("\nOther scheduled jobs on this computer");
    for job in &new {
        println!(
            "  {:<44} {}{}",
            job.slug,
            schedule_words(job.every_hours),
            if job.ok { "" } else { "  (last run FAILED)" }
        );
    }
    if !ask || !io::stdin().is_terminal() {
        println!("Show them in RefreshAgent with `refreshagent automations track NAME`.");
        return Ok(());
    }
    println!("RefreshAgent can show whether these run on time. It gets their names, schedules and results, not their logs. A small timer sends this every 15 minutes.");
    print!("Type all, list the names you want, or press Enter to skip: ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    let names: Vec<String> = answer
        .split([',', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    let all = names.len() == 1 && names[0].eq_ignore_ascii_case("all");
    track(TrackOptions {
        names: if all {
            new.into_iter().map(|j| j.slug).collect()
        } else {
            names
        },
        all: false,
        exclude: vec![],
        every_hours: None,
        title: None,
        save_key: false,
    })
}
