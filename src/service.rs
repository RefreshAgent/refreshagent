use crate::config::Config;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
pub fn name(root: &Path) -> String {
    format!(
        "refreshagent-{:x}",
        Sha256::digest(root.as_os_str().as_encoded_bytes())
    )[..29]
        .to_string()
}
fn quote(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    )
}
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
pub fn render(root: &Path, exe: &Path, platform: &str, path: &str) -> Result<(String, String)> {
    let id = name(root);
    let root = root.to_str().context("Non UTF-8 project path")?;
    let exe = exe.to_str().context("Non UTF-8 executable path")?;
    if [root, exe, path]
        .iter()
        .any(|s| s.contains(['\n', '\r', '\0']))
    {
        bail!("Unsupported control character in service paths");
    }
    match platform {
        "linux" => Ok((format!("{id}.service"), format!("[Unit]\nDescription=RefreshAgent autonomous SEO worker\n\n[Service]\nType=oneshot\nWorkingDirectory={}\nEnvironment={}\nExecStart={} --project {} tick\nKillMode=control-group\nTimeoutStartSec=infinity\n", quote(root), quote(&format!("PATH={path}")), quote(exe), quote(root)))),
        "macos" => Ok((format!("com.refreshagent.{id}.plist"), format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>com.refreshagent.{id}</string><key>ProgramArguments</key><array><string>{}</string><string>--project</string><string>{}</string><string>tick</string></array><key>WorkingDirectory</key><string>{}</string><key>EnvironmentVariables</key><dict><key>PATH</key><string>{}</string></dict><key>StartInterval</key><integer>900</integer><key>RunAtLoad</key><true/><key>StandardOutPath</key><string>{}/.refreshagent/service.log</string><key>StandardErrorPath</key><string>{}/.refreshagent/service-error.log</string></dict></plist>\n", xml(exe), xml(root), xml(root), xml(path), xml(root), xml(root)))),
        _ => bail!("Only Linux systemd and macOS launchd are supported"),
    }
}
fn invoke(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program).args(args).status()?;
    if !status.success() {
        bail!("{program} failed with {status}");
    }
    Ok(())
}
fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("HOME").context("HOME is unset")?,
    ))
}
pub fn install(root: &Path, preview: bool) -> Result<()> {
    let c = Config::load(root)?;
    if c.content_mode != "repository" || c.validation.is_empty() {
        bail!("Configure repository content and validation before scheduling");
    }
    let platform = std::env::consts::OS;
    let path = std::env::var("PATH")?;
    let (file, contents) = render(root, &std::env::current_exe()?, platform, &path)?;
    let id = name(root);
    let timer = format!("[Unit]\nDescription=Check RefreshAgent schedule\n[Timer]\nOnBootSec=2min\nOnUnitActiveSec=15min\nUnit={id}.service\n[Install]\nWantedBy=timers.target\n");
    if preview {
        println!("{file}\n{contents}");
        if platform == "linux" {
            println!("{id}.timer\n{timer}");
        }
        return Ok(());
    }
    if platform == "linux" {
        let dir = home()?.join(".config/systemd/user");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(file), contents)?;
        fs::write(dir.join(format!("{id}.timer")), timer)?;
        invoke("systemctl", &["--user", "daemon-reload"])?;
        invoke(
            "systemctl",
            &["--user", "enable", "--now", &format!("{id}.timer")],
        )?;
    } else {
        let dir = home()?.join("Library/LaunchAgents");
        fs::create_dir_all(&dir)?;
        let dest = dir.join(file);
        fs::write(&dest, contents)?;
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        invoke(
            "launchctl",
            &[
                "bootstrap",
                &domain,
                dest.to_str().context("Invalid service path")?,
            ],
        )?;
    }
    println!("Installed {id}. Uses existing local agent authentication. Check refreshagent service status.");
    Ok(())
}
const PORTFOLIO: &str = "refreshagent-portfolio";
pub const REPORTER: &str = "refreshagent-automations";

/// Service and timer that report how this computer's scheduled jobs are doing.
pub fn render_reporter(exe: &Path, env: &[(&str, String)]) -> Result<(String, String)> {
    let exe = exe.to_str().context("Non UTF-8 executable path")?;
    if std::iter::once(exe)
        .chain(env.iter().map(|(_, v)| v.as_str()))
        .any(|s| s.contains(['\n', '\r', '\0']))
    {
        bail!("Unsupported control character in service paths");
    }
    let environment: String = env
        .iter()
        .map(|(k, v)| format!("Environment={}\n", quote(&format!("{k}={v}"))))
        .collect();
    Ok((
        format!(
            "[Unit]\nDescription=Report scheduled jobs to RefreshAgent\n\n[Service]\nType=oneshot\n{environment}ExecStart={} automations report\nTimeoutStartSec=5min\n",
            quote(exe)
        ),
        format!(
            "[Unit]\nDescription=Report scheduled jobs to RefreshAgent\n[Timer]\nOnActiveSec=15min\nOnUnitInactiveSec=15min\nUnit={REPORTER}.service\n[Install]\nWantedBy=timers.target\n"
        ),
    ))
}

pub fn install_reporter() -> Result<()> {
    portfolio_preflight()?;
    let mut env = vec![("PATH", std::env::var("PATH")?)];
    if let Ok(dir) = std::env::var("XDG_CONFIG_HOME") {
        env.push(("XDG_CONFIG_HOME", dir));
    }
    let (service, timer) = render_reporter(&std::env::current_exe()?, &env)?;
    let dir = home()?.join(".config/systemd/user");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join(format!("{REPORTER}.service")), service)?;
    let name = format!("{REPORTER}.timer");
    fs::write(dir.join(&name), timer)?;
    invoke("systemctl", &["--user", "daemon-reload"])?;
    invoke("systemctl", &["--user", "enable", "--now", &name])?;
    println!("Results will be sent every 15 minutes. Stop with `refreshagent automations stop`.");
    Ok(())
}

pub fn remove_reporter() -> Result<()> {
    let name = format!("{REPORTER}.timer");
    let dir = home()?.join(".config/systemd/user");
    if !dir.join(&name).exists() {
        println!("The reporting timer is not installed.");
        return Ok(());
    }
    invoke("systemctl", &["--user", "disable", "--now", &name])?;
    for file in [name, format!("{REPORTER}.service")] {
        let path = dir.join(file);
        if path.exists() {
            fs::remove_file(path)?;
        }
    }
    invoke("systemctl", &["--user", "daemon-reload"])?;
    println!("Reporting stopped. RefreshAgent will show these jobs as missed unless you pause or remove them there.");
    Ok(())
}

/// Units for the portfolio scheduler: (service file, contents, timer contents on Linux).
pub fn render_portfolio(
    manifest: &Path,
    exe: &Path,
    platform: &str,
    env: &[(&str, String)],
) -> Result<(String, String, Option<String>)> {
    let manifest_s = manifest.to_str().context("Non UTF-8 manifest path")?;
    let exe = exe.to_str().context("Non UTF-8 executable path")?;
    if [manifest_s, exe]
        .into_iter()
        .chain(env.iter().map(|(_, v)| v.as_str()))
        .any(|s| s.contains(['\n', '\r', '\0']))
    {
        bail!("Unsupported control character in service paths");
    }
    match platform {
        "linux" => {
            let environment: String = env
                .iter()
                .map(|(k, v)| format!("Environment={}\n", quote(&format!("{k}={v}"))))
                .collect();
            Ok((
                format!("{PORTFOLIO}.service"),
                format!(
                    "[Unit]\nDescription=RefreshAgent portfolio worker\n\n[Service]\nType=oneshot\n{environment}ExecStart={} portfolio tick --path {}\nKillMode=control-group\nTimeoutStartSec=infinity\n",
                    quote(exe),
                    quote(manifest_s)
                ),
                Some(format!(
                    "[Unit]\nDescription=Check RefreshAgent portfolio schedule\n[Timer]\nOnBootSec=5min\nOnUnitInactiveSec=30min\nUnit={PORTFOLIO}.service\n[Install]\nWantedBy=timers.target\n"
                )),
            ))
        }
        "macos" => {
            let environment: String = env
                .iter()
                .map(|(k, v)| format!("<key>{}</key><string>{}</string>", xml(k), xml(v)))
                .collect();
            let log = manifest.with_extension("service.log");
            let log = xml(log.to_str().context("Non UTF-8 log path")?);
            Ok((
                format!("com.refreshagent.{PORTFOLIO}.plist"),
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>com.refreshagent.{PORTFOLIO}</string><key>ProgramArguments</key><array><string>{}</string><string>portfolio</string><string>tick</string><string>--path</string><string>{}</string></array><key>EnvironmentVariables</key><dict>{environment}</dict><key>StartInterval</key><integer>1800</integer><key>RunAtLoad</key><true/><key>StandardOutPath</key><string>{log}</string><key>StandardErrorPath</key><string>{log}</string></dict></plist>\n",
                    xml(exe),
                    xml(manifest_s)
                ),
                None,
            ))
        }
        _ => bail!("Only Linux systemd and macOS launchd are supported"),
    }
}

/// Find problems before anything is changed in Cloud or on disk.
pub fn portfolio_preflight() -> Result<()> {
    let exe = std::env::current_exe()?.canonicalize()?;
    if exe.components().any(|p| p.as_os_str() == "target") {
        bail!(
            "{} is a development build that the next `cargo` command may replace. Install the released binary first.",
            exe.display()
        );
    }
    match std::env::consts::OS {
        "linux" => {
            let reachable = Command::new("systemctl")
                .args(["--user", "show-environment"])
                .output()
                .is_ok_and(|o| o.status.success());
            if !reachable {
                bail!("The systemd user manager is not reachable, so background runs cannot be scheduled.");
            }
            Ok(())
        }
        "macos" => Ok(()),
        _ => bail!("Only Linux systemd and macOS launchd are supported"),
    }
}

pub fn install_portfolio(manifest: &Path, preview: bool) -> Result<()> {
    let platform = std::env::consts::OS;
    let mut env = vec![("PATH", std::env::var("PATH")?)];
    // The service looks up the saved API key in the same place this process does.
    if let Ok(dir) = std::env::var("XDG_CONFIG_HOME") {
        env.push(("XDG_CONFIG_HOME", dir));
    }
    let manifest = std::path::absolute(manifest)?;
    let (file, contents, timer) =
        render_portfolio(&manifest, &std::env::current_exe()?, platform, &env)?;
    if preview {
        println!("{file}\n{contents}");
        if let Some(timer) = timer {
            println!("{PORTFOLIO}.timer\n{timer}");
        }
        return Ok(());
    }
    if crate::portfolio::PortfolioManifest::load(Some(manifest))?
        .1
        .schedule
        .is_none()
    {
        bail!("Recurring runs are not approved yet. Run `refreshagent setup` first.");
    }
    portfolio_preflight()?;
    if let Some(timer) = timer {
        let dir = home()?.join(".config/systemd/user");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(file), contents)?;
        let name = format!("{PORTFOLIO}.timer");
        fs::write(dir.join(&name), timer)?;
        invoke("systemctl", &["--user", "daemon-reload"])?;
        invoke("systemctl", &["--user", "enable", "--now", &name])?;
    } else {
        let dir = home()?.join("Library/LaunchAgents");
        fs::create_dir_all(&dir)?;
        let dest = dir.join(file);
        fs::write(&dest, contents)?;
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        // Replacing a loaded agent requires unloading it. Not loaded is the normal case.
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("{domain}/com.refreshagent.{PORTFOLIO}")])
            .output();
        invoke(
            "launchctl",
            &[
                "bootstrap",
                &domain,
                dest.to_str().context("Invalid service path")?,
            ],
        )?;
    }
    println!("Background timer installed. It checks for due work every 30 minutes.");
    Ok(())
}

pub fn portfolio_active() -> bool {
    let output = if std::env::consts::OS == "macos" {
        let target = format!("gui/{}/com.refreshagent.{PORTFOLIO}", unsafe {
            libc::getuid()
        });
        Command::new("launchctl").args(["print", &target]).output()
    } else {
        Command::new("systemctl")
            .args([
                "--user",
                "is-active",
                "--quiet",
                &format!("{PORTFOLIO}.timer"),
            ])
            .output()
    };
    output.is_ok_and(|o| o.status.success())
}

pub fn manage_portfolio(action: &str) -> Result<()> {
    if std::env::consts::OS == "macos" {
        let label = format!("com.refreshagent.{PORTFOLIO}");
        let target = format!("gui/{}/{label}", unsafe { libc::getuid() });
        if action == "status" {
            return invoke("launchctl", &["print", &target]);
        }
        invoke("launchctl", &["bootout", &target])?;
        fs::remove_file(
            home()?
                .join("Library/LaunchAgents")
                .join(format!("{label}.plist")),
        )?;
    } else {
        let (timer, service) = (format!("{PORTFOLIO}.timer"), format!("{PORTFOLIO}.service"));
        if action == "status" {
            return invoke("systemctl", &["--user", "status", "--no-pager", &timer]);
        }
        invoke("systemctl", &["--user", "disable", "--now", &timer])?;
        invoke("systemctl", &["--user", "stop", &service])?;
        for file in [timer, service] {
            let path = home()?.join(".config/systemd/user").join(file);
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
        invoke("systemctl", &["--user", "daemon-reload"])?;
    }
    println!("Background timer removed. Your configuration and run history are unchanged.");
    Ok(())
}

pub fn manage(root: &Path, action: &str) -> Result<()> {
    let id = name(root);
    if std::env::consts::OS == "linux" {
        if action == "status" {
            return invoke("systemctl", &["--user", "status", &format!("{id}.timer")]);
        }
        invoke(
            "systemctl",
            &["--user", "disable", "--now", &format!("{id}.timer")],
        )?;
        invoke("systemctl", &["--user", "stop", &format!("{id}.service")])?;
        let dir = home()?.join(".config/systemd/user");
        for ext in ["service", "timer"] {
            let p = dir.join(format!("{id}.{ext}"));
            if p.exists() {
                fs::remove_file(p)?;
            }
        }
        invoke("systemctl", &["--user", "daemon-reload"])
    } else if std::env::consts::OS == "macos" {
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        let label = format!("com.refreshagent.{id}");
        if action == "status" {
            return invoke("launchctl", &["print", &format!("{domain}/{label}")]);
        }
        invoke("launchctl", &["bootout", &format!("{domain}/{label}")])?;
        fs::remove_file(
            home()?
                .join("Library/LaunchAgents")
                .join(format!("{label}.plist")),
        )?;
        Ok(())
    } else {
        bail!("Unsupported service platform");
    }
}
