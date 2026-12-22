use refreshagent::portfolio::{MappedSite, PortfolioManifest, ScheduleConfig};
use std::{collections::BTreeMap, fs, path::Path, process::Command};
use tempfile::TempDir;

fn init_fixture_repo(path: &Path) {
    fs::create_dir_all(path).unwrap();
    let status = Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(path)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn hq_init_doctor_and_dry_run_launch_work_with_fixture_repos() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("sites");
    let alpha = workspace.join("alpha.example");
    let beta = workspace.join("beta.example");
    init_fixture_repo(&alpha);
    init_fixture_repo(&beta);

    let manifest_path = tmp.path().join("portfolio.toml");
    let manifest = PortfolioManifest {
        version: 1,
        generated_at: "2026-12-21T00:00:00Z".to_string(),
        api_url: "https://refreshagent.com".to_string(),
        workspace_root: workspace.display().to_string(),
        detected_agents: vec!["codex".to_string(), "claude".to_string()],
        schedule: Some(ScheduleConfig {
            approved_at: "2026-12-21T00:00:00Z".to_string(),
            delivery: "autopilot".to_string(),
            timeout_minutes: 30,
            paused: false,
            sites: vec![101],
            pools: vec!["codex".to_string()],
            min_free_gb: 10,
        }),
        pools: BTreeMap::new(),
        sites: vec![
            MappedSite {
                site_id: 101,
                canonical_host: "alpha.example".to_string(),
                gsc_site_url: Some("sc-domain:alpha.example".to_string()),
                local_path: alpha.display().to_string(),
                default_branch: Some("main".to_string()),
                detected_stack: "rust".to_string(),
                suggested_test_cmd: Some("cargo test".to_string()),
                match_reason: "fixture".to_string(),
                allowed_tools: vec![],
            },
            MappedSite {
                site_id: 102,
                canonical_host: "beta.example".to_string(),
                gsc_site_url: Some("sc-domain:beta.example".to_string()),
                local_path: beta.display().to_string(),
                default_branch: Some("main".to_string()),
                detected_stack: "node".to_string(),
                suggested_test_cmd: Some("npm test".to_string()),
                match_reason: "fixture".to_string(),
                allowed_tools: vec![],
            },
        ],
    };
    manifest.save(&manifest_path).unwrap();

    let hq_dir = tmp.path().join("portfolio-hq");
    let bin = env!("CARGO_BIN_EXE_refreshagent");

    // 1. hq init
    let out = Command::new(bin)
        .args([
            "hq",
            "init",
            "--dir",
            hq_dir.to_str().unwrap(),
            "--manifest",
            manifest_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "hq init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(hq_dir.join("AGENTS.md").exists());
    assert!(hq_dir.join(".gitignore").exists());
    let repos_raw = fs::read_to_string(hq_dir.join("portfolio.repos.toml")).unwrap();
    assert!(repos_raw.contains("alpha.example"));
    assert!(repos_raw.contains("beta.example"));
    assert!(repos_raw.contains("worker_managed = true"));
    assert!(repos_raw.contains("worker_managed = false"));
    assert!(!repos_raw.contains("API_KEY"));

    // 2. hq doctor
    let doc = Command::new(bin)
        .args([
            "hq",
            "doctor",
            "--dir",
            hq_dir.to_str().unwrap(),
            "--manifest",
            manifest_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        doc.status.success(),
        "hq doctor failed: {}",
        String::from_utf8_lossy(&doc.stderr)
    );
    let doc_stdout = String::from_utf8_lossy(&doc.stdout);
    assert!(doc_stdout.contains("alpha.example"));
    assert!(doc_stdout.contains("beta.example"));
    assert!(doc_stdout.contains("clean"));

    // 3. hq --dry-run (codex & claude)
    let launch = Command::new(bin)
        .args([
            "hq",
            "--dir",
            hq_dir.to_str().unwrap(),
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--agent",
            "codex",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        launch.status.success(),
        "hq dry-run failed: {}",
        String::from_utf8_lossy(&launch.stderr)
    );
    let launch_stdout = String::from_utf8_lossy(&launch.stdout);
    assert!(launch_stdout.contains("Command: codex -C "));
    assert!(launch_stdout.contains(&format!("--add-dir {}", alpha.display())));
    assert!(launch_stdout.contains(&format!("--add-dir {}", beta.display())));
}
